//! Own the original single SQLite transaction for one complete engineering publication.

use super::{
    assets, EngineeringPublicationStore, PublicationInsert, PublicationSql, PublicationWrite,
    SqlitePublicationStore,
};
use crate::{
    action::ActionRepository,
    auth_identity::AuthIdentityRepository,
    channel_configuration::{
        identifiers::{Table, TopologyIds},
        ChannelConfigurationRepository,
    },
    configuration_change::ChannelTopology,
    control_authority::ControlAuthorityRepository,
    device::DeviceRepository,
    persistence::{
        channel::Model as ChannelModel, device::Model, driver::Entity, point::Model as PointModel,
    },
    point::PointRepository,
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use chrono::Utc;
use ng_gateway_domain::{
    domain::{
        configuration::ConfigurationView,
        driver::DriverArtifactIdentity,
        engineering::AssetSource,
        engineering_publication::{
            CompiledAcquisition, EngineeringPublicationRecord, PublicationAcquisition,
            PublicationMapping, PublicationRequest, PublicationTarget, RemovedEngineeringEntity,
        },
    },
    enums::common::Status,
    error::{storage::StorageError, NGError, NGResult},
    ports::engineering_publication::{
        PublicationCommitFence, PublicationRefusal, PublicationReview, PublicationRuntime,
        PublicationSnapshot,
    },
    settings::EngineeringSettings,
};
use ng_gateway_sdk::engineering::{declarations::DocumentRole, AssetDigest};
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    IntoActiveModel, TransactionTrait,
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Error as IoError, Result as StdResult, Write},
};

struct StoredSnapshot {
    topology: Option<ChannelTopology>,
    configuration: Option<ConfigurationView>,
    identity: DriverArtifactIdentity,
}

impl PublicationSnapshot for StoredSnapshot {
    fn review(
        self: Box<Self>,
        request: &PublicationRequest,
        mapping: &PublicationMapping,
        maximum: usize,
    ) -> NGResult<PublicationReview> {
        let (device_ids, point_ids, removed) = identities(self.topology.as_ref(), mapping)?;
        let digest = preview_digest(
            request,
            mapping,
            self.topology.as_ref(),
            &self.identity,
            maximum,
        )?;
        Ok(PublicationReview {
            digest,
            identity: self.identity,
            configuration: self.configuration,
            device_ids,
            point_ids,
            removed,
        })
    }
}

#[async_trait]
impl EngineeringPublicationStore for SqlitePublicationStore {
    async fn preview(
        &self,
        request: &PublicationRequest,
        settings: &EngineeringSettings,
        driver: &(dyn Fn(i32) -> NGResult<DriverArtifactIdentity> + Sync),
    ) -> NGResult<Box<dyn PublicationSnapshot>> {
        let transaction = self.db.begin().await.map_err(StorageError::database)?;
        match snapshot_in(&transaction, request, settings, driver).await {
            Ok(snapshot) => {
                transaction.commit().await.map_err(StorageError::database)?;
                Ok(Box::new(snapshot))
            }
            Err(error) => {
                transaction
                    .rollback()
                    .await
                    .map_err(StorageError::database)?;
                Err(error)
            }
        }
    }

    async fn check_device_names(
        &self,
        request: &PublicationRequest,
        mapping: &PublicationMapping,
    ) -> NGResult<()> {
        check_names(&self.db, request, mapping).await
    }

