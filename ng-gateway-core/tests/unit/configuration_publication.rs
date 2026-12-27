//! Real SQLite/source-store fault tests; this fixture does not claim native MMS interoperability.

use super::*;
use crate::{
    auth::tests::Fixture as TestsFixture, engineering::service::EngineeringService,
    southward::loader::SouthwardRegistration,
};
use ::tempfile::TempDir;
use ng_gateway_domain::{
    authentication::{
        AuthenticatedPrincipal, AuthenticationAuthority, AuthorizationDecision, Permission,
    },
    domain::{
        engineering::{
            FieldTarget, MappingPurpose, MappingRequest, NodeComponent, PointMapping,
            ReportMapping, ReportPointMapping, ReportReservation,
        },
        engineering_publication::{
            PublicationAcquisition, PublicationChannel, PublicationRequest, PublicationTarget,
        },
    },
    enums::common::DataPointType,
    error::{
        auth::AuthError, engineering::EngineeringError, material::MaterialError,
        storage::StorageError, NGError as ErrorNGError, NGResult,
    },
    ports::engineering::Engineering,
    rbac,
    settings::EngineeringSettings,
};
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::{
    engineering::{
        declarations::{
            DocumentReference, DocumentRole, Edition, IedContract, PartDeclaration, StandardPart,
        },
        AssetDigest, NsdRole, Originals,
    },
    southward::DriverFactory,
};
use ng_gateway_test_support::{sqlite::database_cause, sqlite_rows::ActionRow};
use sea_orm::{DbErr, RuntimeErr};
use std::{env, error::Error as StdError, fs, path::PathBuf, time::Duration as TimeDuration};
use tokio::{
    runtime::Handle,
    time::{self, Instant},
};

const SOURCE: &str =
    include_str!("../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd");

type ObservedDevice = (DeviceRow, Vec<PointRow>, Vec<ActionRow>);

struct ObservedTopology {
    channel: ChannelRow,
    devices: Vec<ObservedDevice>,
}

/// Observe persisted topology independently of the publication transaction.
async fn topology_fixture(db: &DatabaseConnection, id: i32) -> NGResult<ObservedTopology> {
    let channel = ChannelRow::read(db, id)
        .await
        .map_err(StorageError::database)?
        .ok_or_else(|| NGError::Error("publication fixture channel is missing".into()))?;
    let rows = DeviceRow::for_channel(db, id)
        .await
        .map_err(StorageError::database)?;
    let mut devices = Vec::with_capacity(rows.len());
    for device in rows {
        let points = PointRow::for_device(db, device.id)
            .await
            .map_err(StorageError::database)?;
        let actions = ActionRow::for_device(db, device.id)
            .await
            .map_err(StorageError::database)?;
        devices.push((device, points, actions));
    }
    Ok(ObservedTopology { channel, devices })
}

#[tokio::test]
async fn publication_material_original_reads_complete_with_one_host_job(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::with_jobs(16, 1).await?;
    fixture
        .topology
        .controls
        .material_required
        .store(true, Ordering::Release);
    let originals: Arc<dyn Originals> = Arc::clone(&fixture.service) as Arc<dyn Originals>;
    *fixture
        .topology
        .controls
        .material_original
        .lock()
        .map_err(|_| "fixture original hook poisoned")? = Some(MaterialOriginal {
        owner: Arc::downgrade(&originals),
        digest: fixture.digest,
    });
    let proposal = fixture.admitted(fixture.request("1")?).await?;
    assert_eq!(
        fixture
            .topology
            .controls
            .material_calls
            .load(Ordering::Acquire),
        2
    );
    assert_eq!(fixture.count("engineering_publication").await?, 0);
    let measured = fixture.service.quota_snapshot()?;
    assert_eq!(
        measured.publication_snapshot_bytes.peak,
        measured.max_mapping_bytes
    );
    assert_eq!(measured.publication_snapshot_bytes.used.0, 0);
    assert_eq!(
        measured.mapping_output_bytes.used,
        measured.max_mapping_bytes
    );
    drop(proposal);
    let released = fixture.service.quota_snapshot()?;
    assert_eq!(released.mapping_output_bytes.used.0, 0);
    assert_eq!(released.refused_publication_snapshot.0, 0);
    fixture.close().await
}

/// Neither source syntax nor TCP fields can infer a protocol before an atomic publication.
#[tokio::test]
async fn publication_rejects_missing_or_unknown_protocol_without_mutating_desired_topology(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    let before = ConfigurationRow::read(&fixture.topology.db, 1).await?;
    for protocol in [None, Some(""), Some("MMS"), Some("goose")] {
        let mut request = fixture.request("1")?;
        let configuration = request
            .channel
            .connection_config
            .as_object_mut()
            .ok_or("connection object")?;
        match protocol {
            Some(protocol) => {
                configuration.insert("protocol".into(), protocol.into());
            }
            None => {
                configuration.remove("protocol");
            }
        }
        assert!(fixture.admitted(request).await.is_err());
        let current = ConfigurationRow::read(&fixture.topology.db, 1).await?;
        assert_eq!(current, before);
        for table in ["engineering_publication", "device", "point"] {
            assert_eq!(fixture.count(table).await?, 0, "{table}");
        }
    }
    fixture.close().await
}

