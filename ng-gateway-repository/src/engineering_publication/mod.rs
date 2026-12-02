//! Snapshot admission and source/revision evidence in the caller's transaction.

use crate::{
    channel_configuration::{ChannelConfigurationRepository, ConfigurationError},
    configuration_change::{load_channels, ChannelTopology},
    persistence::{channel, channel_configuration, device},
};
use async_trait::async_trait;
use chrono::Utc;
use ng_gateway_domain::{
    authentication::AuthenticatedPrincipal,
    domain::{
        configuration::ConfigurationRevision,
        control::ControlCapacity,
        driver::DriverArtifactIdentity,
        engineering_publication::{
            EngineeringPublicationRecord, IedContractRecord, PublicationMapping, PublicationRequest,
        },
        ied_contract::{CapturedContract, CapturedDeclarations},
    },
    error::{engineering::EngineeringError, storage::StorageError, NGError, NGResult},
    ports::engineering_publication::{
        EngineeringPublicationReader, PublicationRuntime, PublicationSnapshot,
    },
    settings::{EngineeringPublicationQuotaLimits, EngineeringSettings},
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use ng_gateway_sdk::engineering::{
    declarations::{IedContract, MAX_CONTRACT_BYTES},
    AssetDigest,
};
use sea_orm::{
    sea_query::{Expr, ExprTrait, Query, SelectStatement},
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction,
    DeriveIden, EntityName, EntityTrait, QueryFilter, QueryResult, QuerySelect, QueryTrait,
    Statement,
};
use std::collections::BTreeSet;

/// The receiving domain and immutable proposal already admitted by the Core worker.
pub struct PublicationWrite<'a> {
    /// Canonical publication request.
    pub request: &'a PublicationRequest,
    /// Compiled host mapping reviewed before publication.
    pub mapping: &'a PublicationMapping,
    /// Exact loaded artifact checked before handing off the proposal.
    pub identity: &'a DriverArtifactIdentity,
    /// Digest compared against the writer snapshot.
    pub preview_digest: AssetDigest,
    /// Snapshot and materialization limits captured during review.
    pub settings: &'a EngineeringSettings,
    /// Original request serialization retained for audit.
    pub request_json: &'a str,
    /// Authorized actor text persisted in the publication.
    pub published_by: &'a str,
    /// Current session and revision witness to revalidate under the writer.
    pub authorization: Option<&'a (AuthenticatedPrincipal, i64)>,
    /// Original channels against which the writer fences physical control.
    pub old_channels: &'a BTreeSet<i32>,
    /// Original durable count and byte admission.
    pub publication_limits: &'a EngineeringPublicationQuotaLimits,
    /// Original control and audit quota.
    pub control_capacity: &'a ControlCapacity,
    /// Original request domain for writer arguments and typed error causes.
    pub receiving: &'a Shared<DataLease>,
}

/// Publication review and the complete single database writer use case.
#[async_trait]
pub trait EngineeringPublicationStore: EngineeringPublicationReader {
    /// Read current evidence under one short transaction, then release it for compilation.
    async fn preview(
        &self,
        request: &PublicationRequest,
        settings: &EngineeringSettings,
        driver: &(dyn Fn(i32) -> NGResult<DriverArtifactIdentity> + Sync),
    ) -> NGResult<Box<dyn PublicationSnapshot>>;

    /// Check the mapped device names before handing a proposal to the original writer.
    async fn check_device_names(
        &self,
        request: &PublicationRequest,
        mapping: &PublicationMapping,
    ) -> NGResult<()>;

    /// Advance configuration, authority, immutable evidence and durable charge together.
    async fn commit(
        &self,
        input: PublicationWrite<'_>,
        runtime: &mut dyn PublicationRuntime,
    ) -> NGResult<EngineeringPublicationRecord>;
}

/// Columns retained by the current-publication projection.
#[derive(Copy, Clone, DeriveIden)]
enum PublicationColumn {
    #[sea_orm(iden = "engineering_publication")]
    Table,
    ChannelId,
    DesiredRevision,
    BaseRevision,
    SourceDigest,
    PreviewDigest,
    PublishedBy,
    CreatedAt,
}