    async fn commit(
        &self,
        input: PublicationWrite,
        runtime: &mut dyn PublicationRuntime,
    ) -> NGResult<EngineeringPublicationRecord> {
        let fence = runtime.commit_fence();
        fence.check()?;
        let read = self.db.begin().await.map_err(StorageError::database)?;
        AuthIdentityRepository::validate_session(
            &read,
            input.authorization.0,
            input.authorization.1,
        )
        .await?;
        let snapshot = snapshot_in(&read, &input.request, &input.settings, |id| {
            runtime.driver_identity(id)
        })
        .await?;
        validate_review(&snapshot, &input)?;
        check_names(&read, &input.request, &input.mapping.page).await?;
        let (devices, points, _removed) =
            identities(snapshot.topology.as_ref(), &input.mapping.page)?;
        let prior = snapshot.topology.as_ref().map(|stage| stage.channel.id);
        drop(snapshot);
        read.commit().await.map_err(StorageError::database)?;
        let mut ids = TopologyIds::reserve_counts(
            &self.writer,
            [
                usize::from(prior.is_none()),
                devices.iter().filter(|id| id.is_none()).count(),
                points.iter().filter(|id| id.is_none()).count(),
                0,
            ],
            Some(input.authorization),
            fence.origin.as_ref().and_then(|origin| origin.deadline()),
        )
        .await?;
        let channel = match prior {
            Some(id) => id,
            None => {
                let id = ids.take(Table::Channel)?;
                runtime.claim_channel(id)?;
                id
            }
        };
        let resolve =
            |values: Vec<Option<i32>>, ids: &mut TopologyIds, table| -> NGResult<Vec<i32>> {
                values
                    .into_iter()
                    .map(|value| match value {
                        Some(id) => Ok(id),
                        None => ids.take(table).map_err(NGError::from),
                    })
                    .collect()
            };
        let devices = resolve(devices, &mut ids, Table::Device)?;
        let points = resolve(points, &mut ids, Table::Point)?;
        let rechecked = runtime.driver_identity(input.request.channel.driver_id)?;
        if rechecked != input.identity {
            return Err(conflict(
                "loaded engineering driver changed during preparation",
            ));
        }
        let topology = input.project(channel, &devices, &points)?;
        let (digest, bytes, work) = topology.fingerprint(input.settings.max_mapping_bytes)?;
        let revision = match input.request.target {
            PublicationTarget::Create => 1,
            PublicationTarget::Replace { base_revision, .. } => u64::from(base_revision)
                .checked_add(1)
                .ok_or_else(|| invalid("configuration revision exhausted"))?,
        };
        let prepared = (|| {
            let validated = runtime.validate(topology.into())?;
            if validated != channel {
                return Err(invalid(
                    "validated channel identity differs from the proposed row",
                ));
            }
            runtime.check_stopping()?;
            runtime.ready_to_commit(revision)
        })();
        if let Err(error) = prepared {
            runtime.discard_validation();
            return Err(error);
        }
        let queued = WriteAdmission {
            class: WriteClass::Application,
            bytes: bytes
                .max(input.receiving.bytes())
                .saturating_add(input.request_json.capacity()),
            work: work.max(1),
            deadline: fence.origin.as_ref().and_then(|o| o.deadline()),
        };
        let result = self
            .writer
            .submit(queued, || {
                Ok(Publish {
                    input,
                    plan: PublicationPlan {
                        channel,
                        devices,
                        points,
                        digest,
                        revision,
                    },
                    fence,
                })
            })
            .await;
        match result {
            Ok(Published::Committed(row)) => Ok(row),
            Ok(Published::Refused(refusal)) => {
                runtime.discard_validation();
                runtime.refuse_publication(refusal);
                Err(NGError::ResourceExhausted(
                    "durable engineering publication count/bytes".into(),
                ))
            }
            Err(error) => {
                if error.unconfirmed_write().is_none() {
                    runtime.discard_validation();
                }
                Err(error)
            }
        }
    }
}

async fn check_names<C: ConnectionTrait>(
    db: &C,
    request: &PublicationRequest,
    mapping: &PublicationMapping,
) -> NGResult<()> {
    let retained = match request.target {
        PublicationTarget::Create => None,
        PublicationTarget::Replace { channel_id, .. } => Some(channel_id),
    };
    let names = (0..mapping.devices.len())
        .map(|index| mapping.device_name(index))
        .collect::<NGResult<Vec<_>>>()?;
    PublicationSql::check_device_names(db, &names, retained).await
}