#[tokio::test]
async fn report_publication_uses_allocated_ids_and_preserves_duplicate_member_slots(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    let db = &fixture.topology.db;
    db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,"INSERT INTO device(id,channel_id,device_name,device_type,status,driver_config) VALUES(99,1,'manual','manual',1,json_object('logicalDevice','SiteManual'))")).await?;
    db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,"INSERT INTO point(id,device_id,name,key,type,data_type,access_mode,driver_config) VALUES(313,99,'manual','manual',1,0,0,json_object('kind','read','configuration',json_object('objectReference','SiteManual/LN.Do','functionalConstraint','ST','valuePath',json_array('stVal'))))")).await?;
    let mut request = fixture.request("1")?;
    request.channel.period = None;
    mms_mut(&mut request)?.0.reports = vec![ReportMapping {
        domain: "PlantDomain".into(),
        logical_node: "LLN0".into(),
        report_name: "urEvents01".into(),
        report_id: "DeclaredEvents".into(),
        reservation: ReportReservation::UrUnreserved,
        points: vec![
            ReportPointMapping {
                point_index: 0,
                value_member: 2,
                quality_member: Some(0),
                time_member: Some(4),
            },
            ReportPointMapping {
                point_index: 1,
                value_member: 3,
                quality_member: None,
                time_member: None,
            },
        ],
    }];
    let proposal = fixture.admitted(request).await?;
    fixture
        .topology
        .coordinator
        .publish_fixture(proposal)
        .await?;
    let topology = topology_fixture(db, 1).await?;
    let sources = &topology.channel.driver_config["reportSources"][0];
    assert_eq!(topology.devices[0].1[0].id, 313);
    let points = &topology.devices[1].1;
    assert!(points[0].id > 313);
    assert!(points[1].id > 313);
    assert_eq!(sources["points"][0]["pointId"], points[0].id);
    assert_eq!(sources["points"][1]["pointId"], points[1].id);
    assert_eq!(sources["members"][1], sources["members"][2]);
    assert_eq!(
        sources["members"][3]["selection"],
        serde_json::json!([1, "f"])
    );
    assert_eq!(sources["points"][0]["valueMember"], 2);
    fixture.close().await
}

#[tokio::test]
async fn publication_insert_failure_rolls_back_new_channel_topology_revision_and_capacity(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    let proposal = fixture.admitted(fixture.request("create")?).await?;
    fixture.topology.db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,"CREATE TRIGGER injected_publication_failure BEFORE INSERT ON engineering_publication BEGIN SELECT RAISE(ABORT,'injected storage failure'); END")).await?;
    assert!(fixture
        .topology
        .coordinator
        .publish_fixture(proposal)
        .await
        .is_err());
    for (table, expected) in [
        ("channel", 1),
        ("channel_configuration", 1),
        ("device", 0),
        ("point", 0),
        ("engineering_publication", 0),
    ] {
        assert_eq!(fixture.count(table).await?, expected, "{table}");
    }
    let capacity = fixture
        .topology
        .db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT used_count,used_bytes FROM engineering_publication_capacity WHERE singleton=1",
        ))
        .await?
        .ok_or("missing capacity")?;
    assert_eq!(capacity.try_get::<i64>("", "used_count")?, 0);
    assert_eq!(capacity.try_get::<i64>("", "used_bytes")?, 0);
    fixture.close().await
}

struct PublicationFixture {
    topology: Fixture,
    service: Arc<EngineeringService>,
    digest: AssetDigest,
    principal: AuthenticatedPrincipal,
    decision: AuthorizationDecision,
    directory: TempDir,
    auth: TestsFixture,
}
impl PublicationFixture {
    async fn new(maximum_publications: usize) -> Result<Self, Box<dyn StdError>> {
        Self::with_jobs(maximum_publications, 2).await
    }

    /// Configure actual admission for publication/material recursion without an artificial callback.
    async fn with_jobs(
        maximum_publications: usize,
        jobs: usize,
    ) -> Result<Self, Box<dyn StdError>> {
        let auth = TestsFixture::new().await?;
        let principal = auth.ready().await?;
        let publication_limits = EngineeringPublicationQuotaLimits {
            max_publications: maximum_publications,
            ..EngineeringPublicationQuotaLimits::from(&EngineeringSettings::default())
        };
        let directory = tempfile::tempdir()?;
        let settings = EngineeringSettings {
            max_jobs: jobs,
            validator_path: env::var_os("NG__GENERAL__ENGINEERING__VALIDATOR_PATH")
                .map(PathBuf::from)
                .unwrap_or_else(|| EngineeringSettings::default().validator_path),
            asset_dir: directory.path().join("assets"),
            ..EngineeringSettings::default()
        };
        let service = EngineeringService::new(
            settings,
            auth.asset_reader(),
            auth.capture_store(),
            Handle::current(),
            Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
            auth.original_runtime.clone(),
        )
        .await?;
        let topology = Fixture::with_repository(
            Southward::default(),
            &auth.repository(),
            auth.db.clone(),
            publication_limits,
            Some(Arc::clone(&service)),
        )
        .await?;
        topology.controls.engineering.store(true, Ordering::Release);
        let db = &topology.db;
        db.execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "UPDATE driver SET driver_type='iec61850' WHERE id=1",
        ))
        .await?;
        // A newly seeded fixture otherwise has no completed activation boundary.
        db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,
            "UPDATE channel_configuration SET state='failed',last_error='fixture has no installed instance' WHERE channel_id=1 AND state='pending'")).await?;
        let installed = auth
            .repository()
            .driver_artifacts()
            .driver_installation(1, &topology.receiving)
            .await?
            .ok_or("missing fixture driver")?;
        let identity = (*installed.identity).clone();
        topology.coordinator.runtime.southward_registry.insert(
            1,
            SouthwardRegistration::fixture(
                Shared::try_new(&topology.coordinator.runtime.allocation_budget, || {
                    TestFactory {
                        controls: Arc::clone(&topology.controls),
                    }
                })
                .map_err(|error| {
                    ErrorNGError::Error(format!("fixture factory admission refused: {error}"))
                })?
                .map(|value| value as &dyn DriverFactory),
                identity,
            ),
        );
        let decision = auth
            .service
            .authorize(
                principal.user_id,
                principal.credential_generation,
                &Permission::AnyRole(vec![rbac::SYSTEM_ADMIN_ROLE_CODE.into()]),
            )
            .await?;
        let asset = service
            .import_scl(SOURCE.as_bytes().to_vec(), principal.clone())
            .await?;
        Ok(Self {
            topology,
            service,
            digest: asset.digest,
            principal,
            decision,
            directory,
            auth,
        })
    }

    fn request(&self, base: &str) -> Result<PublicationRequest, NGError> {
        let target = if base == "create" {
            PublicationTarget::Create
        } else {
            PublicationTarget::Extend {
                channel_id: 1,
                base_revision: base.parse()?,
            }
        };
        let contract = IedContract {
            substitution: vec![],
            manufacturer: None,
            model: None,
            firmware: None,
            domains: vec!["PlantDomain".into()],
            documents: Vec::new(),
            parts: Vec::new(),
        };
        let mapping = MappingRequest {
            server: 0,
            access_point: Some("Main".into()),
            reports: Vec::new(),
            points: vec![
                PointMapping {
                    name: "status".into(),
                    key: "status".into(),
                    r#type: DataPointType::Telemetry,
                    unit: None,
                    purpose: MappingPurpose::Read {
                        value: field(&[("Ind", None), ("stVal", None)]),
                        quality: Some(field(&[("Ind", None), ("q", None)])),
                        source_time: Some(field(&[("Ind", None), ("t", None)])),
                    },
                },
                PointMapping {
                    name: "array".into(),
                    key: "array-1".into(),
                    r#type: DataPointType::Attribute,
                    unit: Some("A".into()),
                    purpose: MappingPurpose::Read {
                        value: field(&[("Vector", None), ("mag", Some(1)), ("f", None)]),
                        quality: None,
                        source_time: None,
                    },
                },
            ],
        };
        Ok(PublicationRequest {
            acquisition: PublicationAcquisition::Mms {
                mapping,
                contract: Box::new(contract),
            },
            target,

            channel: PublicationChannel {
                name: "complete-engineering".into(),
                driver_id: 1,
                status: Status::Disabled,
                period: Some(1000),
                report_type: StoredReportType::Change,
                connection_policy: ConnectionPolicy::default(),
                connection_config: serde_json::json!({"protocol":"mms","transport":{"kind":"tcp","host":"127.0.0.1","port":102},"association":{}}),
            },
        })
    }

    async fn admitted(
        &self,
        request: PublicationRequest,
    ) -> Result<ReviewedProject, Box<dyn StdError>> {
        let preview = self
            .service
            .prepare_publication_fixture(
                self.digest,
                request.clone(),
                Arc::clone(&self.topology.coordinator),
            )
            .await?
            .preview();
        let expected = preview.page.preview_digest;
        drop(preview);
        let proposal = self
            .service
            .prepare_publication_fixture(
                self.digest,
                request,
                Arc::clone(&self.topology.coordinator),
            )
            .await?;
        Ok(proposal.reviewed_fixture(expected, self.principal.clone(), self.decision)?)
    }

    async fn count(&self, table: &str) -> Result<i64, Box<dyn StdError>> {
        let row = self
            .topology
            .db
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                format!("SELECT COUNT(*) AS count FROM {table}"),
            ))
            .await?
            .ok_or("no count row")?;
        Ok(row.try_get("", "count")?)
    }
    async fn close(self) -> Result<(), Box<dyn StdError>> {
        self.service.shutdown().await?;
        self.topology.coordinator.shutdown().await?;
        self.topology.coordinator.collector.stop().await?;
        self.topology
            .coordinator
            .runtime
            .shutdown(Instant::now() + TimeDuration::from_secs(10))
            .await?;
        self.auth.service.stop().await?;
        self.topology.db.clone().close().await?;
        drop(self.directory);
        Ok(())
    }
}