/// Join current desired revisions before materializing any publication metadata.
fn current_publications() -> SelectStatement {
    let mut select = Query::select();
    select
        .columns(
            [
                PublicationColumn::ChannelId,
                PublicationColumn::DesiredRevision,
                PublicationColumn::BaseRevision,
                PublicationColumn::SourceDigest,
                PublicationColumn::PreviewDigest,
                PublicationColumn::PublishedBy,
                PublicationColumn::CreatedAt,
            ]
            .map(|column| (PublicationColumn::Table, column)),
        )
        .from(PublicationColumn::Table)
        .inner_join(
            channel_configuration::Entity.table_ref(),
            Expr::col((PublicationColumn::Table, PublicationColumn::ChannelId))
                .equals((
                    channel_configuration::Entity,
                    channel_configuration::Column::ChannelId,
                ))
                .and(
                    Expr::col((PublicationColumn::Table, PublicationColumn::DesiredRevision))
                        .equals((
                            channel_configuration::Entity,
                            channel_configuration::Column::DesiredRevision,
                        )),
                ),
        );
    select
}

/// Admission precedes materialization; every mutation uses the coordinator's connection.
struct PublicationSql;

/// Result of the original atomic durable publication admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "the publication caller must account for durable admission before committing"]
enum PublicationInsert {
    /// The record and its charge were staged in the caller's transaction.
    Inserted,
    /// Retained record count leaves no room for another revision.
    CountLimit,
    /// The new revision cannot fit the remaining logical byte allowance.
    ByteLimit,
}

impl PublicationSql {
    /// Lock one exact desired revision only inside the caller's short transaction.
    /// Network IO and file hashing must occur after that transaction has been released.
    async fn capture_declarations(
        transaction: &DatabaseTransaction,
        channel_id: i32,
        revision: ConfigurationRevision,
        maximum_bytes: usize,
    ) -> NGResult<CapturedDeclarations> {
        let result = channel_configuration::Entity::update_many()
            // A matching self-assignment acquires SQLite's writer lock without advancing the revision.
            .col_expr(
                channel_configuration::Column::DesiredRevision,
                Expr::col(channel_configuration::Column::DesiredRevision),
            )
            .filter(channel_configuration::Column::ChannelId.eq(channel_id))
            .filter(channel_configuration::Column::DesiredRevision.eq(i64::from(revision)))
            .exec(transaction)
            .await
            .map_err(StorageError::database)?;
        if result.rows_affected != 1 {
            let actual = ChannelConfigurationRepository::get(transaction, channel_id)
                .await
                .map_err(|error| match error {
                    ConfigurationError::Database(source) => StorageError::database(source).into(),
                    other => NGError::ConfigurationError(other.to_string()),
                })?
                .ok_or(ng_gateway_domain::error::engineering::EngineeringError::NotFound)?;
            return Err(NGError::ConfigurationConflict(format!("capture channel {channel_id} desired revision changed: expected {revision}, actual {}", actual.desired_revision_value().map_err(StorageError::database)?)));
        }
        let declarations = match contract_in(
            transaction,
            channel_id,
            maximum_bytes.min(MAX_CONTRACT_BYTES),
        )
        .await?
        {
            None => CapturedDeclarations::Unrecorded {},
            Some(record) => CapturedDeclarations::Published {
                snapshot: Box::new(CapturedContract {
                    publication: record.publication,
                    contract: record.contract,
                }),
            },
        };
        declarations.validate(channel_id, revision)?;
        Ok(declarations)
    }