async fn snapshot_in<C: ConnectionTrait>(
    db: &C,
    request: &PublicationRequest,
    settings: &EngineeringSettings,
    driver: impl FnOnce(i32) -> NGResult<DriverArtifactIdentity> + Send,
) -> NGResult<StoredSnapshot> {
    validate_request(request)?;
    for document in request
        .acquisition
        .contract()
        .into_iter()
        .flat_map(|contract| &contract.documents)
    {
        let source = assets::get(db, document.digest).await?.ok_or_else(|| {
            conflict("IED supporting document is absent from the durable catalog")
        })?;
        // Namespace originals retain their parsed provenance and cannot stand in for PICS.
        let admitted = match &source.source {
            AssetSource::Document {} => true,
            AssetSource::Nsd { .. } => {
                document.roles.as_slice() == [DocumentRole::StandardReference]
            }
            _ => false,
        };
        if !admitted {
            return Err(invalid(
                "IED references require supporting documents or explicit NSD standard-reference originals",
            ));
        }
    }
    let identity = driver(request.channel.driver_id)?;
    let (topology, configuration) = match &request.target {
        PublicationTarget::Create => (None, None),
        PublicationTarget::Replace {
            channel_id,
            base_revision,
        } => {
            let expected = i64::from(*base_revision);
            let state = ChannelConfigurationRepository::get(db, *channel_id)
                .await?
                .ok_or_else(|| conflict("engineering target configuration is absent"))?;
            if state.desired_revision != expected {
                return Err(conflict("engineering base revision changed"));
            }
            let topology = PublicationSql::snapshot(
                db,
                *channel_id,
                settings
                    .max_mapping_points
                    .saturating_mul(3)
                    .saturating_add(1),
                settings.max_mapping_bytes,
            )
            .await?;
            if topology.channel.driver_id != request.channel.driver_id {
                return Err(invalid(
                    "IEC engineering replacement cannot change the channel driver identity",
                ));
            }
            (
                Some(topology),
                Some(ConfigurationView::try_from(&state).map_err(StorageError::database)?),
            )
        }
    };
    PublicationSql::check_name(
        db,
        &request.channel.name,
        topology.as_ref().map(|prior| prior.channel.id),
    )
    .await?;
    // Persisted metadata must still name the factory's actual loaded bytes.
    let driver = Entity::find_by_id(request.channel.driver_id)
        .one(db)
        .await
        .map_err(StorageError::database)?
        .ok_or_else(|| invalid("engineering driver definition is absent"))?;
    if DriverArtifactIdentity::try_from(&driver).map_err(|error| invalid(&error.to_string()))?
        != identity
    {
        return Err(conflict(
            "engineering driver definition differs from its loaded artifact",
        ));
    }
    Ok(StoredSnapshot {
        topology,
        configuration,
        identity,
    })
}
async fn commit_in(
    transaction: &DatabaseTransaction,
    proposal: &PublicationWrite,
    plan: &PublicationPlan,
    fence: &PublicationCommitFence,
    refusal_observed: &mut Option<PublicationRefusal>,
) -> NGResult<(EngineeringPublicationRecord, u64)> {
    // This first SQL write shares the durable physical-control writer fence.
    let routes = ControlAuthorityRepository::guard_configuration_channels(
        transaction,
        &proposal.old_channels,
        &proposal.receiving,
    )
    .await
    .map_err(|error| error.into_received_configuration_error(&proposal.receiving))?;
    AuthIdentityRepository::validate_session(
        transaction,
        proposal.authorization.0,
        proposal.authorization.1,
    )
    .await?;
    let snapshot = snapshot_in(transaction, &proposal.request, &proposal.settings, |id| {
        if id == proposal.request.channel.driver_id {
            Ok(proposal.identity.clone())
        } else {
            Err(conflict("publication driver identity changed"))
        }
    })
    .await?;
    validate_review(&snapshot, proposal)?;
    check_names(transaction, &proposal.request, &proposal.mapping.page).await?;
    if assets::get(transaction, proposal.mapping.page.digest)
        .await?
        .is_none()
    {
        return Err(conflict("durable engineering source is absent"));
    }
    let (retained_devices, retained_points, removed) =
        identities(snapshot.topology.as_ref(), &proposal.mapping.page)?;
    let removed_devices = removed
        .iter()
        .filter(|entry| entry.kind == "device")
        .map(|entry| entry.id)
        .collect::<Vec<_>>();
    ControlAuthorityRepository::remove_routes(
        transaction,
        &removed_devices,
        &proposal.published_by,
        "Device route removed by reviewed engineering publication",
        &proposal.control_capacity,
        &proposal.receiving,
    )
    .await
    .map_err(|error| error.into_received_configuration_error(&proposal.receiving))?;
    let channel_id = plan.channel;
    if let Some(prior) = snapshot.topology.as_ref() {
        if prior.channel.id != channel_id {
            return Err(conflict("engineering channel reservation changed"));
        }
    } else {
        proposal
            .channel_row(channel_id, &plan.points)?
            .into_active_model()
            .reset_all()
            .insert(transaction)
            .await
            .map_err(StorageError::database)?;
        ChannelConfigurationRepository::insert_initial(transaction, channel_id).await?;
    }
    // Remove only reviewed missing rows. Matching domain/key identities survive revisions.
    for entry in &removed {
        match entry.kind.as_str() {
            "point" => {
                PointRepository::delete_by_ids(vec![entry.id], transaction).await?;
            }
            "action" => {
                ActionRepository::delete_ids(vec![entry.id], transaction).await?;
            }
            "device" => {}
            _ => return Err(invalid("unknown engineering removal role")),
        }
    }
    if !removed_devices.is_empty() {
        DeviceRepository::delete_by_ids(removed_devices, transaction).await?;
    }
    if retained_devices.len() != plan.devices.len() || retained_points.len() != plan.points.len() {
        return Err(conflict("engineering mapping cardinality changed"));
    }
    for (index, retained) in retained_devices.into_iter().enumerate() {
        let id = plan.devices[index];
        let row = proposal
            .device_row(index, id, channel_id)?
            .into_active_model()
            .reset_all();
        match retained {
            Some(previous) if previous != id => {
                return Err(conflict("engineering device identity changed"))
            }
            Some(_) => {
                row.update(transaction)
                    .await
                    .map_err(StorageError::database)?;
            }
            None => {
                row.insert(transaction)
                    .await
                    .map_err(StorageError::database)?;
            }
        }
    }
    for (index, retained) in retained_points.into_iter().enumerate() {
        let id = plan.points[index];
        let row = proposal
            .point_row(index, id, &plan.devices)?
            .into_active_model()
            .reset_all();
        match retained {
            Some(previous) if previous != id => {
                return Err(conflict("engineering point identity changed"))
            }
            Some(_) => {
                row.update(transaction)
                    .await
                    .map_err(StorageError::database)?;
            }
            None => {
                row.insert(transaction)
                    .await
                    .map_err(StorageError::database)?;
            }
        }
    }
    if snapshot.topology.is_some() {
        proposal
            .channel_row(channel_id, &plan.points)?
            .into_active_model()
            .reset_all()
            .update(transaction)
            .await
            .map_err(StorageError::database)?;
    }
    ControlAuthorityRepository::invalidate_changed_configuration_routes(
        transaction,
        &routes,
        &proposal.published_by,
        &proposal.control_capacity,
        &proposal.receiving,
    )
    .await
    .map_err(|error| error.into_received_configuration_error(&proposal.receiving))?;
    if ChannelTopology::stored_fingerprint(
        transaction,
        channel_id,
        proposal.settings.max_mapping_bytes,
    )
    .await?
        != plan.digest
    {
        return Err(conflict(
            "actual engineering topology differs from the validated candidate",
        ));
    }
    let id = channel_id;
    let previous = ChannelConfigurationRepository::get(transaction, id)
        .await?
        .ok_or_else(|| NGError::Error(format!("configuration state missing for channel {id}")))?;
    let revision = if snapshot.topology.is_none() {
        previous
            .desired_revision_value()
            .map_err(StorageError::database)?
    } else {
        ChannelConfigurationRepository::advance(
            transaction,
            id,
            previous
                .desired_revision_value()
                .map_err(StorageError::database)?,
        )
        .await?
        .desired_revision_value()
        .map_err(StorageError::database)?
    };
    let publication = EngineeringPublicationRecord {
        channel_id,
        desired_revision: revision.to_string(),
        base_revision: snapshot.configuration.map(|view| view.desired_revision),
        source_digest: proposal.mapping.page.digest,
        preview_digest: proposal.preview_digest,
        published_by: proposal.published_by.to_owned(),
        created_at: Utc::now(),
    };
    let admission = PublicationSql::insert(
        transaction,
        &publication,
        &proposal.request_json,
        proposal.request.acquisition.contract(),
        &publication_dependencies(&proposal.mapping.page),
        &proposal.publication_limits,
    )
    .await?;
    let refusal = match admission {
        PublicationInsert::Inserted => None,
        PublicationInsert::CountLimit => Some(PublicationRefusal::Count),
        PublicationInsert::ByteLimit => Some(PublicationRefusal::Bytes),
    };
    if let Some(refusal) = refusal {
        *refusal_observed = Some(refusal);
        return Err(NGError::ResourceExhausted(
            "durable engineering publication count/bytes".into(),
        ));
    }
    fence.check()?;
    if revision != plan.revision {
        return Err(conflict(
            "engineering desired revision changed during validation",
        ));
    }
    Ok((publication, revision))
}