fn field(parts: &[(&str, Option<u32>)]) -> FieldTarget {
    FieldTarget {
        functional_constraint: None,
        domain: "PlantDomain".into(),
        logical_node: "GGIO1".into(),
        path: parts
            .iter()
            .map(|(name, index)| NodeComponent {
                name: (*name).into(),
                indices: index.iter().copied().collect(),
            })
            .collect(),
    }
}

#[tokio::test]
async fn complete_publication_preserves_ids_provenance_and_exact_attribute_role(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    let proposal = fixture.admitted(fixture.request("1")?).await?;
    let receipt = fixture
        .topology
        .coordinator
        .publish_fixture(proposal)
        .await?;
    assert_eq!(receipt.configuration.desired_revision, "2");
    assert_eq!(receipt.configuration.applied_revision.as_deref(), Some("2"));
    assert_eq!(receipt.configuration.state, ConfigurationState::Disabled);
    assert_eq!(receipt.publication.source_digest, fixture.digest);
    let before = topology_fixture(&fixture.topology.db, 1).await?;
    assert_eq!(before.devices.len(), 1);
    assert_eq!(before.devices[0].1.len(), 2);
    assert_eq!(
        before.devices[0]
            .0
            .driver_config
            .as_ref()
            .ok_or("missing native device")?["logicalDevice"],
        "PlantDomain"
    );
    assert_eq!(before.devices[0].1[1].r#type, DataPointType::Attribute);
    assert_eq!(before.devices[0].1[1].unit.as_deref(), Some("A"));
    let mut next = fixture.request("2")?;
    mms_mut(&mut next)?.0.points[0].name = "reviewed name".into();
    let proposal = fixture.admitted(next).await?;
    let receipt = fixture
        .topology
        .coordinator
        .publish_fixture(proposal)
        .await?;
    assert_eq!(receipt.configuration.desired_revision, "3");
    let after = topology_fixture(&fixture.topology.db, 1).await?;
    assert_eq!(before.devices[0].0.id, after.devices[0].0.id);
    assert_eq!(before.devices[0].1[0].id, after.devices[0].1[0].id);
    assert_eq!(before.devices[0].1[1].id, after.devices[0].1[1].id);
    assert_eq!(after.devices[0].1[0].name, "reviewed name");
    assert_eq!(fixture.count("engineering_publication").await?, 2);
    assert_eq!(
        fixture
            .topology
            .coordinator
            .publication_store
            .current(1)
            .await?
            .ok_or("missing provenance")?
            .desired_revision,
        "3"
    );
    fixture.close().await
}

/// An omitted action and unrelated points survive a late insertion rollback and a successful retry.
#[tokio::test]
async fn partial_mapping_keeps_actions_and_rolls_back_every_edited_field(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    let coordinator = &fixture.topology.coordinator;
    let db = &fixture.topology.db;
    let store = &coordinator.publication_store;
    let initial = fixture.admitted(fixture.request("1")?).await?;
    coordinator.publish_fixture(initial).await?;
    let device_id = topology_fixture(db, 1).await?.devices[0].0.id;

    // Seed a historical Action. The IEC runtime rejects new Actions during activation.
    let setup = db.begin().await?;
    setup
        .execute_raw(statement(
            "INSERT INTO action(device_id,name,command,inputs,target) VALUES(?,?,?,?,json_object('kind','parameters'))",
            [
                device_id.into(),
                "prior action".into(),
                "prior command".into(),
                serde_json::json!([]).into(),
            ],
        ))
        .await?;
    setup.commit().await?;
    let before = topology_fixture(db, 1).await?;
    let [action] = before.devices[0].2.as_slice() else {
        return Err("expected one persisted Action on the retained device".into());
    };
    let prior_cfg = ConfigurationRow::read(db, 1).await?;
    let prior_receipt = store.current(1).await?.ok_or("missing prior receipt")?;
    let prior_usage = store.usage().await?;
    assert_eq!(prior_usage.0, 1);
    assert!(prior_usage.1 > 0);

    let mut request = fixture.request("2")?;
    mms_mut(&mut request)?.0.points.truncate(1);
    mms_mut(&mut request)?.0.points[0].name = "explicitly edited".into();
    let preview = fixture
        .service
        .prepare_publication_fixture(fixture.digest, request.clone(), Arc::clone(coordinator))
        .await?
        .preview();
    assert!(preview.page.removed.is_empty());
    assert_eq!(preview.page.device_ids, [Some(device_id)]);
    let reviewed_digest = preview.page.preview_digest;
    drop(preview);

    // Distinct trigger failures prove omission never deletes the existing action.
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        format!(
            "CREATE TRIGGER refuse_reviewed_action_publication BEFORE INSERT ON engineering_publication
             WHEN NEW.channel_id = 1 AND NEW.desired_revision = 3 BEGIN
               SELECT CASE WHEN NOT EXISTS (SELECT 1 FROM action WHERE id = {})
                 THEN RAISE(ABORT, 'prior Action was lost') END;
               SELECT RAISE(ABORT, 'publication stopped with prior action retained');
             END",
            action.id
        ),
    ))
    .await?;
    let attempt = fixture
        .service
        .prepare_publication_fixture(fixture.digest, request.clone(), Arc::clone(coordinator))
        .await?;
    let attempt =
        attempt.reviewed_fixture(reviewed_digest, fixture.principal.clone(), fixture.decision)?;
    let failed = coordinator.publish_fixture(attempt).await;
    assert!(matches!(
        failed,
        Err(NGError::StorageError(error))
            if matches!(database_cause(&error), Some(DbErr::Exec(RuntimeErr::SqlxError(error)))
            if error.as_database_error().is_some_and(|cause|
                cause.code().as_deref() == Some("1811")
                    && cause.message() == "publication stopped with prior action retained"))
    ));
    let restored = topology_fixture(db, 1).await?;
    assert_eq!(restored.channel, before.channel);
    assert_eq!(restored.devices, before.devices);
    assert_eq!(ConfigurationRow::read(db, 1).await?, prior_cfg);
    assert_eq!(store.current(1).await?, Some(prior_receipt));
    assert_eq!(store.usage().await?, prior_usage);
    assert_eq!(fixture.count("engineering_publication").await?, 1);

    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "DROP TRIGGER refuse_reviewed_action_publication",
    ))
    .await?;
    let retry = fixture
        .service
        .prepare_publication_fixture(fixture.digest, request, Arc::clone(coordinator))
        .await?;
    let retry =
        retry.reviewed_fixture(reviewed_digest, fixture.principal.clone(), fixture.decision)?;
    let receipt = coordinator.publish_fixture(retry).await?;
    assert_eq!(receipt.configuration.desired_revision, "3");
    assert_eq!(receipt.configuration.applied_revision.as_deref(), Some("3"));
    assert_eq!(receipt.configuration.state, ConfigurationState::Disabled);
    assert_eq!(receipt.publication.base_revision.as_deref(), Some("2"));
    assert_ne!(
        receipt.publication.preview_digest, reviewed_digest,
        "the final proof also binds the commissioning target and selection"
    );
    assert_eq!(receipt.publication.source_digest, fixture.digest);
    assert_eq!(store.current(1).await?, Some(receipt.publication));
    let after = topology_fixture(db, 1).await?;
    assert_eq!(after.devices.len(), 1);
    assert_eq!(after.devices[0].0.id, device_id);
    assert_eq!(after.devices[0].1[0].name, "explicitly edited");
    assert_eq!(after.devices[0].1[1], before.devices[0].1[1]);
    assert_eq!(after.devices[0].2, before.devices[0].2);
    assert_eq!(fixture.count("engineering_publication").await?, 2);
    let usage = store.usage().await?;
    assert_eq!(usage.0, 2);
    assert!(usage.1 > prior_usage.1);
    fixture.close().await
}