    /// Check counts and retained text bytes before reading an existing candidate topology.
    async fn snapshot<C: ConnectionTrait>(
        db: &C,
        channel_id: i32,
        maximum_rows: usize,
        maximum_bytes: usize,
    ) -> NGResult<ChannelTopology> {
        let row = db.query_one_raw(statement(
            "SELECT COUNT(*) AS count, COALESCE(SUM(bytes),0) AS bytes FROM (SELECT length(CAST(name AS BLOB))+length(CAST(connection_policy AS BLOB))+length(CAST(driver_config AS BLOB))+512 AS bytes FROM channel WHERE id=? UNION ALL SELECT length(CAST(device_name AS BLOB))+length(CAST(device_type AS BLOB))+COALESCE(length(CAST(driver_config AS BLOB)),0)+512 FROM device WHERE channel_id=? UNION ALL SELECT length(CAST(p.name AS BLOB))+length(CAST(p.key AS BLOB))+COALESCE(length(CAST(p.unit AS BLOB)),0)+length(CAST(p.driver_config AS BLOB))+1024 FROM point p JOIN device d ON p.device_id=d.id WHERE d.channel_id=? UNION ALL SELECT length(CAST(a.name AS BLOB))+length(CAST(a.command AS BLOB))+length(CAST(a.inputs AS BLOB))+512 FROM action a JOIN device d ON a.device_id=d.id WHERE d.channel_id=?)",
            vec![channel_id.into();4],
        )).await.map_err(StorageError::database)?.ok_or_else(|| invalid("snapshot accounting returned no row"))?;
        let count: i64 = row.try_get("", "count").map_err(StorageError::database)?;
        let bytes: i64 = row.try_get("", "bytes").map_err(StorageError::database)?;
        if usize::try_from(count)
            .ok()
            .is_none_or(|count| count > maximum_rows)
            || usize::try_from(bytes)
                .ok()
                .is_none_or(|bytes| bytes > maximum_bytes)
        {
            return Err(NGError::ResourceExhausted(
                "existing engineering topology exceeds snapshot admission".into(),
            ));
        }
        let mut channels = load_channels(db, &BTreeSet::from([channel_id])).await?;
        let mut topology = channels
            .pop()
            .ok_or_else(|| invalid("engineering channel is absent"))?;
        topology.devices.sort_by_key(|(device, _, _)| device.id);
        for (_, points, actions) in &mut topology.devices {
            points.sort_by_key(|point| point.id);
            actions.sort_by_key(|action| action.id);
        }
        Ok(topology)
    }

    /// Avoid ambiguous channel path identities; creation and replacement both use this check.
    async fn check_name<C: ConnectionTrait>(
        db: &C,
        name: &str,
        retained_id: Option<i32>,
    ) -> NGResult<()> {
        let existing = channel::Entity::find()
            .select_only()
            .column(channel::Column::Id)
            .filter(channel::Column::Name.eq(name))
            .apply_if(retained_id, |select, id| {
                select.filter(channel::Column::Id.ne(id))
            })
            .into_tuple::<i32>()
            .one(db)
            .await
            .map_err(StorageError::database)?;
        if existing.is_some() {
            return Err(NGError::ConfigurationConflict(
                "engineering channel name is already in use".into(),
            ));
        }
        Ok(())
    }

    /// Publications share the runtime's global business-device name index.
    async fn check_device_names<C: ConnectionTrait>(
        db: &C,
        names: &[&str],
        retained_channel: Option<i32>,
    ) -> NGResult<()> {
        for chunk in names.chunks(512) {
            let existing = device::Entity::find()
                .select_only()
                .column(device::Column::DeviceName)
                .apply_if(retained_channel, |select, id| {
                    select.filter(device::Column::ChannelId.ne(id))
                })
                .filter(device::Column::DeviceName.is_in(chunk.iter().copied()))
                .into_tuple::<String>()
                .one(db)
                .await
                .map_err(StorageError::database)?;
            if let Some(name) = existing {
                return Err(NGError::ConfigurationConflict(format!(
                    "engineering device name '{name}' belongs to another channel"
                )));
            }
        }
        Ok(())
    }

