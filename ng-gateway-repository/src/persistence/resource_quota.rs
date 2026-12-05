//! Installed SQLite ownership for the gateway TOML quota journal.

use crate::writer::{SqliteWriter, WriteAdmission, WriteClass, WriteCommand, WriteCommit};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::resource_quota::{
        GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaChangePhase, QuotaPolicyWitness,
        QuotaWriterAvailability,
    },
    error::{storage::StorageError, NGError, NGResult},
    ports::quota_journal::{
        PreparedQuotaChange, QuotaIntent, QuotaIntentFamily, QuotaIntentOperation, QuotaJournal,
        QuotaJournalIntent, QuotaJournalRow, QuotaJournalStep, QuotaSelection,
    },
};
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, QueryResult,
    Statement, TransactionTrait, Value,
};
use serde::{
    de::{
        value::{Error as ValueError, StrDeserializer},
        IntoDeserializer as _,
    },
    Deserialize, Serialize,
};
use std::{mem, sync::Arc};
use uuid::Uuid;

/// Bound initial change history while preserving every unresolved intent and receipt.
const MAX_RECORDS: i64 = 4096;
const COLUMNS: &str = "operation_id, actor_id, phase, intent, applied_owner, applied_revision, created_at_ms, updated_at_ms";

/// The original flat journal document, including the default for legacy ExtensionStore rows.
#[derive(Deserialize, Serialize)]
struct StoredQuotaIntent<Intent> {
    #[serde(default)]
    resource: GlobalQuotaResource,
    #[serde(flatten)]
    intent: Intent,
}

struct EncodeIntent<'a>(&'a QuotaJournalIntent);

impl QuotaIntentOperation for EncodeIntent<'_> {
    type Output = NGResult<(String, Option<i64>)>;

    fn run<P: QuotaIntentFamily>(self) -> Self::Output {
        let intent = P::borrow(self.0)?;
        let record = StoredQuotaIntent {
            resource: P::RESOURCE,
            intent,
        };
        let encoded = serde_json::to_string(&record).map_err(|_| journal_invalid())?;
        let authorization_revision = (P::RESOURCE == GlobalQuotaResource::AuthorizationPolicy)
            .then(|| i64::try_from(intent.edit.expected_policy_revision.0))
            .transpose()?;
        Ok((encoded, authorization_revision))
    }
}

struct DecodeIntent<'a>(&'a str);

impl QuotaIntentOperation for DecodeIntent<'_> {
    type Output = NGResult<QuotaJournalIntent>;

    fn run<P: QuotaIntentFamily>(self) -> Self::Output {
        decode_intent::<P>(self.0).map(P::pack)
    }
}

fn decode_intent<P: GlobalQuotaPatch>(encoded: &str) -> NGResult<QuotaIntent<P>> {
    let stored: StoredQuotaIntent<QuotaIntent<P>> =
        serde_json::from_str(encoded).map_err(|_| journal_invalid())?;
    let intent = stored.intent;
    P::validate(&intent.previous).map_err(|_| journal_invalid())?;
    if stored.resource != P::RESOURCE
        || intent
            .edit
            .patch
            .desired(intent.previous)
            .map_err(|_| journal_invalid())?
            != intent.desired
    {
        return Err(journal_invalid());
    }
    Ok(intent)
}

pub(crate) struct SqliteQuotaJournal {
    db: DatabaseConnection,
    writer: Arc<SqliteWriter>,
}

impl SqliteQuotaJournal {
    pub(crate) fn new(db: DatabaseConnection, writer: Arc<SqliteWriter>) -> Self {
        Self { db, writer }
    }
}