#[tokio::test]
async fn final_validation_rejection_rolls_back_every_row_and_source_reference(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    let proposal = fixture.admitted(fixture.request("1")?).await?;
    fixture
        .topology
        .controls
        .invalid_point
        .store(true, Ordering::Release);
    assert!(matches!(
        fixture.topology.coordinator.publish_fixture(proposal).await,
        Err(NGError::ConfigurationError(_))
    ));
    assert_eq!(fixture.count("device").await?, 0);
    assert_eq!(fixture.count("point").await?, 0);
    assert_eq!(fixture.count("engineering_publication").await?, 0);
    assert_eq!(fixture.topology.state(1).await?.desired_revision, 1);
    assert_eq!(fixture.topology.controls.created.load(Ordering::Acquire), 0);
    fixture.close().await
}

#[tokio::test]
async fn stale_revision_policy_or_logout_cannot_commit_a_prepared_publication(
) -> Result<(), Box<dyn StdError>> {
    for scenario in ["revision", "policy", "logout"] {
        let fixture = PublicationFixture::new(16).await?;
        let proposal = fixture.admitted(fixture.request("1")?).await?;
        let db = &fixture.topology.db;
        let sql = match scenario {
            "revision" => "UPDATE channel_configuration SET desired_revision=2 WHERE channel_id=1",
            "policy" => "UPDATE auth_policy_state SET revision=revision+1 WHERE id=1",
            _ => "UPDATE auth_session SET revoked_at=unixepoch()",
        };
        db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await?;
        let result = fixture.topology.coordinator.publish_fixture(proposal).await;
        if scenario == "revision" {
            assert!(matches!(result, Err(NGError::ConfigurationConflict(_))));
        } else {
            assert!(matches!(
                result,
                Err(NGError::Authentication(AuthError::Forbidden))
            ));
        }
        assert_eq!(fixture.count("device").await?, 0);
        assert_eq!(fixture.count("point").await?, 0);
        assert_eq!(fixture.count("engineering_publication").await?, 0);
        fixture.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn durable_quota_rejects_the_entire_next_revision_and_cascade_releases_it(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(1).await?;
    let first = fixture.admitted(fixture.request("1")?).await?;
    fixture.topology.coordinator.publish_fixture(first).await?;
    let mut amended = fixture.request("2")?;
    mms_mut(&mut amended)?.0.points[0].name = "publishable change".into();
    let next = fixture.admitted(amended).await?;
    assert!(matches!(
        fixture.topology.coordinator.publish_fixture(next).await,
        Err(NGError::ResourceExhausted(_))
    ));
    assert_eq!(fixture.topology.state(1).await?.desired_revision, 2);
    assert_eq!(fixture.count("engineering_publication").await?, 1);
    let sample = fixture.topology.coordinator.publication_quota();
    assert_eq!(sample.max_publications.0, 1);
    assert_eq!(sample.refused_publication_count.0, 1);
    assert_eq!(sample.refused_publication_bytes.0, 0);
    let before_release = fixture
        .topology
        .coordinator
        .publication_usage()
        .await
        .ok_or("durable publication usage is missing")?;
    assert_eq!(before_release.used_count.0, 1);
    assert!(before_release.used_bytes.0 > 0);
    fixture
        .topology
        .editor
        .apply_fixture(ConfigurationChange::DeleteChannel(1))
        .await?;
    let usage = fixture
        .topology
        .db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT used_count,used_bytes FROM engineering_publication_capacity WHERE singleton=1",
        ))
        .await?
        .ok_or("missing capacity")?;
    assert_eq!(usage.try_get::<i64>("", "used_count")?, 0);
    assert_eq!(usage.try_get::<i64>("", "used_bytes")?, 0);
    let released = fixture
        .topology
        .coordinator
        .publication_usage()
        .await
        .ok_or("released durable publication usage is missing")?;
    assert_eq!((released.used_count.0, released.used_bytes.0), (0, 0));
    fixture.close().await
}

