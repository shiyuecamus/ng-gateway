//! Snapshot admission and source/revision evidence in the caller's transaction.

use crate::{
    channel_configuration::{ChannelConfigurationRepository, ConfigurationError},
    configuration_change::{load_channels, ChannelTopology},
    persistence::{
        channel::{Column as ChannelColumn, Entity},
        channel_configuration::{self, Column},
        device::{Column as DeviceColumn, Entity as DeviceEntity},
    },
    writer::SqliteWriter,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    domain::{
        driver::DriverArtifactIdentity,
        engineering_publication::{
            EngineeringPublicationRecord, IedContractRecord, PublicationMapping, PublicationRequest,
        },
        ied_contract::{CapturedContract, CapturedDeclarations},
    },
    error::{engineering::EngineeringError, storage::StorageError, NGError, NGResult},
    ports::engineering_publication::{EngineeringPublicationReader, PublicationSnapshot},
    settings::{EngineeringPublicationQuotaLimits, EngineeringSettings},
};
use ng_gateway_models::identity::ConfigurationRevision;
use ng_gateway_sdk::engineering::{
    declarations::{IedContract, MAX_CONTRACT_BYTES},
    AssetDigest,
};
use sea_orm::{
    raw_sql,
    sea_query::{Expr, ExprTrait, Query, SelectStatement},
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction,
    DeriveIden, EntityName, EntityTrait, QueryFilter, QueryResult, QuerySelect, QueryTrait,
    Statement, Value,
};
use std::{collections::BTreeSet, sync::Arc};
use uuid::Uuid;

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
                .equals((channel_configuration::Entity, Column::ChannelId))
                .and(
                    Expr::col((PublicationColumn::Table, PublicationColumn::DesiredRevision))
                        .equals((channel_configuration::Entity, Column::DesiredRevision)),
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
        // The first read fixes this transaction's SQLite snapshot. Final source
        // registration repeats the same comparison inside the actual writer.
        let actual = ChannelConfigurationRepository::get(transaction, channel_id)
            .await
            .map_err(|error| match error {
                ConfigurationError::Database(source) => {
                    NGError::from(StorageError::database(source))
                }
                other => NGError::ConfigurationError(other.to_string()),
            })?
            .ok_or(EngineeringError::NotFound("engineering asset"))?;
        if actual.desired_revision != i64::from(revision) {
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
        let existing = Entity::find()
            .select_only()
            .column(ChannelColumn::Id)
            .filter(ChannelColumn::Name.eq(name))
            .apply_if(retained_id, |select, id| {
                select.filter(ChannelColumn::Id.ne(id))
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
            let existing = DeviceEntity::find()
                .select_only()
                .column(DeviceColumn::DeviceName)
                .apply_if(retained_channel, |select, id| {
                    select.filter(DeviceColumn::ChannelId.ne(id))
                })
                .filter(DeviceColumn::DeviceName.is_in(chunk.iter().copied()))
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
        worksheet_id: Uuid,
        contract: Option<&IedContract>,
        dependencies: &[AssetDigest],
        limits: &EngineeringPublicationQuotaLimits,
    ) -> NGResult<PublicationInsert> {
        if let Some(contract) = contract {
            contract.validate()?;
        }
        // Publication limits include the complete logical record, even though
        // all referencing revisions use one physical worksheet. Reading byte
        // length from the indexed row does not materialize a second proposal.
        let worksheet = worksheet_id.to_string();
        let original = db
            .query_one_raw(raw_sql!(
                Sqlite,
                r#"
            SELECT octet_length(proposal) AS bytes
              FROM commissioning_iec61850 WHERE source_id={worksheet}
        "#
            ))
            .await
            .map_err(StorageError::database)?
            .ok_or(EngineeringError::Integrity("missing original worksheet"))?;
        let original = usize::try_from(
            original
                .try_get::<i64>("", "bytes")
                .map_err(StorageError::database)?,
        )?;
        let contract_json = serde_json::to_string(&contract)?;
        let charged = i64::try_from(
            original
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
        let count = i64::try_from(limits.max_publications)?;
        let result = db
            .execute_raw(raw_sql!(
                Sqlite,
                r#"
            UPDATE engineering_publication_capacity
               SET used_count=used_count+1,used_bytes=used_bytes+{charged}
             WHERE singleton=1 AND used_count<{count} AND used_bytes<={maximum}-{charged}
        "#
            ))
            .await
            .map_err(StorageError::database)?;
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
        let channel = record.channel_id;
        let desired = i64::from(
            record
                .desired_revision
                .parse::<ConfigurationRevision>()
                .map_err(|reason| NGError::ConfigurationError(reason.into()))?,
        );
        let base = record
            .base_revision
            .as_deref()
            .map(str::parse::<ConfigurationRevision>)
            .transpose()
            .map_err(|reason| NGError::ConfigurationError(reason.into()))?
            .map(i64::from);
        let digest = record.source_digest.to_string();
        let preview = record.preview_digest.to_string();
        let actor = record.published_by.as_str();
        let created = record.created_at;
        let inserted = db
            .execute_raw(raw_sql!(
                Sqlite,
                r#"
            INSERT INTO engineering_publication(
                channel_id,desired_revision,base_revision,source_digest,preview_digest,
                published_by,worksheet_id,contract_json,charged_bytes,created_at)
            VALUES ({channel},{desired},{base},{digest},{preview},
                    {actor},{worksheet},{contract_json},{charged},{created})
        "#
            ))
            .await
            .map_err(StorageError::database)?;
        if inserted.rows_affected() != 1 {
            return Err(
                EngineeringError::Integrity("engineering publication was not recorded").into(),
            );
        }
        for document in contract
            .into_iter()
            .flat_map(|contract| &contract.documents)
        {
            let digest = document.digest.to_string();
            let inserted = db
                .execute_raw(raw_sql!(
                    Sqlite,
                    r#"
                INSERT INTO engineering_publication_document(channel_id,desired_revision,digest)
                VALUES ({channel},{desired},{digest})
            "#
                ))
                .await
                .map_err(StorageError::database)?;
            if inserted.rows_affected() != 1 {
                return Err(
                    EngineeringError::Integrity("engineering document was not recorded").into(),
                );
            }
        }
        for digest in dependencies {
            let asset = digest.to_string();
            let inserted=db.execute_raw(raw_sql!(Sqlite,r#"
                INSERT INTO engineering_publication_dependency(channel_id,desired_revision,digest,source_json)
                SELECT {channel},{desired},digest,source_json FROM engineering_asset WHERE digest={asset}
            "#)).await.map_err(StorageError::database)?;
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
    writer: Arc<SqliteWriter>,
}

impl SqlitePublicationStore {
    pub(crate) fn new(db: DatabaseConnection, writer: Arc<SqliteWriter>) -> Self {
        Self { db, writer }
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
            .parse()
            .map_err(|_| NGError::Error("persisted publication digest is invalid".into()))?,
        published_by: row
            .try_get("", "published_by")
            .map_err(StorageError::database)?,
        created_at: row
            .try_get::<DateTime<Utc>>("", "created_at")
            .map_err(StorageError::database)?,
    })
}

fn statement(sql: &str, values: Vec<Value>) -> Statement {
    Statement::from_sql_and_values(DatabaseBackend::Sqlite, sql, values)
}
fn invalid(message: &str) -> NGError {
    NGError::ConfigurationError(message.into())
}

mod assets;
mod capture;
pub(crate) mod configuration;

#[cfg(test)]
#[path = "../../tests/unit/publication_writer.rs"]
mod tests;
