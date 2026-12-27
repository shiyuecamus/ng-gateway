//! Establish IEC provenance and persistent references in the common commissioning transaction.

use super::{
    assets, EngineeringPublicationStore, PublicationInsert, PublicationSql, SqlitePublicationStore,
};
use crate::{
    channel_configuration::ChannelConfigurationRepository, configuration_change::ChannelTopology,
    persistence::driver::Entity,
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::{
        commissioning::{iec61850::Project, publication::ReviewDigest},
        configuration::ConfigurationView,
        driver::DriverArtifactIdentity,
        engineering::AssetSource,
        engineering_publication::{
            CompiledAcquisition, EngineeringPublicationRecord, PublicationAcquisition,
            PublicationMapping, PublicationRequest, PublicationTarget, RemovedEngineeringEntity,
        },
    },
    error::{storage::StorageError, NGError, NGResult},
    ports::engineering_publication::{
        PublicationMeter, PublicationRefusal, PublicationReview, PublicationSnapshot,
    },
    settings::EngineeringSettings,
};
use ng_gateway_models::commissioning::binding::Iec61850;
use ng_gateway_sdk::engineering::{declarations::DocumentRole, AssetDigest};
use sea_orm::{raw_sql, ConnectionTrait, DatabaseTransaction, EntityTrait, TransactionTrait};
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
            binding: crate::writer::fingerprint::bounded_json(
                &(mapping, request.acquisition.contract()),
                maximum,
            )?
            .0,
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
}