#[tokio::test]
async fn unconfirmed_old_stop_keeps_historical_applied_and_prevents_a_second_driver(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    fixture.topology.coordinator.reactivate(1, 1).await?;
    fixture
        .topology
        .controls
        .fail_stop
        .store(true, Ordering::Release);
    let proposal = fixture.admitted(fixture.request("1")?).await?;
    let receipt = fixture
        .topology
        .coordinator
        .publish_fixture(proposal)
        .await?;
    assert_eq!(receipt.configuration.state, ConfigurationState::Failed);
    assert_eq!(receipt.configuration.desired_revision, "2");
    assert_eq!(receipt.configuration.applied_revision.as_deref(), Some("1"));
    assert!(receipt
        .configuration
        .last_error
        .as_deref()
        .is_some_and(|error| error.contains("stop")));
    assert_eq!(fixture.topology.controls.created.load(Ordering::Acquire), 1);
    fixture
        .topology
        .controls
        .fail_stop
        .store(false, Ordering::Release);
    fixture.topology.coordinator.reactivate(1, 2).await?;
    assert_eq!(
        fixture.topology.state(1).await?.state,
        ConfigurationState::Disabled
    );
    assert_eq!(fixture.topology.state(1).await?.desired_revision, 2);
    fixture.close().await
}

/// The former SQL projection and comparison pages are not native driver inputs.
#[tokio::test]
async fn committed_projection_is_released_before_the_driver_factory_runs(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    let coordinator = Arc::clone(&fixture.topology.coordinator);
    let projection = coordinator.original.category(32 * 1024 * 1024)?;
    let mut input = fixture.admitted(fixture.request("1")?).await?;
    input.projection = Some(projection.clone());
    fixture
        .topology
        .controls
        .pause_factory
        .store(true, Ordering::Release);
    let waiter = tokio::spawn(async move { coordinator.publish_fixture(input).await });
    time::timeout(
        Duration::from_secs(3),
        fixture.topology.controls.entering_factory.notified(),
    )
    .await?;
    let held = projection.used_bytes();
    fixture.topology.controls.release_factory.notify_one();
    let receipt = waiter.await??;
    assert_eq!(receipt.configuration.applied_revision.as_deref(), Some("2"));
    assert_eq!(fixture.count("engineering_publication").await?, 1);
    assert_eq!(
        held, 0,
        "SQL projection still charged during native startup"
    );
    assert_eq!(projection.used_bytes(), 0);
    fixture.close().await
}

#[tokio::test]
async fn committed_publication_survives_its_http_observer_leaving() -> Result<(), Box<dyn StdError>>
{
    let fixture = PublicationFixture::new(16).await?;
    fixture
        .topology
        .controls
        .pause_factory
        .store(true, Ordering::Release);
    let proposal = fixture.admitted(fixture.request("1")?).await?;
    let coordinator = Arc::clone(&fixture.topology.coordinator);
    let waiter = tokio::spawn(async move { coordinator.publish_fixture(proposal).await });
    time::timeout(
        Duration::from_secs(3),
        fixture.topology.controls.entering_factory.notified(),
    )
    .await?;
    assert_eq!(fixture.count("engineering_publication").await?, 1);
    waiter.abort();
    assert!(waiter.await.is_err());
    fixture.topology.controls.release_factory.notify_one();
    fixture.topology.coordinator.shutdown().await?;
    assert_eq!(
        fixture.topology.state(1).await?.state,
        ConfigurationState::Disabled
    );
    assert_eq!(fixture.topology.state(1).await?.applied_revision, Some(2));
    fixture.close().await
}