#[async_trait]
impl QuotaJournal for SqliteQuotaJournal {
    async fn writer_availability(&self) -> NGResult<QuotaWriterAvailability> {
        let row = self
            .db
            .query_one_raw(statement(
                "SELECT CASE
                WHEN EXISTS(SELECT 1 FROM resource_quota_change WHERE phase IN (1,2,5)) THEN 1
                WHEN (SELECT count(*) FROM resource_quota_change) >= ? THEN 2
                ELSE 0 END AS writer_state",
                [MAX_RECORDS.into()],
            ))
            .await
            .map_err(StorageError::database)?
            .ok_or_else(journal_invalid)?;
        match row
            .try_get::<i32>("", "writer_state")
            .map_err(StorageError::database)?
        {
            0 => Ok(QuotaWriterAvailability::Available),
            1 => Ok(QuotaWriterAvailability::ChangePending),
            2 => Ok(QuotaWriterAvailability::HistoryFull),
            _ => Err(journal_invalid()),
        }
    }

    async fn unresolved_resource(&self) -> NGResult<Option<GlobalQuotaResource>> {
        let Some(row) = self
            .db
            .query_one_raw(statement(
                "SELECT json_type(intent, '$.resource') AS resource_type,
                json_extract(intent, '$.resource') AS resource
         FROM resource_quota_change WHERE phase IN (1,2,5)",
                [],
            ))
            .await
            .map_err(StorageError::database)?
        else {
            return Ok(None);
        };
        match row
            .try_get::<Option<String>>("", "resource_type")
            .map_err(StorageError::database)?
            .as_deref()
        {
            None => Ok(Some(GlobalQuotaResource::ExtensionStore)),
            Some("text") => {
                let value: String = row
                    .try_get("", "resource")
                    .map_err(StorageError::database)?;
                let name: StrDeserializer<'_, ValueError> = value.as_str().into_deserializer();
                GlobalQuotaResource::deserialize(name)
                    .map(Some)
                    .map_err(|_| journal_invalid())
            }
            _ => Err(journal_invalid()),
        }
    }

    async fn read(
        &self,
        resource: GlobalQuotaResource,
        selection: QuotaSelection,
    ) -> NGResult<Option<(QuotaJournalRow, QuotaJournalIntent)>> {
        let row = self
            .db
            .query_one_raw(read_statement(resource, selection))
            .await
            .map_err(StorageError::database)?;
        row.map(|row| {
            decode_row(row, |encoded| {
                QuotaJournalIntent::dispatch(resource, DecodeIntent(encoded))
            })
        })
        .transpose()
    }

    async fn insert(&self, change: PreparedQuotaChange) -> NGResult<QuotaJournalIntent> {
        let bytes =
            QuotaJournalIntent::dispatch(change.intent.resource(), MeasureIntent(&change.intent))?;
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Application,
                    bytes,
                    work: MAX_RECORDS as usize,
                    deadline: None,
                },
                || {
                    Ok(Prepare {
                        change,
                        _credit: self.writer.retain_input(bytes)?,
                    })
                },
            )
            .await
    }

    async fn advance(&self, step: QuotaJournalStep) -> NGResult<()> {
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Completion,
                    bytes: 0,
                    work: 1,
                    deadline: None,
                },
                || Ok(Advance(step)),
            )
            .await
    }
}

/// Quota facts needed by a transaction that already owns the corresponding snapshot.
pub(crate) struct UnresolvedQuota<P: GlobalQuotaPatch> {
    pub(crate) intent: QuotaIntent<P>,
    pub(crate) phase: QuotaChangePhase,
}

/// Keep the journal lookup on the exact caller's transaction, including full row validation.
pub(crate) async fn unresolved_in<P: GlobalQuotaPatch>(
    transaction: &DatabaseTransaction,
) -> NGResult<Option<UnresolvedQuota<P>>> {
    let row = transaction
        .query_one_raw(read_statement(P::RESOURCE, QuotaSelection::Unresolved))
        .await
        .map_err(StorageError::database)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let (facts, intent) = decode_row(row, decode_intent::<P>)?;
    Ok(Some(UnresolvedQuota {
        intent,
        phase: facts.phase,
    }))
}