    /// Reserve bounded durable evidence and insert it with the desired revision atomically.
    async fn insert(
        db: &DatabaseTransaction,
        record: &EngineeringPublicationRecord,
        request_json: &str,
        contract: Option<&IedContract>,
        dependencies: &[AssetDigest],
        limits: &EngineeringPublicationQuotaLimits,
    ) -> NGResult<PublicationInsert> {
        if let Some(contract) = contract {
            contract.validate()?;
        }
        let contract_json = serde_json::to_string(&contract)?;
        let charged = i64::try_from(
            request_json
                .len()
                .checked_add(contract_json.len())
                .and_then(|bytes| {
                    bytes.checked_add(
                        contract
                            .map_or(0, |contract| contract.documents.len())
                            .saturating_mul(512),
                    )
                })
                .and_then(|bytes| bytes.checked_add(dependencies.len().checked_mul(4096 + 256)?))
                .and_then(|bytes| bytes.checked_add(record.published_by.len()))
                .and_then(|bytes| bytes.checked_add(512))
                .ok_or_else(|| invalid("publication byte charge overflow"))?,
        )
        .map_err(|_| invalid("publication byte charge overflow"))?;
        let maximum = i64::try_from(limits.max_publication_bytes)
            .map_err(|_| invalid("publication budget overflow"))?;
        let result = db.execute_raw(statement(
            "UPDATE engineering_publication_capacity SET used_count=used_count+1,used_bytes=used_bytes+? WHERE singleton=1 AND used_count<? AND used_bytes<=?-?",
            vec![charged.into(),i64::try_from(limits.max_publications)?.into(),maximum.into(),charged.into()],
        )).await.map_err(StorageError::database)?;
        if result.rows_affected() != 1 {
            // The transaction still holds the original write boundary.
            let (count, bytes) = usage_in(db).await?;
            if count >= limits.max_publications as u64 {
                return Ok(PublicationInsert::CountLimit);
            }
            if bytes.saturating_add(u64::try_from(charged)?) > limits.max_publication_bytes {
                return Ok(PublicationInsert::ByteLimit);
            }
            return Err(EngineeringError::Integrity(
                "engineering publication capacity predicate did not charge",
            )
            .into());
        }
        db.execute_raw(statement(
            "INSERT INTO engineering_publication(channel_id,desired_revision,base_revision,source_digest,preview_digest,published_by,request_json,contract_json,charged_bytes,created_at) VALUES(?,?,?,?,?,?,?,?,?,?)",
            vec![record.channel_id.into(), i64::from(record.desired_revision.parse::<ConfigurationRevision>()?).into(),record.base_revision.as_deref().map(str::parse::<ConfigurationRevision>).transpose()?.map(i64::from).into(),record.source_digest.to_string().into(),record.preview_digest.to_string().into(),record.published_by.clone().into(),request_json.into(),contract_json.into(),charged.into(),record.created_at.into()],
        )).await.map_err(StorageError::database)?;
        for document in contract
            .into_iter()
            .flat_map(|contract| &contract.documents)
        {
            db.execute_raw(statement(
                "INSERT INTO engineering_publication_document(channel_id,desired_revision,digest) VALUES(?,?,?)",
                vec![record.channel_id.into(), i64::from(record.desired_revision.parse::<ConfigurationRevision>()?).into(), document.digest.to_string().into()],
            )).await.map_err(StorageError::database)?;
        }
        for digest in dependencies {
            let inserted=db.execute_raw(statement("INSERT INTO engineering_publication_dependency(channel_id,desired_revision,digest,source_json) SELECT ?,?,digest,source_json FROM engineering_asset WHERE digest=?",
                vec![record.channel_id.into(),i64::from(record.desired_revision.parse::<ConfigurationRevision>()?).into(),digest.to_string().into()])).await.map_err(StorageError::database)?;
            if inserted.rows_affected() != 1 {
                return Err(invalid("immutable publication dependency is absent"));
            }
        }
        Ok(PublicationInsert::Inserted)
    }
}

/// The installed pool used for bounded views; writer queries retain their transaction.
pub(crate) struct SqlitePublicationStore {
    db: DatabaseConnection,
}

impl SqlitePublicationStore {
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

#[async_trait]
impl EngineeringPublicationReader for SqlitePublicationStore {
    async fn usage(&self) -> NGResult<(u64, u64)> {
        usage_in(&self.db).await
    }

    async fn current_contract(
        &self,
        channel_id: i32,
        maximum_bytes: usize,
    ) -> NGResult<Option<IedContractRecord>> {
        contract_in(&self.db, channel_id, maximum_bytes).await
    }

    /// Read current provenance without materializing historical request bodies.
    async fn current(&self, channel_id: i32) -> NGResult<Option<EngineeringPublicationRecord>> {
        let mut select = current_publications();
        select.and_where(
            Expr::col((PublicationColumn::Table, PublicationColumn::ChannelId)).eq(channel_id),
        );
        self.db
            .query_one(&select)
            .await
            .map_err(StorageError::database)?
            .as_ref()
            .map(record)
            .transpose()
    }