#[tokio::test]
async fn corrupt_original_cannot_be_published_from_a_cached_declaration(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    fixture
        .service
        .prepare_publication_fixture(
            fixture.digest,
            fixture.request("1")?,
            Arc::clone(&fixture.topology.coordinator),
        )
        .await?;
    let original = fixture
        .directory
        .path()
        .join("assets")
        .join(format!("{}.source", fixture.digest));
    assert!(
        original.is_file(),
        "publication must verify the actual digest source"
    );
    fs::write(original, b"changed")?;
    assert!(matches!(
        fixture
            .service
            .prepare_publication_fixture(
                fixture.digest,
                fixture.request("1")?,
                Arc::clone(&fixture.topology.coordinator)
            )
            .await,
        Err(NGError::Engineering(_))
    ));
    assert_eq!(fixture.count("engineering_publication").await?, 0);
    assert_eq!(fixture.count("point").await?, 0);
    fixture.close().await
}

#[tokio::test]
async fn global_device_name_is_checked_at_preview_and_writer() -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    let mut first = fixture.request("create")?;
    first.channel.status = Status::Enabled;
    let mut competing = first.clone();
    competing.channel.name = "competing-engineering".into();
    let first = fixture.admitted(first).await?;
    let competing_preview = fixture.admitted(competing.clone()).await?;
    let coordinator = &fixture.topology.coordinator;
    let active = coordinator.publish_fixture(first).await?;
    assert_eq!(active.configuration.state, ConfigurationState::Active);

    assert!(matches!(
        fixture.admitted(competing).await,
        Err(error) if matches!(
            error.downcast_ref::<NGError>(),
            Some(NGError::ConfigurationConflict(message)) if message.contains("PlantDomain")
        )
    ));
    assert!(matches!(
        coordinator.publish_fixture(competing_preview).await,
        Err(NGError::ConfigurationConflict(message)) if message.contains("PlantDomain")
    ));
    assert_eq!(fixture.count("engineering_publication").await?, 1);
    assert_eq!(fixture.count("channel").await?, 2);
    assert_eq!(fixture.count("device").await?, 1);
    assert_eq!(fixture.count("point").await?, 2);
    assert_eq!(
        fixture
            .topology
            .state(active.publication.channel_id)
            .await?
            .state,
        ConfigurationState::Active
    );
    fixture.close().await
}

#[tokio::test]
async fn exact_reactivation_verifies_published_source_and_supporting_originals(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    let mut request = declared_request(&fixture, "1").await?;
    request.channel.status = Status::Enabled;
    let document = request
        .acquisition
        .contract()
        .and_then(|contract| contract.documents.first())
        .ok_or("missing publication document")?
        .digest;
    let published = fixture
        .topology
        .coordinator
        .publish_fixture(fixture.admitted(request).await?)
        .await?;
    assert_eq!(published.configuration.state, ConfigurationState::Active);
    assert_eq!(published.configuration.desired_revision, "2");
    assert_eq!(
        published.configuration.applied_revision.as_deref(),
        Some("2")
    );

    for digest in [fixture.digest, document] {
        let path = fixture
            .directory
            .path()
            .join("assets")
            .join(format!("{digest}.source"));
        let original = fs::read(&path)?;
        let mut changed = original.clone();
        changed[0] ^= 1;
        fs::write(&path, changed)?;
        let created = fixture.topology.controls.created.load(Ordering::Acquire);
        assert!(matches!(
            fixture.topology.coordinator.reactivate(1, 2).await,
            Err(NGError::Engineering(EngineeringError::Integrity(
                "source SHA-256 differs from catalog"
            )))
        ));
        assert_eq!(
            fixture.topology.controls.created.load(Ordering::Acquire),
            created
        );
        let state = fixture.topology.state(1).await?;
        assert_eq!(state.state, ConfigurationState::Active);
        assert_eq!(state.desired_revision, 2);
        assert_eq!(state.applied_revision, Some(2));
        fs::write(&path, original)?;
    }

    fixture.topology.coordinator.reactivate(1, 2).await?;
    let restored = fixture.topology.state(1).await?;
    assert_eq!(restored.state, ConfigurationState::Active);
    assert_eq!(restored.desired_revision, 2);
    assert_eq!(restored.applied_revision, Some(2));
    assert_eq!(fixture.count("engineering_publication").await?, 1);
    fixture.close().await
}

/// A complete declaration set is revised with topology, without becoming native configuration.
#[tokio::test]
async fn ied_contract_binds_exact_sources_parts_and_revision_without_service_grants(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    let mut request = declared_request(&fixture, "1").await?;
    let preview = fixture
        .service
        .prepare_publication_fixture(
            fixture.digest,
            request.clone(),
            Arc::clone(&fixture.topology.coordinator),
        )
        .await?
        .preview();
    assert_eq!(
        preview.page.contract,
        request.acquisition.contract().cloned()
    );
    let stale = preview.page.preview_digest;
    drop(preview);
    mms_mut(&mut request)?.1.firmware = Some("declared-v2".into());
    let changed = fixture
        .service
        .prepare_publication_fixture(
            fixture.digest,
            request.clone(),
            Arc::clone(&fixture.topology.coordinator),
        )
        .await?;
    assert!(matches!(
        changed.reviewed_fixture(stale, fixture.principal.clone(), fixture.decision),
        Err(NGError::ConfigurationConflict(_))
    ));
    let proposal = fixture.admitted(request.clone()).await?;
    let receipt = fixture
        .topology
        .coordinator
        .publish_fixture(proposal)
        .await?;
    assert_eq!(receipt.contract, request.acquisition.contract().cloned());
    assert!(matches!(
        fixture
            .topology
            .coordinator
            .publication_store
            .current_contract(1, 32)
            .await,
        Err(NGError::ResourceExhausted(_))
    ));
    let current = fixture.service.current_contract(1).await?;
    let record = current.page.as_ref().ok_or("current contract missing")?;
    assert_eq!(
        &record.contract,
        request.acquisition.contract().ok_or("MMS contract")?
    );
    assert_eq!(
        record.publication.desired_revision,
        receipt.configuration.desired_revision
    );
    let serialized = serde_json::to_value(&record.contract)?;
    assert!(serialized.get("verified").is_none());
    assert_eq!(serialized["parts"][0]["edition"]["amendment"], 1);
    assert_eq!(serialized["parts"][1]["edition"]["amendment"], 0);
    assert_eq!(fixture.count("engineering_publication_document").await?, 1);
    assert!(fixture
        .topology
        .db
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "DELETE FROM engineering_publication_document"
        ))
        .await
        .is_err());
    let topology = topology_fixture(&fixture.topology.db, 1).await?;
    assert!(topology.channel.driver_config.get("contract").is_none());
    assert!(topology.channel.driver_config.get("mode").is_none());
    assert!(topology
        .channel
        .driver_config
        .get("serverEdition")
        .is_none());
    let digest = request
        .acquisition
        .contract()
        .ok_or("MMS contract")?
        .documents[0]
        .digest;
    assert!(fixture
        .topology
        .db
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "DELETE FROM engineering_asset WHERE digest=?",
            [digest.to_string().into()]
        ))
        .await
        .is_err());
    drop(current);
    let row = topology.channel;
    fixture
        .topology
        .editor
        .apply_fixture(ConfigurationChange::UpdateChannel(Box::new(
            UpdateChannel {
                id: row.id,
                name: "ordinary channel edit".into(),
                retained_driver_fields: vec![],
                driver_id: row.driver_id,
                collection_type: row.collection_type,
                period: row.period,
                report_type: row.report_type,
                connection_policy: serde_json::from_value(row.connection_policy)?,
                driver_config: row.driver_config,
            },
        )))
        .await?;
    assert!(fixture.service.current_contract(1).await?.page.is_none());
    // Historical references remain protected after an ordinary desired edit.
    assert!(fixture
        .topology
        .db
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "DELETE FROM engineering_asset WHERE digest=?",
            [digest.to_string().into()]
        ))
        .await
        .is_err());
    fixture
        .topology
        .db
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "DELETE FROM channel WHERE id=1",
        ))
        .await?;
    assert_eq!(fixture.count("engineering_publication_document").await?, 0);
    let quota = fixture
        .topology
        .db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT used_count,used_bytes FROM engineering_publication_capacity WHERE singleton=1",
        ))
        .await?
        .ok_or("missing quota")?;
    assert_eq!(quota.try_get::<i64>("", "used_count")?, 0);
    assert_eq!(quota.try_get::<i64>("", "used_bytes")?, 0);
    fixture.close().await
}