fn validate_request(request: &PublicationRequest) -> NGResult<()> {
    let channel = &request.channel;
    let (protocol, report) = match &request.acquisition {
        PublicationAcquisition::Mms { mapping, contract } => {
            contract.validate()?;
            ("mms", !mapping.reports.is_empty())
        }
        PublicationAcquisition::Goose { mapping } => {
            if mapping.sources.is_empty() || mapping.points.is_empty() {
                return Err(invalid(
                    "GOOSE publication requires complete source/point intent",
                ));
            }
            ("goose", true)
        }
    };
    if channel.name.is_empty()
        || channel.name.len() > 256
        || channel.name.chars().any(char::is_control)
        || channel.driver_id <= 0
        || report && channel.period.is_some()
        || !report && channel.period.is_none_or(|period| period == 0)
    {
        return Err(invalid(
            "engineering channel name, driver or acquisition period is invalid",
        ));
    }
    if matches!(request.target,PublicationTarget::Replace {channel_id,..} if channel_id<=0) {
        return Err(invalid("engineering channel identity must be positive"));
    }
    let config = channel
        .connection_config
        .as_object()
        .ok_or_else(|| invalid("engineering connection configuration must be an object"))?;
    if config.get("protocol").and_then(Value::as_str) != Some(protocol) {
        return Err(invalid(
            "connection protocol contradicts complete publication acquisition",
        ));
    }
    let (allowed, required): (&[&str], &[&str]) = match &request.acquisition {
        PublicationAcquisition::Mms { .. } => (
            &["protocol", "transport", "association", "limits"],
            &["transport", "association"],
        ),
        PublicationAcquisition::Goose { .. } => (
            &[
                "protocol",
                "capture",
                "limits",
                "initializationTimeoutMs",
                "shutdownTimeoutMs",
                "healthIntervalMs",
            ],
            &[
                "capture",
                "limits",
                "initializationTimeoutMs",
                "shutdownTimeoutMs",
                "healthIntervalMs",
            ],
        ),
    };
    if config.keys().any(|key| !allowed.contains(&key.as_str()))
        || required.iter().any(|key| !config.contains_key(*key))
    {
        return Err(invalid(
            "engineering connection policy has missing or foreign protocol fields/source overrides",
        ));
    }
    Ok(())
}