fn read_statement(resource: GlobalQuotaResource, selection: QuotaSelection) -> Statement {
    let (predicate, mut args) = match selection {
        QuotaSelection::Operation(id) => ("operation_id=?", vec![id.to_string().into()]),
        QuotaSelection::Request {
            actor_id,
            request_id,
        } => (
            "actor_id=? AND request_id=?",
            vec![actor_id.into(), request_id.to_string().into()],
        ),
        QuotaSelection::Unresolved => ("phase IN (1, 2, 5)", Vec::new()),
    };
    args.push(resource.as_str().into());
    statement(
        &format!(
            "SELECT {COLUMNS} FROM resource_quota_change WHERE ({predicate})
                    AND coalesce(json_extract(intent,'$.resource'),'extension_store')=?"
        ),
        args,
    )
}

fn decode_row<T>(
    row: QueryResult,
    decode: impl FnOnce(&str) -> NGResult<T>,
) -> NGResult<(QuotaJournalRow, T)> {
    let operation_id = decode_id(
        &row.try_get::<String>("", "operation_id")
            .map_err(StorageError::database)?,
    )?;
    let actor_id = row
        .try_get("", "actor_id")
        .map_err(StorageError::database)?;
    let phase = match row
        .try_get::<i32>("", "phase")
        .map_err(StorageError::database)?
    {
        1 => QuotaChangePhase::Prepared,
        2 => QuotaChangePhase::DesiredCommitted,
        3 => QuotaChangePhase::Applied,
        4 => QuotaChangePhase::SourceConflict,
        5 => QuotaChangePhase::RecoveryRequired,
        6 => QuotaChangePhase::PermissionRevoked,
        _ => return Err(journal_invalid()),
    };
    let intent = decode(
        &row.try_get::<String>("", "intent")
            .map_err(StorageError::database)?,
    )?;
    let applied = match (
        row.try_get::<Option<String>>("", "applied_owner")
            .map_err(StorageError::database)?,
        row.try_get::<Option<String>>("", "applied_revision")
            .map_err(StorageError::database)?,
    ) {
        (Some(owner), Some(revision)) if phase == QuotaChangePhase::Applied => {
            Some(QuotaPolicyWitness {
                owner_id: decode_id(&owner)?,
                policy_revision: QuotaAmount(revision.parse().map_err(|_| journal_invalid())?),
            })
        }
        (None, None) if phase != QuotaChangePhase::Applied => None,
        _ => return Err(journal_invalid()),
    };
    let facts = QuotaJournalRow {
        operation_id,
        actor_id,
        phase,
        applied,
        created_at_ms: QuotaJournalRow::timestamp(
            row.try_get("", "created_at_ms")
                .map_err(StorageError::database)?,
        )?,
        updated_at_ms: QuotaJournalRow::timestamp(
            row.try_get("", "updated_at_ms")
                .map_err(StorageError::database)?,
        )?,
    };
    Ok((facts, intent))
}

fn decode_id(value: &str) -> NGResult<Uuid> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or_else(journal_invalid)
}

fn statement(sql: &str, arguments: impl IntoIterator<Item = Value>) -> Statement {
    Statement::from_sql_and_values(DatabaseBackend::Sqlite, sql, arguments)
}

fn journal_invalid() -> NGError {
    NGError::InvalidStateError("Resource quota journal facts are invalid".into())
}