/// The real original-store path validates byte identity rather than trusting cached models.
async fn declared_request(
    fixture: &PublicationFixture,
    base: &str,
) -> Result<PublicationRequest, Box<dyn StdError>> {
    let bytes = [
        b"Laboratory combined PICS/PIXIT\0".as_slice(),
        &vec![0xff; 65_539],
    ]
    .concat();
    let info = fixture
        .service
        .import_document(bytes, fixture.principal.clone())
        .await?;
    let mut request = fixture.request(base)?;
    mms_mut(&mut request)?.1.manufacturer = Some("Laboratory vendor".into());
    mms_mut(&mut request)?.1.model = Some("test-only-declaration".into());
    mms_mut(&mut request)?.1.documents = vec![DocumentReference {
        digest: info.digest,
        roles: vec![DocumentRole::Pics, DocumentRole::Pixit],
        label: "Combined laboratory statements".into(),
        locator: Some("pp 1-8".into()),
    }];
    mms_mut(&mut request)?.1.parts = vec![
        PartDeclaration {
            part: StandardPart::Acsi72,
            edition: Edition {
                major: 2,
                amendment: 1,
            },
            publication: "IEC 61850-7-2:2010+A1:2020".into(),
            sources: vec![info.digest],
        },
        PartDeclaration {
            part: StandardPart::Mapping81,
            edition: Edition {
                major: 2,
                amendment: 0,
            },
            publication: "IEC 61850-8-1:2011".into(),
            sources: vec![info.digest],
        },
    ];
    Ok(request)
}

#[tokio::test]
async fn missing_corrupt_wrong_role_or_unbound_ied_evidence_cannot_prepare_publication(
) -> Result<(), Box<dyn StdError>> {
    for scenario in ["missing", "corrupt", "wrongRole", "unboundLD"] {
        let fixture = PublicationFixture::new(16).await?;
        let mut request = declared_request(&fixture, "1").await?;
        let digest = request
            .acquisition
            .contract()
            .ok_or("MMS contract")?
            .documents[0]
            .digest;
        match scenario {
            "missing" => {
                fixture
                    .topology
                    .db
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "DELETE FROM engineering_asset WHERE digest=?",
                        [digest.to_string().into()],
                    ))
                    .await?;
            }
            "corrupt" => {
                let path = fixture
                    .directory
                    .path()
                    .join("assets")
                    .join(format!("{digest}.source"));
                let mut bytes = fs::read(&path)?;
                bytes[65_536] ^= 1;
                fs::write(path, bytes)?;
            }
            "wrongRole" => {
                mms_mut(&mut request)?.1.documents[0].digest = fixture.digest;
                for part in &mut mms_mut(&mut request)?.1.parts {
                    part.sources = vec![fixture.digest];
                }
            }
            _ => {
                mms_mut(&mut request)?.1.domains = vec!["otherLD".into()];
            }
        }
        let result = fixture
            .service
            .prepare_publication_fixture(
                fixture.digest,
                request,
                Arc::clone(&fixture.topology.coordinator),
            )
            .await;
        assert!(result.is_err(), "{scenario}");
        assert_eq!(fixture.count("engineering_publication").await?, 0);
        assert_eq!(fixture.count("device").await?, 0);
        assert_eq!(fixture.count("point").await?, 0);
        fixture.close().await?;
    }
    Ok(())
}