type IdentityPlan = (
    Vec<Option<i32>>,
    Vec<Option<i32>>,
    Vec<RemovedEngineeringEntity>,
);
fn identities(
    prior: Option<&ChannelTopology>,
    mapping: &PublicationMapping,
) -> NGResult<IdentityPlan> {
    let mut devices = BTreeMap::new();
    if let Some(prior) = prior {
        for (device, points, _) in &prior.devices {
            if let Some(domain) = device
                .driver_config
                .as_ref()
                .and_then(|config| config["logicalDevice"].as_str())
            {
                if devices.insert(domain, (device, points)).is_some() {
                    return Err(invalid("existing engineering device domain is ambiguous"));
                }
            }
        }
    }
    let device_ids = mapping
        .devices
        .iter()
        .map(|device| devices.get(device.domain.as_str()).map(|(row, _)| row.id))
        .collect::<Vec<_>>();
    let mut point_ids = Vec::with_capacity(mapping.points.len());
    for point in &mapping.points {
        let device = mapping
            .devices
            .get(point.device_index)
            .ok_or_else(|| invalid("mapping device ordinal is absent"))?;
        point_ids.push(
            devices
                .get(device.domain.as_str())
                .and_then(|(_, points)| points.iter().find(|row| row.key == point.key))
                .map(|row| row.id),
        );
    }
    let kept_devices = device_ids
        .iter()
        .flatten()
        .copied()
        .collect::<BTreeSet<_>>();
    let kept_points = point_ids.iter().flatten().copied().collect::<BTreeSet<_>>();
    let mut removed = Vec::new();
    if let Some(prior) = prior {
        for (device, points, actions) in &prior.devices {
            for point in points {
                if !kept_points.contains(&point.id) {
                    removed.push(RemovedEngineeringEntity {
                        kind: "point".into(),
                        id: point.id,
                        name: point.name.clone(),
                    });
                }
            }
            for action in actions {
                removed.push(RemovedEngineeringEntity {
                    kind: "action".into(),
                    id: action.id,
                    name: action.name.clone(),
                });
            }
            if !kept_devices.contains(&device.id) {
                removed.push(RemovedEngineeringEntity {
                    kind: "device".into(),
                    id: device.id,
                    name: device.device_name.clone(),
                });
            }
        }
    }
    Ok((device_ids, point_ids, removed))
}