    /// Read a bounded, deduplicated page of immutable originals for one published revision.
    async fn activation_originals_page(
        &self,
        channel_id: i32,
        revision: u64,
        after: Option<AssetDigest>,
    ) -> NGResult<Vec<AssetDigest>> {
        let revision = i64::try_from(revision)?;
        let after = after.map(|digest| digest.to_string()).unwrap_or_default();
        // Each branch binds the same channel, revision, and last verified digest.
        let rows = self
            .db
            .query_all_raw(statement(
                "SELECT digest FROM (\
                 SELECT source_digest AS digest FROM engineering_publication \
                 WHERE channel_id=?1 AND desired_revision=?2 AND source_digest>?3 \
                 UNION SELECT digest FROM engineering_publication_document \
                 WHERE channel_id=?1 AND desired_revision=?2 AND digest>?3 \
                 UNION SELECT digest FROM engineering_publication_dependency \
                 WHERE channel_id=?1 AND desired_revision=?2 AND digest>?3) \
                 ORDER BY digest LIMIT 32",
                vec![channel_id.into(), revision.into(), after.into()],
            ))
            .await
            .map_err(StorageError::database)?;
        rows.iter()
            .map(|row| {
                row.try_get::<String>("", "digest")
                    .map_err(StorageError::database)?
                    .parse()
                    .map_err(|_| invalid("persisted publication original digest is invalid"))
            })
            .collect()
    }
}

/// Read the original singleton accounting row without materializing history.
async fn usage_in<C: ConnectionTrait>(db: &C) -> NGResult<(u64, u64)> {
    let row = db
        .query_one_raw(statement(
            "SELECT used_count,used_bytes FROM engineering_publication_capacity WHERE singleton=1",
            vec![],
        ))
        .await
        .map_err(StorageError::database)?
        .ok_or(EngineeringError::Integrity(
            "engineering publication capacity row is absent",
        ))?;
    Ok((
        u64::try_from(
            row.try_get::<i64>("", "used_count")
                .map_err(StorageError::database)?,
        )?,
        u64::try_from(
            row.try_get::<i64>("", "used_bytes")
                .map_err(StorageError::database)?,
        )?,
    ))
}

/// Bound detail projection never reads a historical mapping request or all channel contracts.
async fn contract_in<C: ConnectionTrait>(
    db: &C,
    channel_id: i32,
    maximum_bytes: usize,
) -> NGResult<Option<IedContractRecord>> {
    let row = db.query_one_raw(statement("SELECT p.channel_id,p.desired_revision,p.base_revision,p.source_digest,p.preview_digest,p.published_by,p.created_at,CASE WHEN length(CAST(p.contract_json AS BLOB))<=? THEN p.contract_json ELSE NULL END AS contract_json FROM engineering_publication p JOIN channel_configuration c ON p.channel_id=c.channel_id AND p.desired_revision=c.desired_revision WHERE p.channel_id=?", vec![i64::try_from(maximum_bytes).map_err(|_| invalid("IED projection byte bound overflow"))?.into(),channel_id.into()])).await.map_err(StorageError::database)?;
    row.as_ref()
        .map(|row| {
            let json = row
                .try_get::<Option<String>>("", "contract_json")
                .map_err(StorageError::database)?
                .ok_or_else(|| {
                    NGError::ResourceExhausted(
                        "current IED contract exceeds detail admission".into(),
                    )
                })?;
            let contract: Option<IedContract> = serde_json::from_str(&json)?;
            contract
                .map(|contract| {
                    contract.validate()?;
                    Ok(IedContractRecord {
                        publication: record(row)?,
                        contract,
                    })
                })
                .transpose()
        })
        .transpose()
        .map(Option::flatten)
}

fn record(row: &QueryResult) -> NGResult<EngineeringPublicationRecord> {
    let desired: i64 = row
        .try_get("", "desired_revision")
        .map_err(StorageError::database)?;
    let base: Option<i64> = row
        .try_get("", "base_revision")
        .map_err(StorageError::database)?;
    Ok(EngineeringPublicationRecord {
        channel_id: row
            .try_get("", "channel_id")
            .map_err(StorageError::database)?,
        desired_revision: desired.to_string(),
        base_revision: base.map(|revision| revision.to_string()),
        source_digest: row
            .try_get::<String>("", "source_digest")
            .map_err(StorageError::database)?
            .parse::<AssetDigest>()
            .map_err(|_| NGError::Error("persisted publication digest is invalid".into()))?,
        preview_digest: row
            .try_get::<String>("", "preview_digest")
            .map_err(StorageError::database)?
            .parse::<AssetDigest>()
            .map_err(|_| NGError::Error("persisted publication digest is invalid".into()))?,
        published_by: row
            .try_get("", "published_by")
            .map_err(StorageError::database)?,
        created_at: row
            .try_get::<chrono::DateTime<Utc>>("", "created_at")
            .map_err(StorageError::database)?,
    })
}

fn statement(sql: &str, values: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DatabaseBackend::Sqlite, sql, values)
}
fn invalid(message: &str) -> NGError {
    NGError::ConfigurationError(message.into())
}

mod assets;
mod capture;
mod configuration;

#[cfg(test)]
#[path = "../../tests/unit/publication_writer.rs"]
mod tests;