async fn check_names<C: ConnectionTrait>(
    db: &C,
    request: &PublicationRequest,
    mapping: &PublicationMapping,
) -> NGResult<()> {
    let retained = match request.target {
        PublicationTarget::Create => None,
        PublicationTarget::Extend { channel_id, .. } => Some(channel_id),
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
        PublicationTarget::Extend {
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

/// The caller owns all topology work, revision allocation and rollback. No second writer can
/// publish a partial IEC tree. Recheck the exact proposal and its durable originals before insert.
pub(crate) async fn record(
    tx: &DatabaseTransaction,
    project: &Project,
    evidence: &EngineeringPublicationRecord,
    meter: &PublicationMeter,
) -> NGResult<()> {
    let source = project.stored.reference;
    let worksheet = source.source_id.to_string();
    let proposal = project.stored.request.as_str();
    let binding = source.binding.to_vec();
    let intent = source.intent.to_vec();
    let owner=tx.query_one_raw(raw_sql!(Sqlite,r#"
        SELECT 1 FROM commissioning_iec61850
         WHERE source_id={worksheet} AND proposal={proposal} AND binding={binding} AND intent={intent}
    "#)).await.map_err(StorageError::database)?;
    if owner.is_none() || assets::get(tx, source.asset).await?.is_none() {
        return Err(conflict("engineering proposal or original changed"));
    }
    // The merged rows already exist in this transaction, including on first installation.
    let mapping = &project.mapping.page;
    let names = (0..mapping.devices.len())
        .map(|index| mapping.device_name(index))
        .collect::<NGResult<Vec<_>>>()?;
    PublicationSql::check_device_names(tx, &names, Some(evidence.channel_id)).await?;
    let dependencies = publication_dependencies(&project.mapping.page);
    let outcome = PublicationSql::insert(
        tx,
        evidence,
        source.source_id,
        project.request.acquisition.contract(),
        &dependencies,
        &meter.limits,
    )
    .await?;
    charged(outcome, meter)
}

fn charged(outcome: PublicationInsert, meter: &PublicationMeter) -> NGResult<()> {
    let refusal = match outcome {
        PublicationInsert::Inserted => return Ok(()),
        PublicationInsert::CountLimit => PublicationRefusal::Count,
        PublicationInsert::ByteLimit => PublicationRefusal::Bytes,
    };
    meter.refuse(refusal);
    Err(NGError::ResourceExhausted(
        "engineering publication count or bytes".into(),
    ))
}

/// Assign the old engineering originals to the new desired revision, with a
/// fresh preview fingerprint and a fresh publisher under the same write fence.
pub(crate) struct RestorePublication {
    pub channel: i32,
    pub previous: i64,
    pub selected: i64,
    pub revision: i64,
    pub digest: ReviewDigest,
    pub owner: i32,
}

pub(crate) async fn restore(
    tx: &DatabaseTransaction,
    input: RestorePublication,
    meter: &PublicationMeter,
) -> NGResult<()> {
    let RestorePublication {
        channel,
        previous,
        selected,
        revision,
        digest,
        owner,
    } = input;
    let original = tx
        .query_one_raw(super::statement(
            "SELECT source_digest,worksheet_id,contract_json FROM engineering_publication
         WHERE channel_id=? AND desired_revision=?",
            vec![channel.into(), selected.into()],
        ))
        .await
        .map_err(StorageError::database)?
        .ok_or_else(|| conflict("historical engineering publication disappeared"))?;
    let worksheet = original
        .try_get::<String>("", "worksheet_id")
        .map_err(StorageError::database)?
        .parse()
        .map_err(|_| invalid("invalid historical worksheet identifier"))?;
    let contract = original
        .try_get::<String>("", "contract_json")
        .map_err(StorageError::database)?;
    let contract = serde_json::from_str::<
        Option<ng_gateway_sdk::engineering::declarations::IedContract>,
    >(&contract)?;
    let source_digest = original
        .try_get::<String>("", "source_digest")
        .map_err(StorageError::database)?
        .parse()
        .map_err(|_| invalid("invalid historical engineering source"))?;
    let mut dependencies = Vec::new();
    for row in tx.query_all_raw(super::statement(
         "SELECT d.digest,a.source_json=d.source_json AS matches FROM engineering_publication_dependency d
          JOIN engineering_asset a ON a.digest=d.digest WHERE d.channel_id=? AND d.desired_revision=? ORDER BY d.digest",
         vec![channel.into(),selected.into()])).await.map_err(StorageError::database)?{
        if !row.try_get::<bool>("","matches").map_err(StorageError::database)?{
            return Err(conflict("source of an engineering dependency changed"));
        }
        let value=row.try_get::<String>("","digest").map_err(StorageError::database)?;
        dependencies.push(value.parse().map_err(|_|invalid("invalid engineering dependency"))?);
    }
    let record = EngineeringPublicationRecord {
        channel_id: channel,
        desired_revision: revision.to_string(),
        base_revision: Some(previous.to_string()),
        source_digest,
        preview_digest: digest,
        published_by: format!("user:{owner}"),
        created_at: chrono::Utc::now(),
    };
    let outcome = PublicationSql::insert(
        tx,
        &record,
        worksheet,
        contract.as_ref(),
        &dependencies,
        &meter.limits,
    )
    .await?;
    charged(outcome, meter)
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
    if matches!(request.target,PublicationTarget::Extend {channel_id,..} if channel_id<=0) {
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
    let mut points = BTreeMap::<(i32, String), Option<i32>>::new();
    if let Some(prior) = prior {
        for (device, existing, _) in &prior.devices {
            let domain = device
                .driver_config
                .as_ref()
                .and_then(|c| c["logicalDevice"].as_str())
                .ok_or_else(|| invalid("existing logical device is absent"))?;
            if devices.insert(domain, device.id).is_some() {
                return Err(invalid("existing logical device domain is ambiguous"));
            }
            for point in existing {
                let coordinate = Iec61850::try_from(&point.driver_config)
                    .and_then(Iec61850::coordinate)
                    .map_err(|_| invalid("invalid retained IEC coordinate"))?;
                points
                    .entry((device.id, coordinate))
                    .and_modify(|id| *id = None)
                    .or_insert(Some(point.id));
            }
        }
    }
    let device_ids = mapping
        .devices
        .iter()
        .map(|device| devices.get(device.domain.as_str()).copied())
        .collect::<Vec<_>>();
    let mut point_ids = Vec::with_capacity(mapping.points.len());
    for point in &mapping.points {
        let owner = device_ids
            .get(point.device_index)
            .ok_or_else(|| invalid("mapping device ordinal is absent"))?;
        let coordinate = Iec61850::try_from(&point.driver_config)
            .and_then(Iec61850::coordinate)
            .map_err(|_| invalid("invalid projected IEC coordinate"))?;
        point_ids.push(owner.and_then(|id| points.get(&(id, coordinate)).copied().flatten()));
    }
    // Omissions never request deletion. The common selection editor owns explicit retirements.
    Ok((device_ids, point_ids, Vec::new()))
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

fn preview_digest(
    request: &PublicationRequest,
    mapping: &PublicationMapping,
    prior: Option<&ChannelTopology>,
    identity: &DriverArtifactIdentity,
    maximum: usize,
) -> NGResult<ReviewDigest> {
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
    Ok(ReviewDigest(writer.hash.finalize().into()))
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