#[derive(Serialize)]
struct PreviewEvidence<'a> {
    version: u8,
    request: &'a PublicationRequest,
    mapping: &'a PublicationMapping,
    prior: Option<&'a ChannelTopology>,
    artifact: &'a DriverArtifactIdentity,
}
struct HashWriter {
    hash: Sha256,
    remaining: usize,
}
impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| IoError::other("engineering preview hash exceeds its byte budget"))?;
        self.hash.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

struct PublicationPlan {
    channel: i32,
    devices: Vec<i32>,
    points: Vec<i32>,
    digest: [u8; 32],
    revision: u64,
}
struct Publish {
    input: PublicationWrite,
    plan: PublicationPlan,
    fence: PublicationCommitFence,
}
enum Published {
    Committed(EngineeringPublicationRecord),
    Refused(PublicationRefusal),
}

fn validate_review(snapshot: &StoredSnapshot, input: &PublicationWrite) -> NGResult<()> {
    if snapshot.identity != input.identity
        || preview_digest(
            &input.request,
            &input.mapping.page,
            snapshot.topology.as_ref(),
            &snapshot.identity,
            input.settings.max_mapping_bytes,
        )? != input.preview_digest
    {
        return Err(conflict(
            "engineering preview is stale in the writer transaction",
        ));
    }
    Ok(())
}

#[async_trait]
impl WriteCommand for Publish {
    type Output = Published;
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<Published> {
        self.fence.check()?;
        let tx = db.begin().await.map_err(StorageError::database)?;
        let mut refusal = None;
        let result = commit_in(&tx, &self.input, &self.plan, &self.fence, &mut refusal).await;
        match commit.conclude(tx, result).await {
            Ok((row, _)) => Ok(Published::Committed(row)),
            Err(error) => match refusal {
                Some(cause) if error.unconfirmed_write().is_none() => Ok(Published::Refused(cause)),
                _ => Err(error),
            },
        }
    }
}

