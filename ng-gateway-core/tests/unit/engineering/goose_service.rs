//! Real asset/catalog/output ownership with synthetic captured wire descriptors.
//! This suite proves host preflight behavior, not independent IED conformance.

use super::{
    super::{
        goose::{Input, NamespaceOriginal, Planner},
        namespace,
        view::PageBudget,
    },
    EngineeringService, Job, PageReservation, Source, SourceCommit,
};
use bytes::Bytes;
use chrono::Utc;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ng_driver_iec61850::{
    dispatch::IecConnector,
    goose::configuration::{self, GooseConfig},
};
use ng_gateway_domain::{
    authentication::AuthenticationAuthority,
    domain::{
        engineering::{AssetInfo, AssetSelection, AssetSource, XmlEncoding},
        engineering_goose::SourceRequest,
        engineering_goose_publication::{self as intent, MappingRequest, Step, Tag, TrafficDomain},
        engineering_publication::{
            EngineeringPublicationRecord, PublicationAcquisition, PublicationChannel,
            PublicationRequest, PublicationTarget,
        },
        ied_contract::{CapturedContract, CapturedDeclarations},
    },
    error::{engineering::EngineeringError, NGError},
    ports::engineering::Engineering,
    settings::EngineeringSettings,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_native::{
    budget::HostBudgetProvider, engineering_model::EngineeringModelInputProvider,
};
use ng_gateway_sdk::{
    engineering::{
        declarations::{
            DocumentReference, DocumentRole, Edition, IedContract, PartDeclaration, StandardPart,
        },
        model_input::{ModelBounds, ModelInput},
        namespaces::{MappingPrimitive, NamespaceBasis, NamespaceService},
        AssetDigest, CapturedDeclarationProvenance, CompileContext, Compiled, DeclarationSource,
        NsdRole, Original, Originals, Provenance, ReadContext,
    },
    error::DriverError,
    ffi::{budget::HostBudget, engineering_model::NativeEngineeringModelInputs},
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ng_gateway_sdk::{
    southward::{
        model::{ChannelModel, ConnectionPolicy, DeviceModel, PointModel},
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
    },
    supervision::{converter::SouthwardModelConverter, protocol::Connector},
};
use ng_gateway_test_support::sqlite_rows::ConfigurationRow;
use ng_proto_iec61850::error::ProtocolError;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use serde_json::{json, Value};
use std::{cell::Cell, error::Error, num::NonZeroU64, sync::Arc, time::Duration};
use tokio::{runtime::Handle, time::Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const SCL: &[u8] =
    include_bytes!("../../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd");

/// Every descriptor is actual observational syntax, with complete FCDs and repeated slots.
fn captured_source() -> Result<Source, Box<dyn Error>> {
    let now = Utc::now();
    let metadata = AssetSource::Mms {
        declarations: ng_gateway_sdk::engineering::CapturedDeclarationProvenance::Unrecorded {},
        channel_id: 9,
        configuration_revision: "3".parse()?,
        capture_id: Uuid::new_v4(),
        configuration_epoch: "4".into(),
        association_epoch: "7".into(),
        started_at: now,
        completed_at: now,
    };
    let member = |item: &str, access: Value| {
        json!({
            "name":{"kind":"domain","domain":"PlantDomain","item":item}, "alternate_access":access,
        })
    };
    let record = |operation: Value, result: Value| {
        json!({ "operation":operation,
        "response":{"config_epoch":"4","session_epoch":"7","result":result} })
    };
    let records = vec![
        record(
            json!({"kind":"directory","class":"variables","domain":"PlantDomain","continue_after":null}),
            json!({"kind":"directory","names":["GGIO1$MX$Vector","GGIO1$ST$Ind"],"more_follows":false,"continue_after":null}),
        ),
        record(
            json!({"kind":"directory","class":"dataSets","domain":"PlantDomain","continue_after":null}),
            json!({"kind":"directory","names":["LLN0$Events"],"more_follows":false,"continue_after":null}),
        ),
        record(
            json!({"kind":"variableType","domain":"PlantDomain","item":"GGIO1$ST$Ind"}),
            json!({"kind":"variableType","deletable":false,"specification":{"kind":"structure","packed":false,"components":[
                {"name":"stVal","specification":{"kind":"boolean"}},
                {"name":"q","specification":{"kind":"bitString","length":-13}},
                {"name":"t","specification":{"kind":"utcTime"}}
            ]}}),
        ),
        record(
            json!({"kind":"variableType","domain":"PlantDomain","item":"GGIO1$MX$Vector"}),
            json!({"kind":"variableType","deletable":false,"specification":{"kind":"structure","packed":false,"components":[
                {"name":"mag","specification":{"kind":"array","packed":false,"elements":3,"element":{
                    "kind":"structure","packed":false,"components":[{"name":"f","specification":{
                        "kind":"floatingPoint","format_width":32,"exponent_width":8}}]}}}
            ]}}),
        ),
        record(
            json!({"kind":"dataSetMembers","domain":"PlantDomain","item":"LLN0$Events"}),
            json!({"kind":"dataSetMembers","deletable":false,"members":[
                member("GGIO1$ST$Ind$q", Value::Null),
                member("GGIO1$ST$Ind$stVal", Value::Null),
                member("GGIO1$ST$Ind$stVal", Value::Null),
                member("GGIO1$MX$Vector$mag", json!({"entries":[{"component_name":null,
                    "selection":{"kind":"index","index":1},"nested":{"entries":[{
                        "component_name":null,"selection":{"kind":"component","name":"f"},"nested":null
                    }]}}]})),
                member("GGIO1$ST$Ind", Value::Null)
            ]}),
        ),
    ];
    Ok(Source::parse_mms(
        Bytes::from(serde_json::to_vec(
            &json!({"source":metadata,"declarations":{"kind":"unrecorded"},"records":records}),
        )?),
        metadata,
        ng_proto_iec61850::scl::Limits::default(),
    )?)
}

/// Explicit selected roles and identities, with no AP/network/source fallback.
fn request(declaration: AssetDigest, observation: AssetDigest) -> SourceRequest {
    SourceRequest {
        namespaces: ng_gateway_sdk::engineering::namespaces::NamespaceBasis {
            rules: ng_gateway_sdk::engineering::namespaces::NamespaceRules::Iec71Edition2,
            presence_rules: ng_gateway_sdk::engineering::namespaces::PresenceRules::Tr9010Edition1,
            data: vec![],
            services: vec![],
        },
        declaration: AssetSelection {
            digest: declaration,
            server: 0,
        },
        observation: AssetSelection {
            digest: observation,
            server: 0,
        },
        domain: "PlantDomain".into(),
        control: "events".into(),
        access_point: "Main".into(),
        subnetwork: "Station".into(),
    }
}

/// Complete member compilation preserves duplicate slots and rejects partial/foreign projections.
#[tokio::test]
async fn goose_publication_compiler_preserves_positions_and_complete_source_evidence(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let raw = captured_source()?;
    let (raw, graph) = service
        .compile(
            &mut Job::admit(&service.jobs, None)?,
            raw,
            service.reserve_model(service.settings.max_model_bytes)?,
        )
        .await?;
    let declared =
        ng_proto_iec61850::scl::Document::parse(SCL, ng_proto_iec61850::scl::Limits::default())?
            .compile()?;
    let digest = AssetDigest::from([1; 32]);
    let observation = raw.as_ref().digest;
    drop(raw);
    // Documentary ownership is explicit input to this compiler test; native qualification stays a separate gate.
    let contract = IedContract {
        substitution: vec![],
        manufacturer: None,
        model: None,
        firmware: None,
        domains: vec!["PlantDomain".into()],
        documents: vec![],
        parts: vec![],
    };
    let declarations = DeclarationSource::Published {
        snapshot_digest: AssetDigest::from([3; 32]),
        contract: Arc::new(Compiled::new(contract, 1024, Box::new(()))),
    };
    let input = super::super::goose_mapping::SourceInput {
        observation: graph,
        declarations,
    };
    let field = |member_index, path| intent::Field { member_index, path };
    let source = intent::Source {
        id: "source-a".into(),
        selection: request(digest, observation),
        publisher: [2, 17, 34, 51, 68, 85],
        tag: Tag::Tagged {
            identifier: 0,
            priority: 4,
        },
        traffic_domain: TrafficDomain::Normal,
        tal_multiplier: 1,
        expiry_offset_ms: 0,
        max_tal_ms: 5000,
        recovery_confirmations: 2,
    };
    let point = |key: &str, member| intent::Point {
        source_index: 0,
        name: key.into(),
        key: key.into(),
        r#type: ng_gateway_domain::enums::common::DataPointType::Telemetry,
        unit: None,
        value: field(member, vec![]),
        quality: Some(field(0, vec![])),
        source_time: Some(field(4, vec![Step::Component("t".into())])),
    };
    let mut request = MappingRequest {
        devices: vec![intent::Device {
            domain: "PlantDomain".into(),
            name: "GOOSE device".into(),
        }],
        sources: vec![source],
        points: vec![point("first", 1), point("repeated", 2)],
    };
    let inputs = [input];
    let compile = |request: &MappingRequest, policy: &EngineeringSettings| {
        super::super::goose_mapping::compile(
            digest,
            request,
            &declared,
            &inputs,
            policy,
            &mut || Ok(()),
        )
    };
    let output = compile(&request, &settings)?;
    let mut missing_device = request.clone();
    missing_device.devices.clear();
    assert!(compile(&missing_device, &settings).is_err());
    let mut foreign_device = request.clone();
    foreign_device.devices[0].domain = "ForeignDomain".into();
    assert!(compile(&foreign_device, &settings).is_err());
    assert_eq!(output.points.len(), 2);
    assert_eq!(output.devices.len(), 1);
    assert_eq!(
        output.device_names,
        vec!["GOOSE device"],
        "business name is independent from the unchanged PlantDomain protocol identity"
    );
    assert_eq!(
        output.points[0].driver_config["configuration"]["value"]["memberIndex"],
        1
    );
    assert_eq!(
        output.points[1].driver_config["configuration"]["value"]["memberIndex"],
        2
    );
    assert_eq!(
        output.sources[0].dependencies,
        vec![digest, observation]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
    );
    assert_eq!(
        output.sources[0].declarations.snapshot_digest,
        AssetDigest::from([3; 32])
    );
    request.points[0].value.member_index = 4;
    request.points[0].value.path = vec![Step::Component("stVal".into())];
    assert!(compile(&request, &settings).is_ok());
    request.points[0].quality = Some(field(1, vec![]));
    assert!(compile(&request, &settings).is_err());
    request.points[0].quality = None;
    request.points[0].source_time = Some(field(3, vec![]));
    assert!(compile(&request, &settings).is_err());
    request.points[0].source_time = None;
    let tiny = EngineeringSettings {
        max_mapping_bytes: 1024,
        ..settings.clone()
    };
    assert!(matches!(
        compile(&request, &tiny),
        Err(EngineeringError::Capacity(_))
    ));
    let mut calls = 0;
    let completed = super::super::goose_mapping::compile(
        digest,
        &request,
        &declared,
        &inputs,
        &settings,
        &mut || {
            calls += 1;
            Ok(())
        },
    )?;
    drop(completed);
    let final_call = calls;
    calls = 0;
    let cancelled = super::super::goose_mapping::compile(
        digest,
        &request,
        &declared,
        &inputs,
        &settings,
        &mut || {
            calls += 1;
            if calls == final_call {
                Err(EngineeringError::Stopping)
            } else {
                Ok(())
            }
        },
    );
    assert!(matches!(cancelled, Err(EngineeringError::Stopping)));
    drop(inputs);
    drop(output);
    service.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

/// The final body clone keeps byte admission; restart must reload both digest-verified graphs.
#[tokio::test]
async fn goose_source_plan_uses_persisted_provenance_and_retains_body_admission_through_restart(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        max_jobs: 1,
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let declaration = service.import_scl(SCL.to_vec(), principal.clone()).await?;
    let source = captured_source()?;
    let mut host_job = Job::admit(&service.jobs, None)?;
    let (source, model) = service
        .compile(
            &mut host_job,
            source,
            service.reserve_model(service.settings.max_model_bytes)?,
        )
        .await?;
    drop(model);
    let observation = service
        .persist(
            &mut host_job,
            source,
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(3),
            SourceCommit {
                binding: None,
                principal: &principal,
                policy_revision: service.authorize_import(&principal).await?.policy_revision,
            },
        )
        .await?;
    drop(host_job);
    let page = service
        .plan_goose_source_fixture(request(declaration.digest, observation.digest))
        .await?;
    assert_eq!(page.page.observation.source, observation.source);
    assert_eq!(page.page.members.len(), 5);
    for member in &page.page.members {
        assert_eq!(
            member.type_relationship.status,
            ng_gateway_domain::domain::engineering::ComparisonStatus::Agreement
        );
        assert!(member.type_relationship.checked > 0);
        assert_eq!(member.type_relationship.unknown, 0);
    }
    let value = serde_json::to_value(&page.page)?;
    assert_eq!(
        value["members"][1]["variable"],
        value["members"][2]["variable"]
    );
    assert_eq!(
        value["members"][0]["valueType"]["specification"]["wireLength"],
        -13
    );
    assert_eq!(
        value["members"][3]["valueType"]["specification"]["exponentWidthBits"],
        8
    );
    assert_eq!(
        value["members"][4]["valueType"]["components"][2]["valueType"]["specification"]["name"],
        "utcTime"
    );
    assert_eq!(value["minimumTimeMs"], "4.125");
    assert_eq!(
        value["network"],
        json!({"destination":[1,12,205,1,0,1],"appId":1,"vlanId":0,"vlanPriority":4})
    );
    assert_eq!(value["capturedDeclarations"], json!({"kind":"unrecorded"}));
    assert_eq!(value["capturedDomainApplicability"], "unrecorded");
    assert_eq!(
        value["unresolvedRequirements"]
            .as_array()
            .ok_or("requirements")?
            .len(),
        6
    );
    assert_eq!(
        service.source_scratch.available_permits(),
        settings.max_source_bytes
    );
    assert!(matches!(
        service
            .plan_goose_source_fixture(request(declaration.digest, observation.digest))
            .await,
        Err(NGError::Engineering(EngineeringError::Capacity(_)))
    ));
    let output_owner = crate::request_input_fixture::output(&auth.original_runtime)?;
    let encoded = output_owner.sync_scope(|| page.encode_json(&page.page))?;
    let body = page.into_body(encoded)?;
    let retained = body.clone();
    drop(body);
    assert_eq!(
        service.source_outputs.available_permits(),
        settings.max_source_bytes - retained.len()
    );
    let another = service
        .plan_goose_source_fixture(request(declaration.digest, observation.digest))
        .await;
    assert!(matches!(
        another,
        Err(NGError::Engineering(EngineeringError::Capacity(_)))
    ));
    drop(retained);
    assert_eq!(
        service.source_outputs.available_permits(),
        PageReservation::pool_capacity(settings.max_source_bytes, settings.max_jobs)?
    );
    service.shutdown().await?;
    drop(service);
    let restored = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let reloaded = restored
        .plan_goose_source_fixture(request(declaration.digest, observation.digest))
        .await?;
    assert_eq!(serde_json::to_value(&reloaded.page)?, value);
    drop(reloaded);
    // A cached graph never substitutes for rechecking the capture's durable original.
    let path = directory
        .path()
        .join("assets")
        .join(format!("{}.source", observation.digest));
    let original = std::fs::read(&path)?;
    let mut changed = original.clone();
    *changed.first_mut().ok_or("empty captured original")? = b'[';
    std::fs::write(&path, changed)?;
    let rejected = restored
        .plan_goose_source_fixture(request(declaration.digest, observation.digest))
        .await;
    std::fs::write(&path, original)?;
    assert!(matches!(
        rejected,
        Err(NGError::Engineering(EngineeringError::Integrity(_)))
    ));
    assert_eq!(
        restored.source_scratch.available_permits(),
        restored.settings.max_source_bytes
    );
    let path = directory
        .path()
        .join("assets")
        .join(format!("{}.source", declaration.digest));
    let original = std::fs::read(&path)?;
    let mut changed = original.clone();
    *changed.first_mut().ok_or("empty declared original")? = b'[';
    std::fs::write(&path, changed)?;
    let rejected = restored
        .plan_goose_source_fixture(request(declaration.digest, observation.digest))
        .await;
    std::fs::write(&path, original)?;
    assert!(matches!(
        rejected,
        Err(NGError::Engineering(EngineeringError::Integrity(_)))
    ));
    let mut forged = declaration.clone();
    if let AssetSource::Scl { encoding, .. } = &mut forged.source {
        *encoding = XmlEncoding::Utf16Le;
    }
    assert!(matches!(
        restored
            .load_model(
                &mut Job::admit(&restored.jobs, None)?,
                &forged,
                &CancellationToken::new(),
                Instant::now() + Duration::from_secs(3)
            )
            .await,
        Err(NGError::Engineering(EngineeringError::Integrity(
            "cached source provenance differs from catalog"
        )))
    ));
    assert!(matches!(
        restored
            .load_model(
                &mut Job::admit(&restored.jobs, None)?,
                &declaration,
                &CancellationToken::new(),
                Instant::now() - Duration::from_millis(1)
            )
            .await,
        Err(NGError::Engineering(EngineeringError::Deadline))
    ));
    restored.shutdown().await?;
    auth.service.stop().await?;
    auth.db.close().await?;
    Ok(())
}

/// Historical association scope and digest must remain exact without acquiring runtime authority.
#[test]
fn captured_source_applicability_keeps_recorded_domain_conflicts_and_rejects_substituted_claims(
) -> Result<(), Box<dyn Error>> {
    let settings = EngineeringSettings::default();
    let declaration =
        ng_proto_iec61850::scl::Document::parse(SCL, ng_proto_iec61850::scl::Limits::default())?
            .compile()?;
    let declared_info = AssetInfo {
        digest: AssetDigest::from([1; 32]),
        size_bytes: SCL.len() as u64,
        source: AssetSource::Scl {
            profile: "2007B4".into(),
            encoding: XmlEncoding::Utf8,
        },
        imported_by: "user:1".into(),
        created_at: Utc::now(),
    };
    for (domain, expected) in [("PlantDomain", "declared"), ("OtherDomain", "notDeclared")] {
        let claims = CapturedDeclarations::Published {
            snapshot: Box::new(CapturedContract {
                publication: EngineeringPublicationRecord {
                    channel_id: 9,
                    desired_revision: "3".into(),
                    base_revision: Some("2".into()),
                    source_digest: declared_info.digest,
                    preview_digest: AssetDigest::from([2; 32]),
                    published_by: "user:1".into(),
                    created_at: Utc::now(),
                },
                contract: IedContract {
                    substitution: vec![],
                    manufacturer: None,
                    model: None,
                    firmware: Some("captured-v1".into()),
                    domains: vec![domain.into()],
                    documents: Vec::new(),
                    parts: Vec::new(),
                },
            }),
        };
        let base = captured_source()?;
        let mut metadata = base.metadata();
        let AssetSource::Mms { declarations, .. } = &mut metadata else {
            return Err("fixture lost MMS provenance".into());
        };
        *declarations = CapturedDeclarationProvenance::try_from(
            super::super::capture::DeclarationFacts(&claims),
        )?;
        let mut archive: Value = serde_json::from_slice(&base.original)?;
        archive["source"] = serde_json::to_value(&metadata)?;
        archive["declarations"] = serde_json::to_value(&claims)?;
        let source = Source::parse_mms(
            Bytes::from(serde_json::to_vec(&archive)?),
            metadata,
            ng_proto_iec61850::scl::Limits::default(),
        )?;
        let observation = source.compile(ng_proto_iec61850::scl::Limits::default())?;
        assert_eq!(
            super::super::observed::captured_declarations(
                &source.original,
                &source.metadata(),
                settings.max_source_bytes,
            )?,
            claims
        );
        let observed_info = AssetInfo {
            digest: source.digest,
            size_bytes: source.original.len() as u64,
            source: source.metadata(),
            imported_by: "user:1".into(),
            created_at: Utc::now(),
        };
        let input = || Input {
            captured_declarations: claims.clone(),
            namespaces: Vec::new(),
            declaration: &declaration,
            declaration_info: declared_info.clone(),
            observation: &observation,
            observation_info: observed_info.clone(),
        };
        let result = Planner::new(&settings).compile(
            input(),
            request(declared_info.digest, observed_info.digest),
            &mut || Ok(()),
        )?;
        let encoded = serde_json::to_value(result)?;
        assert_eq!(
            encoded["capturedDeclarations"],
            serde_json::to_value(&claims)?
        );
        assert_eq!(encoded["capturedDomainApplicability"], expected);
        assert_eq!(encoded["namespaces"]["runtimeQualified"], false);
        assert_eq!(
            encoded["unresolvedRequirements"]
                .as_array()
                .ok_or("requirements")?
                .len(),
            6
        );
        let mut changed = input();
        let CapturedDeclarations::Published { snapshot } = &mut changed.captured_declarations
        else {
            return Err("fixture lost claims".into());
        };
        snapshot.contract.firmware = Some("later-v2".into());
        assert!(matches!(
            Planner::new(&settings).compile(
                changed,
                request(declared_info.digest, observed_info.digest),
                &mut || Ok(())
            ),
            Err(EngineeringError::Integrity(
                "GOOSE captured declaration digest"
            ))
        ));
        assert!(matches!(
            super::super::observed::captured_declarations(&source.original, &source.metadata(), 1),
            Err(EngineeringError::Capacity(_))
        ));
    }
    Ok(())
}

/// Wrong roles/ordinals/digests, hostile counts and interruptions cannot return a partial plan.
#[test]
fn goose_preflight_fences_source_roles_selection_budgets_and_late_interruption(
) -> Result<(), Box<dyn Error>> {
    let settings = EngineeringSettings::default();
    let declaration =
        ng_proto_iec61850::scl::Document::parse(SCL, ng_proto_iec61850::scl::Limits::default())?
            .compile()?;
    let source = captured_source()?;
    let observation = source.compile(ng_proto_iec61850::scl::Limits::default())?;
    let declared_info = AssetInfo {
        digest: AssetDigest::from([1; 32]),
        size_bytes: SCL.len() as u64,
        source: AssetSource::Scl {
            profile: "2007B4".into(),
            encoding: XmlEncoding::Utf8,
        },
        imported_by: "user:1".into(),
        created_at: Utc::now(),
    };
    let observed_info = AssetInfo {
        digest: source.digest,
        size_bytes: source.original.len() as u64,
        source: source.metadata(),
        imported_by: "user:1".into(),
        created_at: Utc::now(),
    };
    let input = || Input {
        captured_declarations:
            ng_gateway_domain::domain::ied_contract::CapturedDeclarations::Unrecorded {},
        namespaces: Vec::new(),
        declaration: &declaration,
        declaration_info: declared_info.clone(),
        observation: &observation,
        observation_info: observed_info.clone(),
    };
    for kind in 0..5 {
        let mut proposed = request(declared_info.digest, observed_info.digest);
        match kind {
            0 => proposed.declaration.server = 1,
            1 => proposed.observation.server = 1,
            2 => proposed.declaration.digest = AssetDigest::from([2; 32]),
            3 => proposed.access_point = "Monitor".into(),
            _ => proposed.observation.digest = proposed.declaration.digest,
        }
        assert!(Planner::new(&settings)
            .compile(input(), proposed, &mut || Ok(()))
            .is_err());
    }
    let mut wrong_roles = input();
    wrong_roles.observation_info.source = AssetSource::Document {};
    assert!(Planner::new(&settings)
        .compile(
            wrong_roles,
            request(declared_info.digest, observed_info.digest),
            &mut || Ok(())
        )
        .is_err());
    for policy in [
        EngineeringSettings {
            validator_path: crate::engineering::tests::Validator::from_environment()?.path,
            max_source_work: 1,
            ..settings.clone()
        },
        EngineeringSettings {
            validator_path: crate::engineering::tests::Validator::from_environment()?.path,
            max_source_bytes: 4096,
            ..settings.clone()
        },
    ] {
        assert!(matches!(
            Planner::new(&policy).compile(
                input(),
                request(declared_info.digest, observed_info.digest),
                &mut || Ok(())
            ),
            Err(EngineeringError::Capacity(_))
        ));
    }
    let mut calls = 0usize;
    let _ = Planner::new(&settings).compile(
        input(),
        request(declared_info.digest, observed_info.digest),
        &mut || {
            calls += 1;
            Ok(())
        },
    )?;
    let mut interrupted_calls = 0usize;
    assert!(matches!(
        Planner::new(&settings).compile(
            input(),
            request(declared_info.digest, observed_info.digest),
            &mut || {
                interrupted_calls += 1;
                if interrupted_calls == calls {
                    Err(ProtocolError::DeadlineExceeded)
                } else {
                    Ok(())
                }
            }
        ),
        Err(EngineeringError::Deadline)
    ));
    Ok(())
}

#[tokio::test]
async fn native_goose_catalog_uses_host_compiled_graphs_and_rejects_source_role_substitution(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let declaration = service.import_scl(SCL.to_vec(), principal.clone()).await?;
    let source = captured_source()?;
    let mut host_job = Job::admit(&service.jobs, None)?;
    let (source, model) = service
        .compile(
            &mut host_job,
            source,
            service.reserve_model(service.settings.max_model_bytes)?,
        )
        .await?;
    drop(model);
    let observation = service
        .persist(
            &mut host_job,
            source,
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(3),
            SourceCommit {
                binding: None,
                principal: &principal,
                policy_revision: service.authorize_import(&principal).await?.policy_revision,
            },
        )
        .await?;
    drop(host_job);
    let reference = ng_driver_iec61850::goose::catalog::Reference {
        declaration: ng_driver_iec61850::goose::catalog::AssetSelection {
            digest: declaration.digest,
            server: 0,
        },
        observation: ng_driver_iec61850::goose::catalog::AssetSelection {
            digest: observation.digest,
            server: 0,
        },
        domain: "PlantDomain".into(),
        control: "events".into(),
        access_point: "Main".into(),
        subnetwork: "Station".into(),
    };
    let bounds = ng_driver_iec61850::goose::catalog::Bounds {
        max_original_bytes: settings.max_input_bytes,
        max_graph_bytes: settings.max_model_bytes,
        max_type_bytes: settings.max_source_bytes,
        max_catalog_bytes: settings.max_source_bytes,
        max_work: settings.max_source_work,
        max_depth: 64,
    };
    let output = ng_driver_iec61850::goose::catalog::Catalog::compile(
        reference.clone(),
        service.as_ref(),
        bounds,
        std::time::Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await?;
    let catalog = output
        .value::<ng_driver_iec61850::goose::catalog::Catalog>()
        .ok_or("native source catalog type mismatch")?;
    let view = catalog.view()?;
    assert!(matches!(
        view.declarations,
        ng_gateway_sdk::engineering::DeclarationSource::Unrecorded
    ));
    assert_eq!(view.network.destination, Some([1, 12, 205, 1, 0, 1]));
    assert_eq!(view.network.app_id, Some(1));
    assert_eq!(view.network.vlan_id, Some(0));
    assert_eq!(view.network.vlan_priority, Some(4));
    let wire = ng_driver_iec61850::goose::catalog::Wire::compile(
        Arc::clone(&output),
        ng_driver_iec61850::goose::catalog::WireSelection {
            publisher: [2, 17, 34, 51, 68, 85],
            vlan: ng_proto_iec61850::goose::wire::Vlan::Tagged {
                identifier: 0,
                priority: 4,
                drop_eligible: false,
            },
            reserved_one: 0,
            reserved_two: 0,
            pdu_flag: false,
        },
    )?;
    assert_eq!(
        wire.view().control_block_reference,
        "PlantDomain/LLN0$GO$events"
    );
    assert_eq!(wire.view().data_set_reference, "PlantDomain/LLN0$Events");
    assert_eq!(wire.view().header.app_id, 1);
    let receiver = crate::southward::ingress::tests::goose::compiled_wire_into_real_receiver(wire)?;
    assert!(ng_driver_iec61850::goose::catalog::Wire::compile(
        Arc::clone(&output),
        ng_driver_iec61850::goose::catalog::WireSelection {
            publisher: [2, 17, 34, 51, 68, 85],
            vlan: ng_proto_iec61850::goose::wire::Vlan::Tagged {
                identifier: 0,
                priority: 5,
                drop_eligible: false
            },
            reserved_one: 0,
            reserved_two: 0,
            pdu_flag: false
        }
    )
    .is_err());
    assert_eq!(view.types.len(), 5);
    assert_eq!(view.members.len(), 5);
    assert_eq!(view.members[1].variable, view.members[2].variable);
    assert!(view
        .relationships
        .iter()
        .all(|relationship| relationship.status
            == ng_proto_iec61850::engineering::comparison::Status::Agreement));
    assert_eq!(view.reference.observation.digest, observation.digest);
    assert_eq!(view.control.conf_rev, Some(7));
    for limited in [
        ng_driver_iec61850::goose::catalog::Bounds {
            max_catalog_bytes: 1,
            ..bounds
        },
        ng_driver_iec61850::goose::catalog::Bounds {
            max_type_bytes: 1,
            ..bounds
        },
        ng_driver_iec61850::goose::catalog::Bounds {
            max_work: 1,
            ..bounds
        },
    ] {
        assert!(matches!(
            ng_driver_iec61850::goose::catalog::Catalog::compile(
                reference.clone(),
                service.as_ref(),
                limited,
                std::time::Instant::now() + Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await,
            Err(ng_gateway_sdk::error::DriverError::ResourceExhausted { .. })
        ));
    }
    let unavailable = Arc::clone(&service.models)
        .try_acquire_many_owned(u32::try_from(service.models.available_permits())?)?;
    assert!(matches!(
        ng_driver_iec61850::goose::catalog::Catalog::compile(
            reference.clone(),
            service.as_ref(),
            bounds,
            std::time::Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await,
        Err(ng_gateway_sdk::error::DriverError::ResourceExhausted { .. })
    ));
    drop(unavailable);
    let document = service
        .import_document(b"opaque supporting material".to_vec(), principal)
        .await?;
    let mut forged = reference;
    forged.observation.digest = document.digest;
    assert!(ng_driver_iec61850::goose::catalog::Catalog::compile(
        forged,
        service.as_ref(),
        bounds,
        std::time::Instant::now() + Duration::from_secs(5),
        CancellationToken::new()
    )
    .await
    .is_err());
    service.shutdown().await?;
    let retained = service.models.available_permits();
    assert!(retained < settings.model_pool_bytes);
    drop(output);
    assert!(service.models.available_permits() < settings.model_pool_bytes);
    drop(receiver);
    assert_eq!(
        service.models.available_permits(),
        settings.model_pool_bytes
    );
    auth.service.stop().await?;
    Ok(())
}

/// Service/applicability owners may be shared only within one committed semantic role.
#[test]
fn namespace_selection_rejects_cross_role_original_aliases_before_loading(
) -> Result<(), Box<dyn Error>> {
    let digest = |value| AssetDigest::from([value; 32]);
    let valid = || {
        let mut value = request(digest(1), digest(2));
        value.namespaces = NamespaceBasis {
            rules: ng_gateway_sdk::engineering::namespaces::NamespaceRules::Iec71Edition2,
            presence_rules: ng_gateway_sdk::engineering::namespaces::PresenceRules::Tr9010Edition1,
            data: vec![digest(3), digest(4)],
            services: vec![NamespaceService {
                service: digest(5),
                applicability: digest(6),
                data: digest(3),
                primitives: vec![MappingPrimitive::Octet6],
            }],
        };
        value
    };
    Planner::validate(&valid())?;
    let mut shared = valid();
    shared.namespaces.services.push(NamespaceService {
        service: digest(7),
        applicability: digest(6),
        data: digest(4),
        primitives: Vec::new(),
    });
    Planner::validate(&shared)?;
    for kind in 0..8 {
        let mut value = valid();
        match kind {
            0 => value.namespaces.data.push(digest(3)),
            1 => value.namespaces.services[0].service = digest(1),
            2 => value.namespaces.services[0].applicability = digest(2),
            3 => value.namespaces.services[0].data = digest(7),
            4 => value.namespaces.services[0].service = digest(3),
            5 => value.namespaces.services[0]
                .primitives
                .push(MappingPrimitive::Octet6),
            6 => value.namespaces.services.push(NamespaceService {
                service: digest(6),
                applicability: digest(7),
                data: digest(4),
                primitives: Vec::new(),
            }),
            _ => value.namespaces.services.push(NamespaceService {
                service: digest(7),
                applicability: digest(5),
                data: digest(4),
                primitives: Vec::new(),
            }),
        }
        assert!(matches!(
            Planner::validate(&value),
            Err(EngineeringError::InvalidInput(_))
        ));
    }
    Ok(())
}

/// Actual NSD admission and cache replay retain unknown namespaces instead of granting runtime authority.
#[tokio::test]
async fn pinned_namespace_originals_join_source_preflight_and_replay_without_inferred_defaults(
) -> Result<(), Box<dyn Error>> {
    const DATA: &[u8] = br#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="Core" version="2007" revision="B" release="6" namespaceType="private"><Copyright><Notice>Synthetic preflight role integration</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright><BasicTypes><BasicType name="AbstractAddress"/></BasicTypes><PresenceConditions><PresenceCondition name="M"/></PresenceConditions></NS>"#;
    const SERVICE: &[u8] = br#"<ServiceNS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="Mapping" version="2003" revision="A" release="4"><ServiceTypeRealizations><ServiceTypeRealization titleID="AddressTitle" name="Address" realize="AbstractAddress"><SubDataAttribute name="Addr" type="Octet6"/></ServiceTypeRealization></ServiceTypeRealizations></ServiceNS>"#;
    const APPLICATION: &[u8] = br#"<ApplicableServiceNS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" version="2" date="2025-04-28T12:00:00Z"><ServiceNsUsage id="Mapping" version="2003"><AppliesTo id="Core" version="2007" revision="B" release="6"/></ServiceNsUsage></ApplicableServiceNS>"#;
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let declaration = service.import_scl(SCL.to_vec(), principal.clone()).await?;
    let source = captured_source()?;
    let mut host_job = Job::admit(&service.jobs, None)?;
    let (source, owner) = service
        .compile(
            &mut host_job,
            source,
            service.reserve_model(service.settings.max_model_bytes)?,
        )
        .await?;
    drop(owner);
    let observation = service
        .persist(
            &mut host_job,
            source,
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(30),
            SourceCommit {
                binding: None,
                principal: &principal,
                policy_revision: service.authorize_import(&principal).await?.policy_revision,
            },
        )
        .await?;
    drop(host_job);
    let data = service
        .import_nsd(NsdRole::Data, DATA.to_vec(), principal.clone())
        .await?;
    let mapping = service
        .import_nsd(NsdRole::Service, SERVICE.to_vec(), principal.clone())
        .await?;
    let applicability = service
        .import_nsd(NsdRole::Applicability, APPLICATION.to_vec(), principal)
        .await?;
    let selected = || {
        let mut selected = request(declaration.digest, observation.digest);
        selected.namespaces.data.push(data.digest);
        selected.namespaces.services.push(NamespaceService {
            service: mapping.digest,
            applicability: applicability.digest,
            data: data.digest,
            primitives: vec![MappingPrimitive::Octet6],
        });
        selected
    };
    let first = service.plan_goose_source_fixture(selected()).await?;
    let value = serde_json::to_value(&first.page)?;
    assert_eq!(
        value["namespaces"]["originals"]
            .as_array()
            .ok_or("namespace originals")?
            .len(),
        3
    );
    assert_eq!(value["namespaces"]["runtimeQualified"], false);
    let nodes = value["namespaces"]["logicalNodes"]
        .as_array()
        .ok_or("namespace LNs")?;
    assert_eq!(nodes.len(), 2);
    assert!(nodes
        .iter()
        .all(|node| node["unresolved"] == true && node["conflict"] == false));
    for node in nodes {
        let objects = node["objects"]
            .as_array()
            .ok_or("namespace object diagnostics")?;
        assert_eq!(node["objectCount"], objects.len());
        for object in objects {
            assert_eq!(
                object["logicalDevice"],
                json!({"status":"unknown","reason":"missingBase","value":null})
            );
            assert_eq!(object["unresolved"], true);
            assert_eq!(object["conflict"], false);
        }
    }
    drop(first);
    let mut wrong = selected();
    wrong.namespaces.services[0].service = applicability.digest;
    wrong.namespaces.services[0].applicability = mapping.digest;
    assert!(matches!(
        service.plan_goose_source_fixture(wrong).await,
        Err(NGError::Engineering(EngineeringError::Integrity(_)))
    ));
    service.shutdown().await?;
    drop(service);
    let restored = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let replay = restored.plan_goose_source_fixture(selected()).await?;
    assert_eq!(serde_json::to_value(&replay.page)?, value);
    drop(replay);
    restored.shutdown().await?;
    auth.service.stop().await?;
    auth.db.close().await?;
    Ok(())
}

/// Exact original owners and inherited declaration values survive the host diagnostic boundary.
#[test]
fn namespace_object_diagnostics_keep_inherited_values_unknowns_and_original_offsets(
) -> Result<(), Box<dyn Error>> {
    let original = br#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="Core" version="2007" revision="B" namespaceType="private"><BasicTypes><BasicType name="BOOLEAN"/><BasicType name="VisString255"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="ST"/><FunctionalConstraint abbreviation="EX"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/></PresenceConditions><CDCs><CDC name="SPS"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/></CDC><CDC name="LPL"><DataAttribute name="ldNs" type="VisString255" fc="EX"/></CDC></CDCs><LNClasses><LNClass name="LLN0"><DataObject name="NamPlt" type="LPL"/></LNClass><LNClass name="GGIO"><DataObject name="NamPlt" type="LPL"/><DataObject name="Ind" type="SPS"/></LNClass></LNClasses></NS>"#;
    let (source, original) = Source::parse_nsd(
        Bytes::copy_from_slice(original),
        NsdRole::Data,
        ng_proto_iec61850::nsd::Limits::default(),
        &mut || Ok(()),
    )?;
    let info = AssetInfo {
        digest: source.digest,
        size_bytes: source.original.len() as u64,
        source: source.metadata(),
        imported_by: "user:1".into(),
        created_at: Utc::now(),
    };
    let owners = [NamespaceOriginal {
        model: &original,
        info: &info,
    }];
    let basis = NamespaceBasis {
        data: vec![info.digest],
        rules: ng_gateway_sdk::engineering::namespaces::NamespaceRules::Iec71Edition2,
        presence_rules: ng_gateway_sdk::engineering::namespaces::PresenceRules::Tr9010Edition1,
        services: vec![],
    };
    let observation = ng_proto_iec61850::engineering::Model::from_observations(
        ng_proto_iec61850::engineering::observation::Input {
            variable_directories: &[],
            domains: &[],
            named_types: &[],
            fcds: &[],
            data_sets: &[],
            reports: &[],
        },
        ng_proto_iec61850::engineering::observation::Limits::default(),
    )?;
    for (base, status, reason) in [
        ("Core:2007B", "matched", None),
        ("Missing:2007B", "unknown", Some("missingOriginal")),
        ("Core:2007", "unknown", Some("unspecifiedRevision")),
    ] {
        let xml = format!(
            r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="diagnostic-owners"/><IED name="IED"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/><DO name="Ind" type="Sps"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>{base}</Val></DA></DOType><DOType id="Sps" cdc="SPS"><DA name="stVal" fc="ST" bType="BOOLEAN"/></DOType></DataTypeTemplates></SCL>"#
        );
        let model = ng_proto_iec61850::scl::Document::parse(
            xml.as_bytes(),
            ng_proto_iec61850::scl::Limits::default(),
        )?
        .compile()?;
        let settings = EngineeringSettings::default();
        let result = namespace::Planner::new(&settings).compile(
            namespace::Input {
                captured_declarations:
                    &ng_gateway_domain::domain::ied_contract::CapturedDeclarations::Unrecorded {},
                observation: &observation.servers()[0],
                declaration: &model.servers()[0],
                domain: "IEDLD",
                basis: &basis,
                originals: &owners,
                prior_work: 0,
                prior_type_bytes: 0,
            },
            &mut PageBudget::new(settings.max_source_bytes),
            &mut || Ok(()),
        )?;
        let result = serde_json::to_value(result)?;
        let object = &result["logicalNodes"][1]["objects"][1];
        assert_eq!(object["name"], "Ind");
        for level in ["logicalDevice", "logicalNode", "data"] {
            assert_eq!(object[level]["status"], status);
            assert_eq!(
                object[level]["value"],
                json!({"lexical":base,"origin":"template","level":"logicalDevice"})
            );
            if let Some(reason) = reason {
                assert_eq!(object[level]["reason"], reason);
            } else {
                assert_eq!(object[level]["digest"], info.digest.to_string());
            }
        }
        if reason.is_none() {
            assert_eq!(object["cdc"]["status"], "definition");
            assert_eq!(object["cdc"]["digest"], info.digest.to_string());
            assert_eq!(object["cdc"]["name"], "SPS");
            assert!(object["cdc"]["sourceOffset"]
                .as_u64()
                .is_some_and(|offset| offset > 0));
            // Exact namespace pins do not turn this private namespace's M into IEC presence authority.
            assert_eq!(object["unresolved"], true);
        } else {
            assert_eq!(object["unresolved"], true);
        }
        assert_eq!(result["runtimeQualified"], false);
        if reason.is_none() {
            for attribute in ["ldNs", "lnNs", "dataNs", "cdcNs"] {
                let wrong = if attribute == "ldNs" {
                    xml.replace(r#"name="ldNs" fc="EX""#, r#"name="ldNs" fc="DC""#)
                } else {
                    let owner = if attribute == "lnNs" { "LPL" } else { "SPS" };
                    xml.replace(
                        &format!(r#"cdc="{owner}">"#),
                        &format!(
                            r#"cdc="{owner}"><DA name="{attribute}" fc="DC" bType="VisString255"><Val>Core:2007B</Val></DA>"#
                        ),
                    )
                };
                let wrong = ng_proto_iec61850::scl::Document::parse(
                    wrong.as_bytes(),
                    ng_proto_iec61850::scl::Limits::default(),
                )?
                .compile()?;
                assert!(
                    matches!(
                                namespace::Planner::new(&settings).compile(
                                    namespace::Input {
                    captured_declarations: &ng_gateway_domain::domain::ied_contract::CapturedDeclarations::Unrecorded {},
                        observation: &observation.servers()[0],
                                        declaration: &wrong.servers()[0],
                                        domain: "IEDLD",
                                        basis: &basis,
                                        originals: &owners,
                                        prior_work: 0,
                                        prior_type_bytes: 0,
                                    },
                                    &mut PageBudget::new(settings.max_source_bytes),
                                    &mut || Ok(()),
                                ),
                                Err(EngineeringError::InvalidInput(message))
                                    if message.contains("namespace attribute requires Functional Constraint EX")
                            ),
                    "{attribute}/DC must fail before any successful host result"
                );
            }
        }
    }
    Ok(())
}

/// The host wire contract preserves compact scopes, exact indices and unused template evidence.
#[test]
fn namespace_scope_diagnostics_keep_array_axes_override_identity_and_shadowed_defaults(
) -> Result<(), Box<dyn Error>> {
    let bytes = br#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="Core" version="2007" revision="B" namespaceType="private"><BasicTypes><BasicType name="BOOLEAN"/><BasicType name="INT32"/><BasicType name="VisString255"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="ST"/><FunctionalConstraint abbreviation="CF"/><FunctionalConstraint abbreviation="EX"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/><PresenceCondition name="O"/></PresenceConditions><CDCs><CDC name="SPS"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/><DataAttribute name="width" type="INT32" fc="CF"/><SubDataObject name="sub" type="DPS" isArray="true" sizeAttribute="width"/></CDC><CDC name="DPS"><DataAttribute name="dataNs" type="VisString255" fc="EX" presCond="O"/><DataAttribute name="cdcNs" type="VisString255" fc="EX" presCond="O"/></CDC><CDC name="LPL"><DataAttribute name="ldNs" type="VisString255" fc="EX"/></CDC></CDCs><LNClasses><LNClass name="LLN0"><DataObject name="NamPlt" type="LPL"/></LNClass><LNClass name="GGIO"><DataObject name="Ind" type="SPS"/></LNClass></LNClasses></NS>"#;
    let (source, original) = Source::parse_nsd(
        Bytes::copy_from_slice(bytes),
        NsdRole::Data,
        ng_proto_iec61850::nsd::Limits::default(),
        &mut || Ok(()),
    )?;
    let info = AssetInfo {
        digest: source.digest,
        size_bytes: source.original.len() as u64,
        source: source.metadata(),
        imported_by: "user:1".into(),
        created_at: Utc::now(),
    };
    let owners = [NamespaceOriginal {
        model: &original,
        info: &info,
    }];
    let basis = NamespaceBasis {
        data: vec![info.digest],
        rules: ng_gateway_sdk::engineering::namespaces::NamespaceRules::Iec71Edition2,
        presence_rules: ng_gateway_sdk::engineering::namespaces::PresenceRules::Tr9010Edition1,
        services: vec![],
    };
    let xml = r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="scope-wire"/><IED name="IED"><AccessPoint name="AP"><Server><Authentication/><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"><DOI name="Ind"><SDI name="sub" ix="0"><DAI name="dataNs"><Val>Core:2007B</Val></DAI><DAI name="cdcNs"/></SDI><SDI name="sub" ix="1"><DAI name="dataNs"><Val>Core:2007B</Val></DAI></SDI><SDI name="sub" ix="2"><DAI name="dataNs" valKind="Conf"><Val sGroup="1">One:2020A</Val><Val sGroup="2">Two:2020A</Val></DAI></SDI></DOI></LN></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="Ind" type="Sps"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>Core:2007B</Val></DA></DOType><DOType id="Sps" cdc="SPS"><SDO name="sub" type="Child" count="width"/><DA name="width" fc="CF" bType="INT32"><Val>3</Val></DA><DA name="stVal" fc="ST" bType="BOOLEAN"/></DOType><DOType id="Child" cdc="DPS"><DA name="dataNs" fc="EX" bType="VisString255"><Val>Missing:2007B</Val></DA><DA name="cdcNs" fc="EX" bType="VisString255"><Val>Core:2007B</Val></DA></DOType></DataTypeTemplates></SCL>"#;
    let model = ng_proto_iec61850::scl::Document::parse(
        xml.as_bytes(),
        ng_proto_iec61850::scl::Limits::default(),
    )?
    .compile()?;
    let settings = EngineeringSettings::default();
    let observation = ng_proto_iec61850::engineering::Model::from_observations(
        ng_proto_iec61850::engineering::observation::Input {
            variable_directories: &[],
            domains: &[],
            named_types: &[],
            fcds: &[],
            data_sets: &[],
            reports: &[],
        },
        ng_proto_iec61850::engineering::observation::Limits::default(),
    )?;
    let result = namespace::Planner::new(&settings).compile(
        namespace::Input {
            captured_declarations:
                &ng_gateway_domain::domain::ied_contract::CapturedDeclarations::Unrecorded {},
            observation: &observation.servers()[0],
            declaration: &model.servers()[0],
            domain: "IEDLD",
            basis: &basis,
            originals: &owners,
            prior_work: 0,
            prior_type_bytes: 0,
        },
        &mut PageBudget::new(settings.max_source_bytes),
        &mut || Ok(()),
    )?;
    let result = serde_json::to_value(result)?;
    assert_eq!(result["runtimeQualified"], false);
    let scopes = result["logicalNodes"][1]["objects"][0]["scopes"]
        .as_array()
        .ok_or("host namespace scopes")?;
    assert_eq!(scopes.len(), 5);
    assert_eq!(scopes[1]["path"][1]["name"], "sub");
    assert_eq!(scopes[1]["path"][1]["dimensions"][0]["count"], 3);
    assert_eq!(
        scopes[1]["path"][1]["dimensions"][0]["countReference"]["name"],
        "width"
    );
    assert_eq!(
        scopes[1]["position"],
        json!({"kind":"template","remainingInstances":"0"})
    );
    assert_eq!(scopes[1]["data"]["reason"], "missingOriginal");
    for (index, scope) in scopes[2..4].iter().enumerate() {
        assert_eq!(
            scope["position"],
            json!({"kind":"instance","indices":[[],[index]],"boundsKnown":true})
        );
        assert_eq!(scope["data"]["value"]["origin"], "instance");
        assert_eq!(scope["data"]["digest"], info.digest.to_string());
        assert_eq!(scope["cdc"]["value"]["origin"], "template");
        assert_eq!(scope["cdc"]["digest"], info.digest.to_string());
    }
    assert_eq!(
        scopes[4]["data"],
        json!({"status":"unknown","reason":"settingGroup","value":null})
    );
    assert_eq!(
        scopes[4]["declarations"]["data"],
        json!({
            "resolution":"settingGroupRequired","origin":"instance","valueKind":"Conf",
            "values":[{"lexical":"One:2020A","settingGroup":1},{"lexical":"Two:2020A","settingGroup":2}]
        })
    );
    Ok(())
}

/// Native consumers receive the complete historical contract, independent of compact metadata/cache state.
#[tokio::test]
async fn native_source_retains_complete_captured_declarations_and_reverifies_originals(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let declaration = service.import_scl(SCL.to_vec(), principal.clone()).await?;
    let mut documents = Vec::new();
    for index in 0..20 {
        let doc = service
            .import_document(
                format!("Exact captured supporting original {index}").into_bytes(),
                principal.clone(),
            )
            .await?;
        documents.push(DocumentReference {
            digest: doc.digest,
            roles: vec![DocumentRole::VendorDocumentation],
            label: format!("{index}:{}", "L".repeat(240)),
            locator: Some("P".repeat(240)),
        });
    }
    let supporting = documents[0].digest;
    let contract = IedContract {
        substitution: vec![],
        manufacturer: Some("Historical native evidence".into()),
        model: None,
        firmware: Some("captured-v1".into()),
        domains: vec!["PlantDomain".into()],
        documents,
        parts: [
            StandardPart::Scl6,
            StandardPart::Semantics71,
            StandardPart::Acsi72,
            StandardPart::DataClasses73,
            StandardPart::LogicalNodes74,
            StandardPart::Mapping81,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, part)| PartDeclaration {
            part,
            edition: Edition {
                major: 2,
                amendment: (index % 2) as u16,
            },
            publication: format!("Independent part {index}"),
            sources: vec![supporting],
        })
        .collect(),
    };
    contract.validate()?;
    assert!(serde_json::to_vec(&contract)?.len() > 4096);
    let claims = CapturedDeclarations::Published {
        snapshot: Box::new(CapturedContract {
            publication: EngineeringPublicationRecord {
                channel_id: 9,
                desired_revision: "3".into(),
                base_revision: Some("2".into()),
                source_digest: declaration.digest,
                preview_digest: AssetDigest::from([7; 32]),
                published_by: "user:1".into(),
                created_at: Utc::now(),
            },
            contract: contract.clone(),
        }),
    };
    let base = captured_source()?;
    let mut metadata = base.metadata();
    let AssetSource::Mms { declarations, .. } = &mut metadata else {
        return Err("fixture lost MMS".into());
    };
    *declarations =
        CapturedDeclarationProvenance::try_from(super::super::capture::DeclarationFacts(&claims))?;
    let snapshot_digest = match declarations {
        CapturedDeclarationProvenance::Published { snapshot_digest } => *snapshot_digest,
        _ => return Err("fixture lost published digest".into()),
    };
    let mut archive: Value = serde_json::from_slice(&base.original)?;
    archive["source"] = serde_json::to_value(&metadata)?;
    archive["declarations"] = serde_json::to_value(&claims)?;
    let source = Source::parse_mms(
        Bytes::from(serde_json::to_vec(&archive)?),
        metadata,
        ng_proto_iec61850::scl::Limits::default(),
    )?;
    let mut host_job = Job::admit(&service.jobs, None)?;
    let (source, model) = service
        .compile(
            &mut host_job,
            source,
            service.reserve_model(service.settings.max_model_bytes)?,
        )
        .await?;
    drop(model);
    let observation = service
        .persist(
            &mut host_job,
            source,
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(5),
            SourceCommit {
                binding: None,
                principal: &principal,
                policy_revision: service.authorize_import(&principal).await?.policy_revision,
            },
        )
        .await?;
    let parsing_limits = ng_proto_iec61850::scl::Limits::default();
    let unrecorded = Source::parse_mms(base.original.clone(), base.metadata(), parsing_limits)?;
    let (unrecorded, graph) = service
        .compile(
            &mut host_job,
            unrecorded,
            service.reserve_model(settings.max_model_bytes)?,
        )
        .await?;
    drop(graph);
    let unrecorded = service
        .persist(
            &mut host_job,
            unrecorded,
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(5),
            SourceCommit {
                binding: None,
                principal: &principal,
                policy_revision: service.authorize_import(&principal).await?.policy_revision,
            },
        )
        .await?;
    drop(host_job);
    let context = || ReadContext {
        deadline: std::time::Instant::now() + Duration::from_secs(5),
        cancel: CancellationToken::new(),
        max_bytes: settings.max_input_bytes,
        max_model_bytes: settings.max_model_bytes,
    };
    let before = service.source_outputs.available_permits();
    let original_before = service.outputs.available_permits();
    let provider = EngineeringModelInputProvider::new(
        &auth.original_runtime,
        Handle::current(),
        NonZeroU64::MIN,
        Arc::clone(&service) as Arc<dyn Originals>,
    )?;
    let budget = HostBudgetProvider::new(&auth.original_runtime)?;
    // SAFETY: The installed budget owner remains published throughout the native retain.
    let receiving = ng_gateway_sdk::admission::ByteBudget::from_host(unsafe {
        HostBudget::from_abi(budget.callbacks())
    }?)?;
    // SAFETY: The real engineering host retains these callbacks until the test releases them.
    let native_inputs =
        unsafe { NativeEngineeringModelInputs::from_abi(provider.callbacks(), &receiving) }
            .map_err(|code| format!("native MMS verifier refused status {code}"))?;
    let published = native_inputs.read(observation.digest, context()).await?;
    assert_eq!(published.source.digest, observation.digest);
    assert_eq!(
        published.source.bytes.as_ref(),
        serde_json::to_vec(&archive)?
    );
    assert!(matches!(
        published.source.provenance(),
        Provenance::Mms {
            channel_id: 9,
            configuration_revision: 3,
            configuration_epoch: 4,
            association_epoch: 7,
            ..
        }
    ));
    assert!(
        matches!(published.bounds, ModelBounds::Mms { max_bytes } if max_bytes == settings.max_model_bytes)
    );
    let cpu = CompileContext::new(
        context().deadline,
        settings.max_model_bytes,
        settings.max_source_work,
        &|| false,
    );
    let replay = ng_engineering_iec61850::mms_input::compile(&published, &cpu)?;
    let server = replay.servers().first().ok_or("no observed server")?;
    assert!(server.ied_name.is_none() && server.access_points.is_empty());
    let observed = server
        .device("PlantDomain")
        .and_then(|device| device.node("GGIO1"))
        .and_then(|node| node.object("Ind"))
        .ok_or("replay lost MMS observed identity")?;
    assert_eq!(observed.children.len(), 3);
    let calls = Cell::new(0);
    let interrupt = || {
        calls.set(calls.get() + 1);
        calls.get() >= 3
    };
    let interrupted = CompileContext::new(cpu.deadline, cpu.max_bytes, cpu.max_work, &interrupt);
    assert!(matches!(
        ng_engineering_iec61850::mms_input::compile(&published, &interrupted),
        Err(DriverError::ServiceUnavailable)
    ));
    let mut foreign_archive = archive.clone();
    foreign_archive["records"][1]["response"]["session_epoch"] = json!("8");
    let foreign = ModelInput {
        source: Original::new(
            observation.digest,
            published.source.provenance().clone(),
            Bytes::from(serde_json::to_vec(&foreign_archive)?),
        ),
        bounds: published.bounds,
        declarations: DeclarationSource::Unrecorded,
    };
    assert!(matches!(
        ng_engineering_iec61850::mms_input::compile(&foreign, &cpu),
        Err(DriverError::ValidationError(reason)) if reason == "observed source mixes associations"
    ));
    let mut smaller = context();
    smaller.max_model_bytes -= 1;
    assert!(matches!(
        native_inputs.read(observation.digest, smaller).await,
        Err(DriverError::ResourceExhausted { .. })
    ));
    let DeclarationSource::Published {
        snapshot_digest: observed_digest,
        contract: observed_contract,
    } = &published.declarations
    else {
        return Err("native model input lost the captured contract".into());
    };
    assert_eq!(*observed_digest, snapshot_digest);
    assert_eq!(observed_contract.model(), &contract);
    let held_original = published.source.bytes.clone();
    let held_contract = Arc::clone(observed_contract);
    drop(published);
    drop(held_original);
    assert_eq!(
        service.outputs.available_permits(),
        original_before - observation.size_bytes as usize,
    );
    assert!(service.source_outputs.available_permits() < before);
    drop(held_contract);
    assert_eq!(service.outputs.available_permits(), original_before);
    assert_eq!(service.source_outputs.available_permits(), before);
    let without_claims = native_inputs.read(unrecorded.digest, context()).await?;
    assert_eq!(without_claims.source.bytes, base.original);
    assert!(matches!(
        without_claims.declarations,
        DeclarationSource::Unrecorded
    ));
    without_claims
        .declarations
        .validate(without_claims.source.provenance())?;
    ng_engineering_iec61850::mms_input::compile(&without_claims, &cpu)?;
    drop(without_claims);
    assert_eq!(service.outputs.available_permits(), original_before);
    assert_eq!(service.source_outputs.available_permits(), before);

    let native = service.inspect_model(observation.digest, context()).await?;
    native.declarations.validate(&native.provenance)?;
    let DeclarationSource::Published {
        snapshot_digest: actual,
        contract: retained,
    } = &native.declarations
    else {
        return Err("complete native declaration missing".into());
    };
    assert_eq!(*actual, snapshot_digest);
    assert_eq!(retained.model(), &contract);
    assert!(retained.reserved_bytes >= retained.model().retained_bytes()?);
    let held = Arc::clone(retained);
    drop(native);
    assert!(service.source_outputs.available_permits() < before);
    // Cached models still reverify exact capture and every supporting document original.
    let again = service.inspect_model(observation.digest, context()).await?;
    drop(again);
    let compiled = ng_driver_iec61850::goose::catalog::Catalog::compile(
        ng_driver_iec61850::goose::catalog::Reference {
            declaration: ng_driver_iec61850::goose::catalog::AssetSelection {
                digest: declaration.digest,
                server: 0,
            },
            observation: ng_driver_iec61850::goose::catalog::AssetSelection {
                digest: observation.digest,
                server: 0,
            },
            domain: "PlantDomain".into(),
            control: "events".into(),
            access_point: "Main".into(),
            subnetwork: "Station".into(),
        },
        service.as_ref(),
        ng_driver_iec61850::goose::catalog::Bounds {
            max_original_bytes: settings.max_input_bytes,
            max_graph_bytes: settings.max_model_bytes,
            max_type_bytes: settings.max_source_bytes,
            max_catalog_bytes: settings.max_source_bytes,
            max_work: settings.max_source_work,
            max_depth: 64,
        },
        std::time::Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await?;
    let view = compiled
        .value::<ng_driver_iec61850::goose::catalog::Catalog>()
        .ok_or("native published catalogue missing")?
        .view()?;
    let DeclarationSource::Published {
        contract: compiled_claims,
        snapshot_digest: compiled_digest,
    } = view.declarations
    else {
        return Err("native catalogue lost complete declarations".into());
    };
    assert_eq!(compiled_claims.model(), &contract);
    assert_eq!(*compiled_digest, snapshot_digest);
    let mut foreign_claims = claims.clone();
    let CapturedDeclarations::Published { snapshot } = &mut foreign_claims else {
        return Err("fixture published scope".into());
    };
    snapshot.contract.domains = vec!["OtherDomain".into()];
    let mut foreign_metadata = base.metadata();
    let AssetSource::Mms { declarations, .. } = &mut foreign_metadata else {
        return Err("fixture scope provenance".into());
    };
    *declarations = CapturedDeclarationProvenance::try_from(
        super::super::capture::DeclarationFacts(&foreign_claims),
    )?;
    let mut foreign_archive: Value = serde_json::from_slice(&base.original)?;
    foreign_archive["source"] = serde_json::to_value(&foreign_metadata)?;
    foreign_archive["declarations"] = serde_json::to_value(&foreign_claims)?;
    let foreign = Source::parse_mms(
        Bytes::from(serde_json::to_vec(&foreign_archive)?),
        foreign_metadata,
        ng_proto_iec61850::scl::Limits::default(),
    )?;
    let mut host_job = Job::admit(&service.jobs, None)?;
    let (foreign, graph) = service
        .compile(
            &mut host_job,
            foreign,
            service.reserve_model(service.settings.max_model_bytes)?,
        )
        .await?;
    drop(graph);
    let foreign = service
        .persist(
            &mut host_job,
            foreign,
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(5),
            SourceCommit {
                binding: None,
                principal: &principal,
                policy_revision: service.authorize_import(&principal).await?.policy_revision,
            },
        )
        .await?;
    drop(host_job);
    let wrong_scope = ng_driver_iec61850::goose::catalog::Catalog::compile(
        ng_driver_iec61850::goose::catalog::Reference {
            declaration: ng_driver_iec61850::goose::catalog::AssetSelection {
                digest: declaration.digest,
                server: 0,
            },
            observation: ng_driver_iec61850::goose::catalog::AssetSelection {
                digest: foreign.digest,
                server: 0,
            },
            domain: "PlantDomain".into(),
            control: "events".into(),
            access_point: "Main".into(),
            subnetwork: "Station".into(),
        },
        service.as_ref(),
        ng_driver_iec61850::goose::catalog::Bounds {
            max_original_bytes: settings.max_input_bytes,
            max_graph_bytes: settings.max_model_bytes,
            max_type_bytes: settings.max_source_bytes,
            max_catalog_bytes: settings.max_source_bytes,
            max_work: settings.max_source_work,
            max_depth: 64,
        },
        std::time::Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await?;
    let rejected = ng_driver_iec61850::goose::catalog::Wire::compile(
        Arc::clone(&wrong_scope),
        ng_driver_iec61850::goose::catalog::WireSelection {
            publisher: [2, 17, 34, 51, 68, 85],
            vlan: ng_proto_iec61850::goose::wire::Vlan::Tagged {
                identifier: 0,
                priority: 4,
                drop_eligible: false,
            },
            reserved_one: 0,
            reserved_two: 0,
            pdu_flag: false,
        },
    );
    assert!(matches!(
        rejected,
        Err(ng_gateway_sdk::error::DriverError::ConfigurationError(_))
    ));
    drop(wrong_scope);
    let document = settings.asset_dir.join(format!("{supporting}.source"));
    let original = std::fs::read(&document)?;
    let mut changed = original.clone();
    changed[0] ^= 1;
    std::fs::write(&document, &changed)?;
    assert!(matches!(
        native_inputs.read(observation.digest, context()).await,
        Err(DriverError::ValidationError(_))
    ));
    assert!(service
        .inspect_model(observation.digest, context())
        .await
        .is_err());
    std::fs::write(&document, &original)?;
    let captured = settings
        .asset_dir
        .join(format!("{}.source", observation.digest));
    let original = std::fs::read(&captured)?;
    let mut changed = original.clone();
    changed[0] ^= 1;
    std::fs::write(&captured, &changed)?;
    assert!(matches!(
        native_inputs.read(observation.digest, context()).await,
        Err(DriverError::ValidationError(_))
    ));
    assert!(service
        .inspect_model(observation.digest, context())
        .await
        .is_err());
    std::fs::write(&captured, &original)?;
    let cancelled = context();
    cancelled.cancel.cancel();
    assert!(service
        .inspect_model(observation.digest, cancelled)
        .await
        .is_err());
    service.shutdown().await?;
    assert_eq!(held.model(), &contract);
    assert!(service.source_outputs.available_permits() < before);
    drop(held);
    assert!(service.source_outputs.available_permits() < before);
    drop(compiled);
    assert_eq!(service.source_outputs.available_permits(), before);
    auth.service.stop().await?;
    println!(
        "OBSERVED_NATIVE_MMS_MODEL_INPUTS\t{}\t{}\t{}\tarchive-replay-fixture\tassociation-and-cpu-interruption-refused\tsupport-and-capture-corruption-refused\tlast-contract-owner-retired-original",
        observation.size_bytes, unrecorded.size_bytes, snapshot_digest,
    );
    Ok(())
}

/// Complete synthetic modelling owners admit native preparation; exact captured dependencies remain required.
#[tokio::test]
async fn native_goose_preparation_requires_actual_whole_namespace_and_exact_parts(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        max_jobs: 1,
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    // These synthetic standard identities exercise ownership, not normative model certification.
    let declaration = service
        .import_scl(include_bytes!("../../../../ng-gateway-protocols/iec61850/tests/fixtures/goose-engineering/source.scd").to_vec(), principal.clone())
        .await?;
    let base = service
        .import_nsd(
            NsdRole::Data,
            include_bytes!(
                "../../../../ng-gateway-protocols/iec61850/tests/fixtures/goose-engineering/acsi.nsd"
            )
            .to_vec(),
            principal.clone(),
        )
        .await?;
    let data_classes = service
        .import_nsd(NsdRole::Data, include_bytes!("../../../../ng-gateway-protocols/iec61850/tests/fixtures/goose-engineering/data-classes.nsd").to_vec(), principal.clone())
        .await?;
    let logical_nodes = service
        .import_nsd(NsdRole::Data, include_bytes!("../../../../ng-gateway-protocols/iec61850/tests/fixtures/goose-engineering/logical-nodes.nsd").to_vec(), principal.clone())
        .await?;
    let support = service
        .import_document(
            b"Laboratory PICS S17/server: substitution Unsupported for PlantDomain/GGIO1/Ind. Independent laboratory part and source evidence.".to_vec(),
            principal.clone(),
        )
        .await?;
    let claims = CapturedDeclarations::Published {
        snapshot: Box::new(CapturedContract {
            publication: EngineeringPublicationRecord {
                channel_id: 9,
                desired_revision: "3".into(),
                base_revision: Some("2".into()),
                source_digest: declaration.digest,
                preview_digest: AssetDigest::from([3; 32]),
                published_by: "user:1".into(),
                created_at: Utc::now(),
            },
            contract: IedContract {
                substitution: vec![ng_gateway_sdk::engineering::declarations::SubstitutionDeclaration {
                    support: ng_gateway_sdk::engineering::declarations::SupportDeclaration::Unsupported,
                    source: support.digest, locator: "PICS S17/server; PlantDomain/GGIO1/Ind".into(),
                    objects: vec![ng_gateway_sdk::engineering::declarations::ObjectScope {
                        domain: "PlantDomain".into(), logical_node: "GGIO1".into(),
                        path: vec![ng_gateway_sdk::engineering::declarations::ObjectComponent { name: "Ind".into(), indices: vec![] }],
                    }],
                }],
                manufacturer: None,
                model: None,
                firmware: None,
                domains: vec!["PlantDomain".into()],
                documents: std::iter::once(DocumentReference {
                    digest: support.digest,
                    roles: vec![DocumentRole::VendorDocumentation, DocumentRole::Pics],
                    label: "Laboratory declarations".into(),
                    locator: None,
                }).chain([base.digest, data_classes.digest, logical_nodes.digest].into_iter().map(|digest| DocumentReference {
                    digest,
                    roles: vec![DocumentRole::StandardReference],
                    label: "Synthetic modelling owner fixture".into(),
                    locator: None,
                })).collect(),
                parts: [
                    StandardPart::Scl6,
                    StandardPart::Semantics71,
                    StandardPart::Acsi72,
                    StandardPart::DataClasses73,
                    StandardPart::LogicalNodes74,
                    StandardPart::Mapping81,
                ]
                .into_iter()
                .map(|part| {
                    let source = match part {
                        StandardPart::Acsi72 => base.digest,
                        StandardPart::DataClasses73 => data_classes.digest,
                        StandardPart::LogicalNodes74 => logical_nodes.digest,
                        _ => support.digest,
                    };
                    PartDeclaration {
                        part,
                        edition: Edition { major: 2, amendment: 0 },
                        publication: "Explicit synthetic owner rule basis".into(),
                        sources: vec![source],
                    }
                })
                .collect(),
            },
        }),
    };
    let now = Utc::now();
    let metadata = AssetSource::Mms {
        channel_id: 9,
        configuration_revision: "3".parse()?,
        capture_id: Uuid::new_v4(),
        configuration_epoch: "4".into(),
        association_epoch: "7".into(),
        started_at: now,
        completed_at: now,
        declarations: CapturedDeclarationProvenance::try_from(
            super::super::capture::DeclarationFacts(&claims),
        )?,
    };
    let record = |operation, result| json!({"operation":operation,"response":{"config_epoch":"4","session_epoch":"7","result":result}});
    let mut records = vec![
        record(
            json!({"kind":"directory","class":"domains","domain":null,"continue_after":null}),
            json!({"kind":"directory","names":["PlantDomain"],"more_follows":false,"continue_after":null}),
        ),
        record(
            json!({"kind":"directory","class":"variables","domain":"PlantDomain","continue_after":null}),
            json!({"kind":"directory","names":["GGIO1$EX$Ind","GGIO1$EX$NamPlt","GGIO1$ST$Ind","LLN0$EX$NamPlt"],"more_follows":false,"continue_after":null}),
        ),
        record(
            json!({"kind":"directory","class":"dataSets","domain":"PlantDomain","continue_after":null}),
            json!({"kind":"directory","names":["LLN0$Events"],"more_follows":false,"continue_after":null}),
        ),
    ];
    let type_record = |item: &str, names: &[&str], scalar: bool| {
        record(
            json!({"kind":"variableType","domain":"PlantDomain","item":item}),
            json!({"kind":"variableType","deletable":false,"specification":{"kind":"structure","packed":false,"components":names.iter().map(|name|json!({"name":name,"specification":if scalar {json!({"kind":"boolean"})} else {json!({"kind":"visibleString","length":-255})}})).collect::<Vec<_>>()}}),
        )
    };
    records.push(type_record("GGIO1$ST$Ind", &["stVal"], true));
    for item in ["LLN0$EX$NamPlt", "GGIO1$EX$NamPlt"] {
        records.push(type_record(
            item,
            &["ldNs", "lnNs", "dataNs", "cdcNs"],
            false,
        ));
    }
    records.push(type_record("GGIO1$EX$Ind", &["dataNs", "cdcNs"], false));
    records.push(record(json!({"kind":"dataSetMembers","domain":"PlantDomain","item":"LLN0$Events"}),json!({"kind":"dataSetMembers","deletable":false,"members":[{"name":{"kind":"domain","domain":"PlantDomain","item":"GGIO1$ST$Ind$stVal"},"alternate_access":null}]})));
    let namespace_results = [4, 4, 2]
        .into_iter()
        .map(|count| {
            let values = (0..count)
                .map(|index| json!({"kind":"visibleString","value": if index+1==count {"IEC 61850-7-3:2007A"} else {"IEC 61850-7-4:2007A"}}))
                .collect::<Vec<_>>();
            json!({"kind":"success","value":{"kind":"structure","values":values}})
        })
        .collect::<Vec<_>>();
    records.push(record(json!({"kind":"namespaceRead","variables":[{"domain":"PlantDomain","item":"LLN0$EX$NamPlt"},{"domain":"PlantDomain","item":"GGIO1$EX$NamPlt"},{"domain":"PlantDomain","item":"GGIO1$EX$Ind"}]}),json!({"kind":"read","results":namespace_results})));
    let persist_capture = |claims: CapturedDeclarations| {
        let service = Arc::clone(&service);
        let principal = principal.clone();
        let mut metadata = metadata.clone();
        let records = &records;
        async move {
            if let AssetSource::Mms {
                declarations,
                capture_id,
                ..
            } = &mut metadata
            {
                *capture_id = Uuid::new_v4();
                *declarations = CapturedDeclarationProvenance::try_from(
                    super::super::capture::DeclarationFacts(&claims),
                )?;
            }
            let archive = serde_json::to_vec(
                &json!({"source":metadata,"declarations":claims,"records":records}),
            )?;
            let _: ng_engineering_iec61850::mms_capture::Archive<
                '_,
                AssetSource,
                CapturedDeclarations,
            > = serde_json::from_slice(&archive)?;
            let capture = Source::parse_mms(
                Bytes::from(archive),
                metadata,
                ng_proto_iec61850::scl::Limits::default(),
            )?;
            let mut host_job = Job::admit(&service.jobs, None)?;
            let (capture, graph) = service
                .compile(
                    &mut host_job,
                    capture,
                    service.reserve_model(service.settings.max_model_bytes)?,
                )
                .await?;
            drop(graph);
            Ok::<_, Box<dyn Error>>(
                service
                    .persist(
                        &mut host_job,
                        capture,
                        &CancellationToken::new(),
                        Instant::now() + Duration::from_secs(5),
                        SourceCommit {
                            binding: None,
                            principal: &principal,
                            policy_revision: service
                                .authorize_import(&principal)
                                .await?
                                .policy_revision,
                        },
                    )
                    .await?,
            )
        }
    };
    let observed = persist_capture(claims.clone()).await?;
    let reference = ng_driver_iec61850::goose::catalog::Reference {
        declaration: ng_driver_iec61850::goose::catalog::AssetSelection {
            digest: declaration.digest,
            server: 0,
        },
        observation: ng_driver_iec61850::goose::catalog::AssetSelection {
            digest: observed.digest,
            server: 0,
        },
        domain: "PlantDomain".into(),
        control: "events".into(),
        access_point: "AP".into(),
        subnetwork: "Station".into(),
    };
    let namespaces = NamespaceBasis {
        data: vec![base.digest, data_classes.digest, logical_nodes.digest],
        rules: ng_gateway_sdk::engineering::namespaces::NamespaceRules::Iec71Edition2,
        presence_rules: ng_gateway_sdk::engineering::namespaces::PresenceRules::Tr9010Edition1,
        services: vec![],
    };
    let bounds = ng_driver_iec61850::goose::catalog::Bounds {
        max_original_bytes: settings.max_input_bytes,
        max_graph_bytes: settings.max_model_bytes,
        max_type_bytes: settings.max_source_bytes,
        max_catalog_bytes: settings.max_source_bytes,
        max_work: settings.max_source_work,
        max_depth: 64,
    };
    // Every captured part and each modelling citation is a real preparation boundary.
    let private_cdc = service
        .import_nsd(
            NsdRole::Data,
            std::str::from_utf8(include_bytes!(
                "../../../../ng-gateway-protocols/iec61850/tests/fixtures/goose-engineering/data-classes.nsd"
            ))?
            .replacen("revision=\"A\">", "revision=\"A\" namespaceType=\"private\">", 1)
            .into_bytes(),
            principal.clone(),
        )
        .await?;
    for mutation in 0..10 {
        let mut invalid = claims.clone();
        let mut invalid_namespaces = namespaces.clone();
        let CapturedDeclarations::Published { snapshot } = &mut invalid else {
            return Err("captured claims missing".into());
        };
        match mutation {
            0..=5 => {
                snapshot.contract.parts.remove(mutation);
            }
            6 => {
                snapshot
                    .contract
                    .parts
                    .iter_mut()
                    .find(|part| part.part == StandardPart::DataClasses73)
                    .ok_or("CDC part missing")?
                    .sources = vec![base.digest]
            }
            7 => {
                snapshot
                    .contract
                    .parts
                    .iter_mut()
                    .find(|part| part.part == StandardPart::DataClasses73)
                    .ok_or("CDC part missing")?
                    .edition
                    .amendment = 1
            }
            8 => {
                snapshot
                    .contract
                    .documents
                    .iter_mut()
                    .find(|original| original.digest == data_classes.digest)
                    .ok_or("CDC original missing")?
                    .roles = vec![DocumentRole::VendorDocumentation]
            }
            _ => {
                snapshot
                    .contract
                    .parts
                    .iter_mut()
                    .find(|part| part.part == StandardPart::DataClasses73)
                    .ok_or("CDC part missing")?
                    .sources = vec![private_cdc.digest];
                snapshot.contract.documents.push(DocumentReference {
                    digest: private_cdc.digest,
                    roles: vec![DocumentRole::StandardReference],
                    label: "Private CDC cannot claim standard ownership".into(),
                    locator: None,
                });
                invalid_namespaces.data[1] = private_cdc.digest;
            }
        }
        let rejected = persist_capture(invalid).await?;
        let mut invalid_source = reference.clone();
        invalid_source.observation.digest = rejected.digest;
        let admission_before = service.source_outputs.available_permits();
        let failed = ng_driver_iec61850::goose::preparation::PreparedSource::compile(
            ng_driver_iec61850::goose::preparation::Request {
                source: invalid_source,
                namespaces: invalid_namespaces,
            },
            service.as_ref(),
            bounds,
            std::time::Instant::now() + Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await;
        let failure = failed
            .err()
            .ok_or("invalid capture admitted native source")?;
        assert!(
            matches!(
                failure,
                ng_gateway_sdk::error::DriverError::ConfigurationError(_)
            ),
            "invalid six-part capture {mutation} must reject configuration: {failure:?}"
        );
        assert_eq!(
            service.source_outputs.available_permits(),
            admission_before,
            "rejected source compilation releases its complete admission"
        );
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // Static factory model conversion is exercised without unsafe FFI ownership or network IO.
        let factory = ng_driver_iec61850::converter::Iec61850Converter;
        let mut policy = GooseConfig {
            capture: ng_driver_iec61850::goose::capture::Policy {
                interface: "qualification".into(),
                max_frame_bytes: 9216,
                kernel_buffer_bytes: 64 * 1024,
                max_batch_frames: 64,
                max_batch_bytes: 64 * 1024,
                max_timestamp_error_us: 2000,
            },
            sources: vec![configuration::Source {
                id: "qualified-events".into(),
                reference: reference.clone(),
                namespaces: namespaces.clone(),
                publisher: [2, 17, 34, 51, 68, 85],
                tag: configuration::Tag::Tagged {
                    identifier: 0,
                    priority: 4,
                },
                traffic_domain: configuration::TrafficDomain::Normal,
                tal_multiplier: 1,
                expiry_offset_ms: 0,
                max_tal_ms: 5000,
                recovery_confirmations: 2,
            }],
            limits: configuration::Limits {
                compilation: bounds,
                max_sources: 1,
                max_points: 2,
                max_devices: 1,
                max_source_model_bytes: 64 * 1024,
                max_group_model_bytes: 256 * 1024,
                max_source_output_bytes: 16 * 1024,
                max_retained_sample_bytes: 64 * 1024,
                max_source_frame_bytes: 64 * 1024,
                max_retained_frame_bytes: 256 * 1024,
                max_type_nodes: 4096,
                max_dataset_members: 64,
                max_decode_bytes: 64 * 1024,
                max_decode_work: 1024 * 1024,
                freshness_retry_ms: 5,
            },
            initialization_timeout_ms: 2000,
            shutdown_timeout_ms: 2000,
            health_interval_ms: 5,
        };
        let native = std::env::var("NG_IEC61850_PREPARED_CAPTURE_INTERFACE").ok();
        if let Some(interface) = &native {
            policy.capture.interface = interface.clone();
            let mac = std::env::var("NG_IEC61850_PREPARED_PUBLISHER_MAC")?;
            let bytes = mac
                .split(':')
                .map(|byte| u8::from_str_radix(byte, 16))
                .collect::<Result<Vec<_>, _>>()?;
            policy.sources[0].publisher = bytes
                .try_into()
                .map_err(|_| "six-byte publisher MAC required")?;
        }
        let model = ChannelModel {
            id: 1,
            name: "GOOSE".into(),
            driver_id: 1,
            collection_type: CollectionType::Report,
            report_type: ReportType::Change,
            period: None,
            status: Status::Enabled,
            connection_policy: ConnectionPolicy::default(),
            driver_config: serde_json::to_value(ng_driver_iec61850::config::ChannelConfig::Goose(
                Box::new(policy.clone()),
            ))?,
        };
        if std::env::var_os("NG_PHASE01_IEC61850_IMAGE").is_some() {
            crate::southward::ingress::tests::native_driver::native_material::exercise_goose_material(
                &auth.original_runtime,
                auth.repository().revocation_store(),
                Arc::clone(&service) as Arc<dyn ng_gateway_sdk::engineering::Originals>,
                &model,
                &settings.asset_dir.join(format!("{}.source", support.digest)),
                || service.models.available_permits(),
            )
            .await?;
        }
        let channel = factory.convert_runtime_channel(model.clone())?;
        let mut polling = model.clone();
        polling.collection_type = CollectionType::Collection;
        polling.period = Some(1000);
        assert!(factory.convert_runtime_channel(polling).is_err());
        let context = ng_gateway_sdk::southward::preparation::Context {
            channel: Arc::clone(&channel),
            originals: Arc::clone(&service) as Arc<dyn ng_gateway_sdk::engineering::Originals>,
            revocations: Arc::new(ng_gateway_sdk::revocation::Unavailable),
            deadline: std::time::Instant::now() + Duration::from_secs(10),
            cancel: CancellationToken::new(),
        };
        let resources = IecConnector::prepare_configuration(context.clone())
            .await?
            .ok_or("GOOSE resources")?;
        assert!(resources.accepts(channel.as_ref()));
        resources.verify(context.clone()).await?;
        let mut changed = model.clone();
        changed.driver_config["sources"][0]["trafficDomain"] = "simulated".into();
        let changed = factory.convert_runtime_channel(changed)?;
        assert!(!resources.accepts(changed.as_ref()));
        let device = factory.convert_runtime_device(DeviceModel {
            id: 10,
            channel_id: 1,
            device_name: "IED".into(),
            device_type: "ied".into(),
            status: Status::Enabled,
            driver_config: Some(json!({"logicalDevice":"PlantDomain"})),
        })?;
        let point_model = PointModel {
            id: 7,
            device_id: 10,
            name: "point-7".into(),
            key: "point-7".into(),
            r#type: DataPointType::Telemetry,
            data_type: DataType::Boolean,
            access_mode: AccessMode::Read,
            unit: None,
            min_value: None,
            max_value: None,
            transform: ng_gateway_sdk::transform::Transform::default(),
            driver_config: json!({"kind":"gooseRead","configuration":{"sourceId":"qualified-events",
                "value":{"memberIndex":0,"path":[]},"quality":null,"time":null}}),
        };
        let mut write = point_model.clone();
        write.access_mode = AccessMode::Write;
        assert!(factory.convert_runtime_point(write).is_err());
        let point = factory.convert_runtime_point(point_model)?;
        let host_prepared = ng_gateway_sdk::southward::preparation::Prepared::new(
            Arc::clone(&resources),
            Arc::new(()),
        );
        let (native_context, fixture) =
            crate::southward::ingress::tests::goose::native_factory_context(
                Arc::clone(&channel),
                device,
                point,
                host_prepared,
            )?;
        let registry = Arc::clone(&native_context.ethernet_captures);
        let mut missing = native_context.clone();
        missing.prepared = None;
        assert!(matches!(
            IecConnector::new(missing).await,
            Err(ng_gateway_sdk::error::DriverError::ConfigurationError(_))
        ));
        let mut incomplete = native_context.clone();
        incomplete.points_by_device.clear();
        assert!(matches!(
            IecConnector::new(incomplete).await,
            Err(ng_gateway_sdk::error::DriverError::ConfigurationError(_))
        ));
        assert_eq!(
            registry.reserved_bytes()?,
            0,
            "rejected construction releases model capacity"
        );
        let connector = IecConnector::new(native_context).await?;
        assert_eq!(
            registry.reserved_bytes()?,
            policy.limits.max_group_model_bytes,
            "construction retains only model admission"
        );
        if native.is_some() {
            let peer = std::env::var("NG_IEC61850_PREPARED_PEER")?;
            let interface = std::env::var("NG_IEC61850_PREPARED_PEER_INTERFACE")?;
            let mut publisher = tokio::process::Command::new(peer);
            publisher.arg(interface);
            fixture.exercise_native(connector, publisher).await?;
        } else {
            connector.shutdown().await?;
            drop(connector);
        }
        assert_eq!(
            registry.reserved_bytes()?,
            0,
            "last native model owner releases admission"
        );
        let original = settings
            .asset_dir
            .join(format!("{}.source", support.digest));
        let bytes = tokio::fs::read(&original).await?;
        let mut changed = bytes.clone();
        changed[0] ^= 1;
        tokio::fs::write(&original, &changed).await?;
        assert!(
            resources.verify(context.clone()).await.is_err(),
            "cached source verification must rehash supporting originals"
        );
        tokio::fs::write(&original, bytes).await?;
        resources.verify(context).await?;
        drop(resources);
        // Exercise the sole real coordinator with native conversion and original qualification.
        let publication_fixture = super::super::goose_publication_fixture::coordinator(
            &auth.repository(),
            &auth.db,
            Arc::clone(&service),
        )
        .await?;
        let coordinator = Arc::clone(&publication_fixture.coordinator);
        let mut connection = serde_json::to_value(&policy)?;
        let object = connection
            .as_object_mut()
            .ok_or("GOOSE connection object")?;
        object.remove("sources");
        object.insert("protocol".into(), "goose".into());
        let acquisition = PublicationAcquisition::Goose {
            mapping: intent::MappingRequest {
                devices: vec![intent::Device {
                    domain: "PlantDomain".into(),
                    name: "Published GOOSE device".into(),
                }],
                sources: vec![intent::Source {
                    id: "qualified-events".into(),
                    selection: SourceRequest {
                        namespaces: namespaces.clone(),
                        declaration: AssetSelection {
                            digest: reference.declaration.digest,
                            server: reference.declaration.server,
                        },
                        observation: AssetSelection {
                            digest: reference.observation.digest,
                            server: reference.observation.server,
                        },
                        domain: reference.domain.clone(),
                        control: reference.control.clone(),
                        access_point: reference.access_point.clone(),
                        subnetwork: reference.subnetwork.clone(),
                    },
                    publisher: policy.sources[0].publisher,
                    tag: intent::Tag::Tagged {
                        identifier: 0,
                        priority: 4,
                    },
                    traffic_domain: intent::TrafficDomain::Normal,
                    tal_multiplier: 1,
                    expiry_offset_ms: 0,
                    max_tal_ms: 5000,
                    recovery_confirmations: 2,
                }],
                points: vec![intent::Point {
                    source_index: 0,
                    name: "Published value".into(),
                    key: "published-value".into(),
                    r#type: ng_gateway_domain::enums::common::DataPointType::Telemetry,
                    unit: None,
                    value: intent::Field {
                        member_index: 0,
                        path: vec![],
                    },
                    quality: None,
                    source_time: None,
                }],
            },
        };
        let request = PublicationRequest {
            target: PublicationTarget::Create,
            channel: PublicationChannel {
                name: "qualified-goose-publication".into(),
                driver_id: 1,
                status: ng_gateway_domain::enums::common::Status::Disabled,
                period: None,
                report_type: ng_gateway_domain::enums::common::ReportType::Change,
                connection_policy: ConnectionPolicy::default(),
                connection_config: connection,
            },
            acquisition,
        };
        let preview = service
            .prepare_publication_fixture(
                declaration.digest,
                request.clone(),
                Arc::clone(&coordinator),
            )
            .await?
            .preview();
        assert!(
            preview.page.contract.is_none(),
            "an Ethernet group has no invented association-wide IED contract"
        );
        let preview_digest = preview.page.preview_digest;
        drop(preview);
        let mut proposal = service
            .prepare_publication_fixture(
                declaration.digest,
                request.clone(),
                Arc::clone(&coordinator),
            )
            .await?;
        let decision = auth
            .service
            .authorize(
                principal.user_id,
                principal.credential_generation,
                &ng_gateway_domain::authentication::Permission::AnyRole(vec![
                    ng_gateway_domain::rbac::SYSTEM_ADMIN_ROLE_CODE.into(),
                ]),
            )
            .await?;
        proposal.authorize(preview_digest, principal.clone(), decision)?;
        auth.db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,"CREATE TRIGGER injected_dependency_failure BEFORE INSERT ON engineering_publication_dependency BEGIN SELECT RAISE(ABORT,'injected source dependency failure'); END")).await?;
        assert!(coordinator.publish_fixture(proposal).await.is_err());
        let absent = auth
            .db
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT count(*) AS count FROM channel WHERE name='qualified-goose-publication'",
            ))
            .await?
            .ok_or("publication rollback count")?;
        assert_eq!(
            absent.try_get::<i64>("", "count")?,
            0,
            "failed dependency rolls back complete candidate topology"
        );
        auth.db
            .execute_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "DROP TRIGGER injected_dependency_failure",
            ))
            .await?;
        let mut proposal = service
            .prepare_publication_fixture(
                declaration.digest,
                request.clone(),
                Arc::clone(&coordinator),
            )
            .await?;
        proposal.authorize(preview_digest, principal.clone(), decision)?;
        let receipt = coordinator.publish_fixture(proposal).await?;
        assert!(receipt.contract.is_none());
        let published_channel = receipt.publication.channel_id;
        let row = auth
            .db
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT driver_config FROM channel WHERE id=?",
                vec![published_channel.into()],
            ))
            .await?
            .ok_or("published GOOSE channel")?;
        let config: Value = serde_json::from_str(&row.try_get::<String>("", "driver_config")?)?;
        assert_eq!(config["protocol"], "goose");
        assert!(config.get("reportSources").is_none());
        let mut conflicting = request.clone();
        conflicting.channel.name = "other-GOOSE-channel".into();
        let conflict = service
            .prepare_publication_fixture(declaration.digest, conflicting, Arc::clone(&coordinator))
            .await;
        assert!(
            matches!(conflict, Err(NGError::ConfigurationConflict(_))),
            "business-device name conflicts must reject preview before desired mutation: {:?}",
            conflict.as_ref().err(),
        );
        let dependencies=auth.db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,"SELECT count(*) AS count FROM engineering_publication_dependency WHERE channel_id=?",vec![published_channel.into()])).await?.ok_or("dependency count")?;
        assert_eq!(dependencies.try_get::<i64>("", "count")?, 6);
        for digest in [
            observed.digest,
            base.digest,
            data_classes.digest,
            logical_nodes.digest,
            support.digest,
        ] {
            assert!(
                auth.db
                    .execute_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Sqlite,
                        "DELETE FROM engineering_asset WHERE digest=?",
                        vec![digest.to_string().into()]
                    ))
                    .await
                    .is_err(),
                "published dependency cannot be deleted"
            );
        }
        let native_publication = async {
            if native.is_some() {
                let state = ConfigurationRow::read(&auth.db, published_channel)
                    .await?
                    .ok_or("published desired revision")?;
                let mut enabled = request.clone();
                enabled.target = PublicationTarget::Replace {
                    channel_id: published_channel,
                    base_revision: state.desired_revision_value()?.to_string().parse()?,
                };
                enabled.channel.status = ng_gateway_domain::enums::common::Status::Enabled;
                let reviewed = service
                    .prepare_publication_fixture(
                        declaration.digest,
                        enabled.clone(),
                        Arc::clone(&coordinator),
                    )
                    .await?
                    .preview();
                let expected = reviewed.page.preview_digest;
                drop(reviewed);
                let mut candidate = service
                    .prepare_publication_fixture(
                        declaration.digest,
                        enabled,
                        Arc::clone(&coordinator),
                    )
                    .await?;
                candidate.authorize(expected, principal.clone(), decision)?;
                let peer = std::env::var("NG_IEC61850_PREPARED_PEER")?;
                let peer_interface = std::env::var("NG_IEC61850_PREPARED_PEER_INTERFACE")?;
                let (committed, observed) = tokio::join!(
                    coordinator.publish_fixture(candidate),
                    publication_fixture.observe_publisher(
                        published_channel,
                        &peer,
                        &peer_interface
                    )
                );
                let committed = committed?;
                observed?;
                assert_eq!(committed.publication.desired_revision, "2");
                assert_eq!(
                    committed.configuration.state,
                    ng_gateway_domain::domain::configuration::ConfigurationState::Active
                );
            }
            Ok::<_, Box<dyn Error>>(())
        }
        .await;
        let shutdown = publication_fixture.shutdown().await;
        shutdown?;
        native_publication?;
        if native.is_some() {
            let fresh = super::super::goose_publication_fixture::Fixture::attach(
                &auth.repository(),
                Arc::clone(&service),
            )
            .await?;
            let restored = async {
                let peer = std::env::var("NG_IEC61850_PREPARED_PEER")?;
                let interface = std::env::var("NG_IEC61850_PREPARED_PEER_INTERFACE")?;
                let (restored, observed) = tokio::join!(
                    fresh.coordinator.restore(),
                    fresh.observe_publisher(published_channel, &peer, &interface)
                );
                restored?;
                observed?;
                let state = ConfigurationRow::read(&auth.db, published_channel)
                    .await?
                    .ok_or("restored desired revision")?;
                assert_eq!(
                    state.desired_revision_value()?,
                    2,
                    "restart must not fabricate a new desired revision"
                );
                Ok::<_, Box<dyn Error>>(())
            }
            .await;
            fresh.shutdown().await?;
            restored?;
        }

        drop(coordinator);
        drop(publication_fixture);
    }
    let prepared = ng_driver_iec61850::goose::preparation::PreparedSource::compile(
        ng_driver_iec61850::goose::preparation::Request {
            source: reference.clone(),
            namespaces: namespaces.clone(),
        },
        service.as_ref(),
        bounds,
        std::time::Instant::now() + Duration::from_secs(10),
        CancellationToken::new(),
    )
    .await?;
    assert_eq!(
        prepared
            .value::<ng_driver_iec61850::goose::preparation::PreparedSource>()
            .ok_or("prepared source")?
            .scope_count(),
        3
    );
    let wire = ng_driver_iec61850::goose::preparation::PreparedSource::wire(
        Arc::clone(&prepared),
        ng_driver_iec61850::goose::catalog::WireSelection {
            publisher: [2, 17, 34, 51, 68, 85],
            vlan: ng_proto_iec61850::goose::wire::Vlan::Tagged {
                identifier: 0,
                priority: 4,
                drop_eligible: false,
            },
            reserved_one: 0,
            reserved_two: 0,
            pdu_flag: false,
        },
    )?;
    assert_eq!(wire.view().header.app_id, 0x8001);
    assert_eq!(wire.view().members.len(), 1);
    service.shutdown().await?;
    assert!(service.models.available_permits() < settings.model_pool_bytes);
    drop(prepared);
    assert!(service.models.available_permits() < settings.model_pool_bytes);
    drop(wire);
    assert_eq!(
        service.models.available_permits(),
        settings.model_pool_bytes
    );
    auth.service.stop().await?;
    Ok(())
}