struct MeasureIntent<'a>(&'a QuotaJournalIntent);
impl QuotaIntentOperation for MeasureIntent<'_> {
    type Output = NGResult<usize>;
    fn run<P: QuotaIntentFamily>(self) -> Self::Output {
        let value = P::borrow(self.0)?;
        Ok(mem::size_of::<QuotaIntent<P>>()
            .saturating_add(value.source_id.capacity())
            .saturating_add(value.source_after.capacity())
            .saturating_add(
                value
                    .edit
                    .expected_source_hash
                    .as_ref()
                    .map_or(0, String::capacity),
            ))
    }
}
struct Prepare {
    change: PreparedQuotaChange,
    _credit: ByteLease,
}
#[async_trait]
impl WriteCommand for Prepare {
    type Output = QuotaJournalIntent;
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<Self::Output> {
        let tx = db.begin().await.map_err(StorageError::database)?;
        let result:NGResult<QuotaJournalIntent>=async {
        let PreparedQuotaChange {
            operation_id,
            actor_id,
            request_id,
            intent,
            at_ms: at,
        } = self.change;
        let (stored, authorization_revision) =
            QuotaJournalIntent::dispatch(intent.resource(), EncodeIntent(&intent))?;
        let graph_guard = if authorization_revision.is_some() {
            "AND EXISTS(SELECT 1 FROM auth_policy_state WHERE id=1 AND revision=?)"
        } else {
            ""
        };
        let inserted = tx
            .execute_raw(statement(
                &format!("INSERT INTO resource_quota_change
                    (operation_id, actor_id, request_id, phase, intent, created_at_ms, updated_at_ms)
                 SELECT ?, ?, ?, ?, ?, ?, ?
                 WHERE (SELECT count(*) FROM resource_quota_change) < ?
                   AND NOT EXISTS (SELECT 1 FROM resource_quota_change WHERE phase IN (1,2,5))
                   {graph_guard}
                 ON CONFLICT DO NOTHING"),
                [
                    operation_id.to_string().into(),
                    actor_id.into(),
                    request_id.to_string().into(),
                    (QuotaChangePhase::Prepared as i32).into(),
                    stored.into(),
                    at.into(),
                    at.into(),
                    MAX_RECORDS.into(),
                ]
                .into_iter()
                .chain(authorization_revision.map(Value::from)),
            ))
            .await.map_err(StorageError::database)?;
        if inserted.rows_affected() == 0 {
            let reason = if authorization_revision.is_some() {
                "Configuration journal is unavailable or the authorization graph revision changed"
            } else {
                "Configuration journal is at capacity or a prior operation still needs recovery"
            };
            return Err(NGError::ConfigurationConflict(reason.into()));
        }
        Ok(intent)
        }.await;
        commit.conclude(tx, result).await
    }
}
struct Advance(QuotaJournalStep);
#[async_trait]
impl WriteCommand for Advance {
    type Output = ();
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<()> {
        let tx = db.begin().await.map_err(StorageError::database)?;
        let result: NGResult<()> = async {
            let QuotaJournalStep {
                operation_id,
                previous_phase,
                phase,
                applied,
                at_ms: at,
            } = self.0;
            let result = tx
                .execute_raw(statement(
                    "UPDATE resource_quota_change
                 SET phase=?, applied_owner=?, applied_revision=?,
                     updated_at_ms=max(updated_at_ms,?)
                 WHERE operation_id=? AND phase=?",
                    [
                        (phase as i32).into(),
                        applied.map(|value| value.owner_id.to_string()).into(),
                        applied
                            .map(|value| value.policy_revision.0.to_string())
                            .into(),
                        at.into(),
                        operation_id.to_string().into(),
                        (previous_phase as i32).into(),
                    ],
                ))
                .await
                .map_err(StorageError::database)?;
            if result.rows_affected() != 1 {
                return Err(NGError::ConfigurationConflict(
                    "Quota change phase was updated by another writer".into(),
                ));
            }
            Ok(())
        }
        .await;
        commit.conclude(tx, result).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        persistence::auth_session::SqliteAuthentication, writer::SqliteWriter as WriterSqliteWriter,
    };
    use ng_gateway_domain::{
        domain::resource_quota::{
            app_configuration::AppConfigurationQuotaPatch,
            authorization_policy::AuthorizationPolicyQuotaPatch,
            northward_events::NorthwardEventsQuotaPatch,
            ExtensionStoreQuotaPatch,
            QuotaChangePhase::{Applied, DesiredCommitted, Prepared, SourceConflict},
            QuotaEdit, QuotaPendingActivation,
        },
        ports::{authentication::AuthenticationStore, quota_journal::QuotaChanges},
        settings::{
            AppConfigurationSettings, Authentication, AuthorizationPolicyQuotaLimits,
            ExtensionStoreSettings, Northward, NorthwardEventQuotaLimits,
        },
    };
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_test_support::sqlite::InstalledSqlite;
    use sea_orm::{ConnectOptions, Database, TransactionTrait};
    use std::{error::Error, path::Path, sync::Arc, time::Duration};
    use tokio::time;