impl PublicationWrite {
    fn device_row(&self, index: usize, id: i32, channel_id: i32) -> NGResult<Model> {
        let model = self.mapping.page.device_model(index, id, channel_id)?;
        Ok(Model {
            id: model.id,
            channel_id: model.channel_id,
            device_name: model.device_name,
            device_type: model.device_type,
            status: Status::from(model.status).into(),
            driver_config: model.driver_config,
        })
    }
    fn point_row(&self, index: usize, id: i32, devices: &[i32]) -> NGResult<PointModel> {
        let mapped = self
            .mapping
            .page
            .points
            .get(index)
            .ok_or_else(|| invalid("engineering point ordinal is absent"))?;
        let device_id = *devices
            .get(mapped.device_index)
            .ok_or_else(|| invalid("compiled point device ordinal is absent"))?;
        Ok(PointModel {
            id,
            device_id,
            name: mapped.name.clone(),
            key: mapped.key.clone(),
            r#type: mapped.r#type.into(),
            data_type: mapped.data_type.into(),
            access_mode: mapped.access_mode.into(),
            unit: mapped.unit.clone(),
            min_value: None,
            max_value: None,
            transform_data_type: None,
            transform_scale: None,
            transform_offset: None,
            transform_negate: false,
            driver_config: mapped.driver_config.clone(),
        })
    }
    fn project(
        &self,
        channel_id: i32,
        devices: &[i32],
        points: &[i32],
    ) -> NGResult<ChannelTopology> {
        let mut members = devices
            .iter()
            .copied()
            .enumerate()
            .map(|(index, id)| {
                self.device_row(index, id, channel_id)
                    .map(|row| (row, Vec::new(), Vec::new()))
            })
            .collect::<NGResult<Vec<_>>>()?;
        for (index, id) in points.iter().copied().enumerate() {
            let row = self.point_row(index, id, devices)?;
            let ordinal = self.mapping.page.points[index].device_index;
            members
                .get_mut(ordinal)
                .ok_or_else(|| invalid("engineering device ordinal is absent"))?
                .1
                .push(row);
        }
        for (_, rows, _) in &mut members {
            rows.sort_unstable_by_key(|row| row.id);
        }
        members.sort_unstable_by_key(|item| item.0.id);
        Ok(ChannelTopology {
            channel: self.channel_row(channel_id, points)?,
            devices: members,
        })
    }

    /// Serialize the private row immediately before the original writer stages it.
    fn channel_row(&self, id: i32, point_ids: &[i32]) -> NGResult<ChannelModel> {
        let ready = &self.request.channel;
        let (collection_type, driver_config) = self
            .mapping
            .page
            .driver_config(&ready.connection_config, point_ids)?;
        Ok(ChannelModel {
            id,
            driver_id: ready.driver_id,
            name: ready.name.clone(),
            collection_type: collection_type.into(),
            period: ready.period,
            report_type: ready.report_type.into(),
            status: ready.status.into(),
            connection_policy: serde_json::to_value(&ready.connection_policy)?,
            driver_config,
        })
    }
}

fn preview_digest(
    request: &PublicationRequest,
    mapping: &PublicationMapping,
    prior: Option<&ChannelTopology>,
    identity: &DriverArtifactIdentity,
    maximum: usize,
) -> NGResult<AssetDigest> {
    let mut writer = HashWriter {
        hash: Sha256::new(),
        remaining: maximum,
    };
    writer
        .hash
        .update(b"ng-gateway-iec61850-engineering-publication\0");
    serde_json::to_writer(
        &mut writer,
        &PreviewEvidence {
            version: 1,
            request,
            mapping,
            prior,
            artifact: identity,
        },
    )
    .map_err(|error| NGError::ResourceExhausted(error.to_string()))?;
    Ok(AssetDigest::from(<[u8; 32]>::from(writer.hash.finalize())))
}
fn invalid(message: &str) -> NGError {
    NGError::ConfigurationError(message.into())
}
fn conflict(message: &str) -> NGError {
    NGError::ConfigurationConflict(message.into())
}

/// Every source/namespace/supporting immutable original remains owned by the exact published revision.
fn publication_dependencies(mapping: &PublicationMapping) -> Vec<AssetDigest> {
    match &mapping.acquisition {
        CompiledAcquisition::Mms { .. } => Vec::new(),
        CompiledAcquisition::Goose { sources, .. } => sources
            .iter()
            .flat_map(|source| source.dependencies.iter().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
    }
}