/// Actual NSD originals can support namespace citations without becoming vendor statements.
#[tokio::test]
async fn namespace_standard_references_publish_atomically_without_acquiring_pics_roles(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    let namespace = fixture
        .service
        .import_nsd(
            NsdRole::Data,
            include_bytes!(
                "../../../ng-gateway-protocols/iec61850/tests/fixtures/goose-engineering/acsi.nsd"
            )
            .to_vec(),
            fixture.principal.clone(),
        )
        .await?;
    let mut request = declared_request(&fixture, "1").await?;
    let contract = mms_mut(&mut request)?.1;
    contract.documents.push(DocumentReference {
        digest: namespace.digest,
        roles: vec![DocumentRole::StandardReference],
        label: "Synthetic namespace ownership evidence".into(),
        locator: None,
    });
    contract.parts[0].sources = vec![namespace.digest];
    contract.parts[0].edition.amendment = 0;
    let before = ConfigurationRow::read(&fixture.topology.db, 1).await?;
    for roles in [
        vec![DocumentRole::Pics],
        vec![DocumentRole::Pixit],
        vec![DocumentRole::Mics],
        vec![DocumentRole::Tics],
        vec![DocumentRole::VendorDocumentation],
        vec![DocumentRole::StandardReference, DocumentRole::Pics],
    ] {
        let mut invalid = request.clone();
        mms_mut(&mut invalid)?.1.documents[1].roles = roles;
        assert!(matches!(
            fixture.admitted(invalid).await,
            Err(error) if matches!(error.downcast_ref::<NGError>(), Some(NGError::ConfigurationError(_)))
        ));
        assert_eq!(
            ConfigurationRow::read(&fixture.topology.db, 1).await?,
            before
        );
        for table in [
            "engineering_publication",
            "engineering_publication_document",
            "device",
            "point",
        ] {
            assert_eq!(fixture.count(table).await?, 0, "{table}");
        }
    }
    let proposal = fixture.admitted(request.clone()).await?;
    let receipt = fixture
        .topology
        .coordinator
        .publish_fixture(proposal)
        .await?;
    assert_eq!(receipt.contract, request.acquisition.contract().cloned());
    assert_eq!(fixture.count("engineering_publication_document").await?, 2);
    assert_eq!(
        fixture.service.asset_info(namespace.digest).await?.source,
        namespace.source,
        "a documentary role cannot rewrite parsed original provenance"
    );
    assert!(
        fixture
            .topology
            .db
            .execute_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "DELETE FROM engineering_asset WHERE digest=?",
                [namespace.digest.to_string().into()],
            ))
            .await
            .is_err(),
        "published namespace dependency remains durable"
    );
    fixture.close().await
}

#[tokio::test]
async fn source_disappearing_after_review_rolls_back_contract_and_topology_in_writer(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    let request = declared_request(&fixture, "1").await?;
    let digest = request
        .acquisition
        .contract()
        .ok_or("MMS contract")?
        .documents[0]
        .digest;
    let proposal = fixture.admitted(request).await?;
    fixture
        .topology
        .db
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "DELETE FROM engineering_asset WHERE digest=?",
            [digest.to_string().into()],
        ))
        .await?;
    assert!(matches!(
        fixture.topology.coordinator.publish_fixture(proposal).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert_eq!(fixture.count("engineering_publication_document").await?, 0);
    assert_eq!(fixture.count("engineering_publication").await?, 0);
    assert_eq!(fixture.count("device").await?, 0);
    fixture.close().await
}

#[tokio::test]
async fn failed_contract_reference_insert_rolls_back_whole_publication_and_quota(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    let proposal = fixture
        .admitted(declared_request(&fixture, "create").await?)
        .await?;
    fixture.topology.db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,"CREATE TRIGGER injected_document_failure BEFORE INSERT ON engineering_publication_document BEGIN SELECT RAISE(ABORT,'injected reference fault'); END")).await?;
    assert!(fixture
        .topology
        .coordinator
        .publish_fixture(proposal)
        .await
        .is_err());
    for (table, expected) in [
        ("channel", 1),
        ("device", 0),
        ("point", 0),
        ("engineering_publication", 0),
        ("engineering_publication_document", 0),
    ] {
        assert_eq!(fixture.count(table).await?, expected, "{table}");
    }
    let quota = fixture
        .topology
        .db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT used_count,used_bytes FROM engineering_publication_capacity WHERE singleton=1",
        ))
        .await?
        .ok_or("missing quota")?;
    assert_eq!(quota.try_get::<i64>("", "used_count")?, 0);
    assert_eq!(quota.try_get::<i64>("", "used_bytes")?, 0);
    fixture.close().await
}

#[tokio::test]
async fn publication_material_rejection_never_writes_review_or_desired_references(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    fixture
        .topology
        .controls
        .material_required
        .store(true, Ordering::Release);
    fixture
        .topology
        .controls
        .material_invalid
        .store(true, Ordering::Release);
    let before = fixture.topology.state(1).await?;
    assert!(
        matches!(fixture.service.prepare_publication_fixture(fixture.digest, fixture.request("1")?, Arc::clone(&fixture.topology.coordinator)).await,
        Err(NGError::Material(MaterialError::Invalid(message))) if message.contains("material rejected"))
    );
    assert_eq!(fixture.topology.state(1).await?, before);
    for table in ["engineering_publication", "device", "point"] {
        assert_eq!(fixture.count(table).await?, 0);
    }
    assert_eq!(fixture.topology.controls.created.load(Ordering::Acquire), 0);
    fixture.close().await
}

#[tokio::test]
async fn publication_writer_rechecks_originals_before_advancing_desired_revision(
) -> Result<(), Box<dyn StdError>> {
    let fixture = PublicationFixture::new(16).await?;
    fixture
        .topology
        .controls
        .material_required
        .store(true, Ordering::Release);
    let proposal = fixture.admitted(fixture.request("1")?).await?;
    let before = fixture.topology.state(1).await?;
    fixture
        .topology
        .controls
        .verify_invalid
        .store(true, Ordering::Release);
    assert!(
        matches!(fixture.topology.coordinator.publish_fixture(proposal).await,
        Err(NGError::Material(MaterialError::Invalid(message))) if message.contains("writer verification"))
    );
    assert_eq!(fixture.topology.state(1).await?, before);
    assert_eq!(
        fixture
            .topology
            .controls
            .material_verifications
            .load(Ordering::Acquire),
        1
    );
    for table in ["engineering_publication", "device", "point"] {
        assert_eq!(fixture.count(table).await?, 0);
    }
    fixture.close().await
}

/// Borrow only the explicit MMS branch in this MMS publication fixture.
fn mms_mut(
    request: &mut PublicationRequest,
) -> Result<(&mut MappingRequest, &mut IedContract), NGError> {
    match &mut request.acquisition {
        PublicationAcquisition::Mms { mapping, contract } => Ok((mapping, contract)),
        PublicationAcquisition::Goose { .. } => Err(NGError::InvalidStateError(
            "MMS fixture has GOOSE acquisition".into(),
        )),
    }
}