    async fn open(path: &Path) -> Result<(DatabaseConnection, QuotaChanges), Box<dyn Error>> {
        InstalledSqlite::initialize_at(path).await?;
        let mut options = ConnectOptions::new(format!("sqlite://{}?mode=rwc", path.display()));
        options.max_connections(1).sqlx_logging(false);
        let db = Database::connect(options).await?;
        db.execute_unprepared("PRAGMA synchronous=EXTRA").await?;
        let changes = QuotaChanges::new(Arc::new(SqliteQuotaJournal::new(
            db.clone(),
            SqliteWriter::start(
                db.clone(),
                db.clone(),
                Default::default(),
                &ByteBudget::try_new(4 * 1024 * 1024)?,
            )?,
        )));
        Ok((db, changes))
    }

    #[test]
    fn codec_preserves_flattened_intent() -> Result<(), Box<dyn Error>> {
        let previous = ExtensionStoreSettings::default();
        let patch = ExtensionStoreQuotaPatch {
            max_pending: Some(QuotaAmount(129)),
            ..Default::default()
        };
        let intent = ExtensionStoreQuotaPatch::pack(QuotaIntent {
            source_id: "path".into(),
            source_after: "after".into(),
            edit: QuotaEdit {
                expected_source_hash: Some("before".into()),
                expected_owner_id: Uuid::from_u128(1),
                expected_policy_revision: QuotaAmount(1),
                patch,
            },
            previous,
            desired: patch.desired(previous)?,
        });
        const BODY: &str = concat!(
            r#""source_id":"path","source_after":"after","edit":{"expectedSourceHash":"before","#,
            r#""expectedOwnerId":"00000000-0000-0000-0000-000000000001","expectedPolicyRevision":"1","#,
            r#""patch":{"max_pending":"129","max_bytes":null,"max_request_bytes":null,"max_result_bytes":null,"#,
            r#""max_keys":null,"max_json_depth":null,"request_timeout_ms":null}},"#,
            r#""previous":{"max_pending":128,"max_bytes":16777216,"max_request_bytes":262144,"#,
            r#""max_result_bytes":262144,"max_keys":256,"max_json_depth":32,"request_timeout_ms":5000},"#,
            r#""desired":{"max_pending":129,"max_bytes":16777216,"max_request_bytes":262144,"#,
            r#""max_result_bytes":262144,"max_keys":256,"max_json_depth":32,"request_timeout_ms":5000}"#,
        );
        let (encoded, graph_revision) =
            QuotaJournalIntent::dispatch(intent.resource(), EncodeIntent(&intent))?;
        assert!(graph_revision.is_none());
        assert_eq!(
            encoded,
            format!(r#"{{"resource":"extension_store",{BODY}}}"#)
        );

        let legacy = format!("{{{BODY}}}");
        for raw in [&encoded, &legacy] {
            let record = QuotaJournalIntent::dispatch(intent.resource(), DecodeIntent(raw))?;
            let restored = ExtensionStoreQuotaPatch::unpack(record)?;
            assert_eq!(restored.edit.patch, patch);
            assert_eq!(restored.desired.max_pending, 129);
        }
        let duplicate =
            format!(r#"{{"resource":"extension_store","resource":"extension_store",{BODY}}}"#);
        assert!(QuotaJournalIntent::dispatch(intent.resource(), DecodeIntent(&duplicate)).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn authorization_quota_journal_requires_the_current_graph_revision(
    ) -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let (db, changes) = open(&root.path().join("boot.sqlite")).await?;
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let writer =
            WriterSqliteWriter::start(db.clone(), db.clone(), Default::default(), &budget)?;
        let authentication = SqliteAuthentication::new(db.clone(), Arc::clone(&writer));
        let revision = AuthenticationStore::policy_revision(&authentication).await?;
        let previous = AuthorizationPolicyQuotaLimits::from(&Authentication::default());
        let patch = AuthorizationPolicyQuotaPatch {
            max_policy_entries: Some(QuotaAmount(1024)),
            max_policy_bytes: None,
        };
        let mut intent = QuotaIntent {
            source_id: "a".repeat(64),
            source_after: "b".repeat(64),
            edit: QuotaEdit {
                expected_source_hash: None,
                expected_owner_id: Uuid::new_v4(),
                expected_policy_revision: QuotaAmount(u64::try_from(revision)?),
                patch,
            },
            previous,
            desired: patch.desired(previous)?,
        };
        let request = Uuid::new_v4();
        db.execute_unprepared("UPDATE auth_policy_state SET revision=revision+1 WHERE id=1")
            .await?;
        assert!(matches!(
            changes.prepare(1, request, intent.clone()).await,
            Err(NGError::ConfigurationConflict(_))
        ));
        assert!(changes
            .read::<AuthorizationPolicyQuotaPatch>(QuotaSelection::Request {
                actor_id: 1,
                request_id: request
            })
            .await?
            .is_none());
        assert_eq!(
            changes.writer_availability().await?,
            QuotaWriterAvailability::Available
        );

        intent.edit.expected_policy_revision = QuotaAmount(u64::try_from(revision + 1)?);
        let registered = changes.prepare(1, request, intent).await?;
        assert_eq!(
            changes.unresolved_resource().await?,
            Some(GlobalQuotaResource::AuthorizationPolicy)
        );
        let pending = changes
            .read::<AuthorizationPolicyQuotaPatch>(QuotaSelection::Unresolved)
            .await?
            .ok_or("expected one prepared authorization change")?;
        assert_eq!(
            pending.receipt().operation_id,
            registered.receipt().operation_id
        );
        assert_eq!(pending.intent.desired.max_policy_entries, 1024);
        writer.shutdown().await?;
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn writer_reports_full_history_without_publishing_any_new_intents(
    ) -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let (db, changes) = open(&root.path().join("boot.sqlite")).await?;
        assert_eq!(
            changes.writer_availability().await?,
            QuotaWriterAvailability::Available
        );
        db.execute_raw(statement(
            "WITH RECURSIVE positions(number) AS (SELECT 1 UNION ALL SELECT number+1 FROM positions WHERE number<?)
             INSERT INTO resource_quota_change
                (operation_id,actor_id,request_id,phase,intent,created_at_ms,updated_at_ms)
             SELECT printf('00000000-0000-4000-8000-%012x',number),1,
                    printf('10000000-0000-4000-8000-%012x',number),4,'{}',1,1
             FROM positions",
            [MAX_RECORDS.into()],
        ))
        .await?;
        assert_eq!(
            changes.writer_availability().await?,
            QuotaWriterAvailability::HistoryFull
        );
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn durable_app_configuration_waits_for_verified_startup() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let database = root.path().join("boot.sqlite");
        let (db, changes) = open(&database).await?;
        let patch = AppConfigurationQuotaPatch {
            max_pending: Some(QuotaAmount(4)),
            max_request_bytes: None,
        };
        let previous = AppConfigurationSettings::default();
        let request = Uuid::new_v4();
        let mut change = changes
            .prepare(
                1,
                request,
                QuotaIntent {
                    source_id: "a".repeat(64),
                    source_after: "b".repeat(64),
                    edit: QuotaEdit {
                        expected_source_hash: None,
                        expected_owner_id: Uuid::new_v4(),
                        expected_policy_revision: QuotaAmount(1),
                        patch,
                    },
                    previous,
                    desired: patch.desired(previous)?,
                },
            )
            .await?;
        assert!(change.receipt().pending_activation.is_none());
        assert_eq!(
            changes.writer_availability().await?,
            QuotaWriterAvailability::ChangePending
        );
        change.advance(DesiredCommitted, None).await?;
        assert_eq!(
            changes.writer_availability().await?,
            QuotaWriterAvailability::ChangePending
        );
        assert_eq!(
            change.receipt().pending_activation,
            Some(QuotaPendingActivation::ProcessRestart)
        );
        assert!(change.receipt().applied.is_none());
        db.close().await?;

        let (_, changes) = open(&database).await?;
        let mut saved = changes
            .read::<AppConfigurationQuotaPatch>(QuotaSelection::Request {
                actor_id: 1,
                request_id: request,
            })
            .await?
            .ok_or("missing original saved app configuration")?;
        assert_eq!(
            saved.receipt().pending_activation,
            Some(QuotaPendingActivation::ProcessRestart)
        );
        assert_eq!(saved.receipt().phase, DesiredCommitted);
        assert!(saved.receipt().applied.is_none());
        saved
            .advance(
                Applied,
                Some(QuotaPolicyWitness {
                    owner_id: Uuid::new_v4(),
                    policy_revision: QuotaAmount(1),
                }),
            )
            .await?;
        assert!(saved.receipt().pending_activation.is_none());
        assert!(saved.receipt().applied.is_some());
        Ok(())
    }

    /// Reopening the actual boot database preserves unfinished intent and the later owner witness.
    #[tokio::test]
    async fn resource_quota_journal_reopens_and_rejects_stale_transitions(
    ) -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("boot.sqlite");
        let (db, changes) = open(&path).await?;
        assert_eq!(changes.unresolved_resource().await?, None);
        let original_owner = Uuid::new_v4();
        let request = Uuid::new_v4();
        let patch = ExtensionStoreQuotaPatch {
            max_pending: Some(QuotaAmount(32)),
            ..Default::default()
        };
        let policy = ExtensionStoreSettings::default();
        let intent = QuotaIntent {
            source_id: "a".repeat(64),
            source_after: "b".repeat(64),
            edit: QuotaEdit {
                expected_source_hash: None,
                expected_owner_id: original_owner,
                expected_policy_revision: QuotaAmount(1),
                patch,
            },
            previous: policy,
            desired: patch.desired(policy)?,
        };
        let initial = changes.prepare(1, request, intent.clone()).await?;
        let id = initial.receipt().operation_id;
        db.execute_unprepared(
            "UPDATE resource_quota_change SET intent=json_remove(intent,'$.resource')",
        )
        .await?;
        assert_eq!(
            changes.unresolved_resource().await?,
            Some(GlobalQuotaResource::ExtensionStore)
        );
        db.execute_unprepared("UPDATE resource_quota_change SET intent=json_set(intent,'$.resource','unknown-family')").await?;
        assert!(changes.unresolved_resource().await.is_err());
        db.execute_unprepared(
            "UPDATE resource_quota_change SET intent=json_remove(intent,'$.resource')",
        )
        .await?;
        let bus_patch = NorthwardEventsQuotaPatch {
            events_max_pending: Some(QuotaAmount(32)),
            events_max_in_flight: Some(QuotaAmount(16)),
            ..Default::default()
        };
        let bus_policy = NorthwardEventQuotaLimits::from(&Northward::default());
        let bus_intent = QuotaIntent {
            source_id: "a".repeat(64),
            source_after: "c".repeat(64),
            edit: QuotaEdit {
                expected_source_hash: None,
                expected_owner_id: Uuid::new_v4(),
                expected_policy_revision: QuotaAmount(1),
                patch: bus_patch,
            },
            previous: bus_policy,
            desired: bus_patch.desired(bus_policy)?,
        };
        assert!(matches!(
            changes.prepare(2, Uuid::new_v4(), bus_intent.clone()).await,
            Err(NGError::ConfigurationConflict(_))
        ));
        assert!(changes
            .read::<NorthwardEventsQuotaPatch>(QuotaSelection::Operation(id))
            .await?
            .is_none());
        assert!(matches!(
            changes.prepare(2, Uuid::new_v4(), intent).await,
            Err(NGError::ConfigurationConflict(_))
        ));
        assert!(changes
            .read::<ExtensionStoreQuotaPatch>(QuotaSelection::Request {
                actor_id: 2,
                request_id: request
            })
            .await?
            .is_none());
        db.close().await?;

        let (db, changes) = open(&path).await?;
        let mut operation = changes
            .read::<ExtensionStoreQuotaPatch>(QuotaSelection::Request {
                actor_id: 1,
                request_id: request,
            })
            .await?
            .ok_or("missing durable quota operation")?;
        let mut stale = changes
            .read::<ExtensionStoreQuotaPatch>(QuotaSelection::Operation(id))
            .await?
            .ok_or("missing quota operation by identity")?;
        assert_eq!(operation.receipt().phase, Prepared);
        assert_eq!(operation.receipt().operation_id, id);
        assert_eq!(operation.intent.desired.max_pending, 32);
        assert!(operation.receipt().applied.is_none());
        let witnessed = QuotaPolicyWitness {
            owner_id: original_owner,
            policy_revision: QuotaAmount(2),
        };
        assert!(matches!(
            operation.advance(Applied, Some(witnessed)).await,
            Err(NGError::InvalidStateError(_))
        ));
        operation.advance(DesiredCommitted, None).await?;
        assert!(matches!(
            stale.advance(SourceConflict, None).await,
            Err(NGError::ConfigurationConflict(_))
        ));
        operation.advance(Applied, Some(witnessed)).await?;
        db.close().await?;

        let (_, changes) = open(&path).await?;
        let confirmed = changes
            .read::<ExtensionStoreQuotaPatch>(QuotaSelection::Operation(id))
            .await?
            .ok_or("missing applied witness")?;
        assert_eq!(confirmed.receipt().phase, Applied);
        assert_eq!(
            changes.writer_availability().await?,
            QuotaWriterAvailability::Available
        );
        let applied = confirmed
            .receipt()
            .applied
            .ok_or("missing observed runtime")?;
        assert_eq!(applied.owner_id, original_owner);
        assert_eq!(applied.policy_revision, QuotaAmount(2));
        assert!(matches!(
            changes.prepare(1, request, bus_intent.clone()).await,
            Err(NGError::ConfigurationConflict(_))
        ));
        let bus_change = changes.prepare(1, Uuid::new_v4(), bus_intent).await?;
        assert_eq!(
            changes
                .read::<NorthwardEventsQuotaPatch>(QuotaSelection::Unresolved)
                .await?
                .ok_or("missing northward event intent")?
                .receipt()
                .operation_id,
            bus_change.receipt().operation_id
        );
        assert!(changes
            .read::<ExtensionStoreQuotaPatch>(QuotaSelection::Unresolved)
            .await?
            .is_none());
        Ok(())
    }

    #[tokio::test]
    async fn reads_original_transaction() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let (db, changes) = open(&root.path().join("original-transaction.sqlite")).await?;
        let previous = ExtensionStoreSettings::default();
        let patch = ExtensionStoreQuotaPatch {
            max_pending: Some(QuotaAmount(4)),
            ..Default::default()
        };
        let intent = QuotaIntent {
            source_id: "source".into(),
            source_after: "after".into(),
            edit: QuotaEdit {
                expected_source_hash: Some("before".into()),
                expected_owner_id: Uuid::new_v4(),
                expected_policy_revision: QuotaAmount(1),
                patch,
            },
            previous,
            desired: patch.desired(previous)?,
        };
        let prepared = changes.prepare(1, Uuid::new_v4(), intent).await?;
        let transaction = db.begin().await?;
        transaction
            .execute_raw(statement(
                "UPDATE resource_quota_change SET phase=? WHERE operation_id=?",
                [
                    (DesiredCommitted as i32).into(),
                    prepared.receipt().operation_id.to_string().into(),
                ],
            ))
            .await?;
        let staged = time::timeout(
            Duration::from_secs(2),
            unresolved_in::<ExtensionStoreQuotaPatch>(&transaction),
        )
        .await??
        .ok_or("uncommitted journal row disappeared")?;
        assert_eq!(staged.phase, DesiredCommitted);
        assert_eq!(staged.intent.desired, prepared.intent.desired);
        transaction.rollback().await?;
        let persisted = changes
            .read::<ExtensionStoreQuotaPatch>(QuotaSelection::Unresolved)
            .await?
            .ok_or("original prepared journal row disappeared")?;
        assert_eq!(persisted.receipt().phase, Prepared);
        assert_eq!(persisted.intent.desired, prepared.intent.desired);
        db.close().await?;
        Ok(())
    }
}
