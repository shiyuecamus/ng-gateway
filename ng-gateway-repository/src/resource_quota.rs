//! Journal for one gateway TOML edit, independent of the life of its runtime owner.

use chrono::Utc;
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::domain::resource_quota::{
    GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaChangePhase,
    QuotaChangePhase::{
        Applied, DesiredCommitted, PermissionRevoked, Prepared, RecoveryRequired, SourceConflict,
    },
    QuotaChangeReceipt, QuotaEdit, QuotaPendingActivation, QuotaPolicyWitness,
    QuotaWriterAvailability,
};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, QueryResult, Statement, Value,
};
use serde::{de::IntoDeserializer as _, Deserialize, Serialize};
use uuid::Uuid;

/// Bound initial change history while preserving every unresolved intent and receipt.
const MAX_RECORDS: i64 = 4096;
const COLUMNS: &str = "operation_id, actor_id, phase, intent, applied_owner, applied_revision, created_at_ms, updated_at_ms";

/// Observe the admission constraints enforced by the same single durable file journal.
pub async fn writer_availability(db: &impl ConnectionTrait) -> NGResult<QuotaWriterAvailability> {
    let row = db
        .query_one_raw(statement(
            "SELECT CASE
                WHEN EXISTS(SELECT 1 FROM resource_quota_change WHERE phase IN (1,2,5)) THEN 1
                WHEN (SELECT count(*) FROM resource_quota_change) >= ? THEN 2
                ELSE 0 END AS writer_state",
            [MAX_RECORDS.into()],
        ))
        .await?
        .ok_or_else(journal_invalid)?;
    match row.try_get::<i32>("", "writer_state")? {
        0 => Ok(QuotaWriterAvailability::Available),
        1 => Ok(QuotaWriterAvailability::ChangePending),
        2 => Ok(QuotaWriterAvailability::HistoryFull),
        _ => Err(journal_invalid()),
    }
}

/// Identify the sole unresolved startup operation without decoding unrelated policies.
pub async fn unresolved_resource(
    db: &impl ConnectionTrait,
) -> NGResult<Option<GlobalQuotaResource>> {
    let Some(row) = db
        .query_one_raw(statement(
            "SELECT json_type(intent, '$.resource') AS resource_type,
                json_extract(intent, '$.resource') AS resource
         FROM resource_quota_change WHERE phase IN (1,2,5)",
            [],
        ))
        .await?
    else {
        return Ok(None);
    };
    match row
        .try_get::<Option<String>>("", "resource_type")?
        .as_deref()
    {
        None => Ok(Some(GlobalQuotaResource::ExtensionStore)),
        Some("text") => {
            let value: String = row.try_get("", "resource")?;
            let name: serde::de::value::StrDeserializer<'_, serde::de::value::Error> =
                value.as_str().into_deserializer();
            GlobalQuotaResource::deserialize(name)
                .map(Some)
                .map_err(|_| journal_invalid())
        }
        _ => Err(journal_invalid()),
    }
}

/// The durable facts needed to identify and recover an exact file edit.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(bound(serialize = "", deserialize = ""))]
pub struct QuotaIntent<P: GlobalQuotaPatch> {
    /// Hash of the original canonical startup path.
    pub source_id: String,
    /// Hash of the exact expected content after the write.
    pub source_after: String,
    /// Canonical original authorized edit, including source/owner CAS and all proposed fields.
    pub edit: QuotaEdit<P>,
    /// Full policy observed before the edit.
    pub previous: P::Values,
    /// Full policy required after content and environment are verified.
    pub desired: P::Values,
}

/// Include the family in new records while accepting untagged ExtensionStore records.
#[derive(Deserialize, Serialize)]
#[serde(bound(serialize = "", deserialize = ""))]
struct StoredQuotaIntent<P: GlobalQuotaPatch> {
    #[serde(default)]
    resource: GlobalQuotaResource,
    #[serde(flatten)]
    intent: QuotaIntent<P>,
}

/// A readback of one durable journal row.
pub struct QuotaChange<P: GlobalQuotaPatch> {
    /// The validated original intent.
    pub intent: QuotaIntent<P>,
    actor_id: i32,
    receipt: QuotaChangeReceipt<P>,
}

impl<P: GlobalQuotaPatch> QuotaChange<P> {
    /// Read the same sole unresolved intent retained by the original writer.
    pub async fn unresolved(db: &impl ConnectionTrait) -> NGResult<Option<Self>> {
        Self::select(db, "phase IN (1, 2, 5)", Vec::new()).await
    }

    /// Read the operation by its server-assigned identity.
    pub async fn get(db: &DatabaseConnection, id: Uuid) -> NGResult<Option<Self>> {
        Self::select(db, "operation_id=?", vec![id.to_string().into()]).await
    }

    /// Find the original command within the authenticated caller's idempotency namespace.
    pub async fn for_request(
        db: &DatabaseConnection,
        actor_id: i32,
        request_id: Uuid,
    ) -> NGResult<Option<Self>> {
        Self::select(
            db,
            "actor_id=? AND request_id=?",
            vec![actor_id.into(), request_id.to_string().into()],
        )
        .await
    }

    /// Durably record the expected before/after identities before performing filesystem work.
    pub async fn prepare(
        db: &DatabaseConnection,
        actor_id: i32,
        request_id: Uuid,
        intent: QuotaIntent<P>,
    ) -> NGResult<Self> {
        let operation_id = Uuid::new_v4();
        let at = Utc::now().timestamp_millis();
        let record = StoredQuotaIntent {
            resource: P::RESOURCE,
            intent,
        };
        let stored = serde_json::to_string(&record).map_err(|_| journal_invalid())?;
        let intent = record.intent;
        let authorization_revision = (P::RESOURCE == GlobalQuotaResource::AuthorizationPolicy)
            .then(|| i64::try_from(intent.edit.expected_policy_revision.0))
            .transpose()?;
        let graph_guard = if authorization_revision.is_some() {
            "AND EXISTS(SELECT 1 FROM auth_policy_state WHERE id=1 AND revision=?)"
        } else {
            ""
        };
        let inserted = db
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
            .await?;
        if inserted.rows_affected() == 0 {
            let reason = if authorization_revision.is_some() {
                "Configuration journal is unavailable or the authorization graph revision changed"
            } else {
                "Configuration journal is at capacity or a prior operation still needs recovery"
            };
            return Err(NGError::ConfigurationConflict(reason.into()));
        }
        let at = time_amount(at)?;
        Ok(Self {
            actor_id,
            receipt: QuotaChangeReceipt {
                operation_id,
                phase: QuotaChangePhase::Prepared,
                pending_activation: None,
                source_before: intent.edit.expected_source_hash.clone(),
                source_after: intent.source_after.clone(),
                patch: intent.edit.patch,
                applied: None,
                created_at_ms: at,
                updated_at_ms: at,
            },
            intent,
        })
    }

    /// Actor who registered this exact operation.
    pub fn actor_id(&self) -> i32 {
        self.actor_id
    }

    /// Return the published receipt without exposing the private source path binding.
    pub fn receipt(&self) -> &QuotaChangeReceipt<P> {
        &self.receipt
    }

    /// Write a single allowed compare-and-set journal transition.
    pub async fn advance(
        &mut self,
        db: &DatabaseConnection,
        phase: QuotaChangePhase,
        applied: Option<QuotaPolicyWitness>,
    ) -> NGResult<()> {
        validate_transition(self.receipt.phase, phase, applied.is_some())?;
        let at = Utc::now().timestamp_millis();
        let result = db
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
                    self.receipt.operation_id.to_string().into(),
                    (self.receipt.phase as i32).into(),
                ],
            ))
            .await?;
        if result.rows_affected() != 1 {
            return Err(NGError::ConfigurationConflict(
                "Quota change phase was updated by another writer".into(),
            ));
        }
        self.receipt.phase = phase;
        self.receipt.pending_activation = pending_activation::<P>(phase);
        self.receipt.applied = applied;
        self.receipt.updated_at_ms =
            QuotaAmount(time_amount(at)?.0.max(self.receipt.updated_at_ms.0));
        Ok(())
    }

    async fn select(
        db: &impl ConnectionTrait,
        predicate: &str,
        mut args: Vec<Value>,
    ) -> NGResult<Option<Self>> {
        args.push(P::RESOURCE.as_str().into());
        let row = db
            .query_one_raw(statement(
                &format!(
                    "SELECT {COLUMNS} FROM resource_quota_change WHERE ({predicate})
                    AND coalesce(json_extract(intent,'$.resource'),'extension_store')=?"
                ),
                args,
            ))
            .await?;
        row.map(Self::decode).transpose()
    }

    fn decode(row: QueryResult) -> NGResult<Self> {
        let operation_id = decode_id(&row.try_get::<String>("", "operation_id")?)?;
        let actor_id = row.try_get("", "actor_id")?;
        let phase = match row.try_get::<i32>("", "phase")? {
            1 => QuotaChangePhase::Prepared,
            2 => QuotaChangePhase::DesiredCommitted,
            3 => QuotaChangePhase::Applied,
            4 => QuotaChangePhase::SourceConflict,
            5 => QuotaChangePhase::RecoveryRequired,
            6 => QuotaChangePhase::PermissionRevoked,
            _ => return Err(journal_invalid()),
        };
        let stored: StoredQuotaIntent<P> =
            serde_json::from_str(&row.try_get::<String>("", "intent")?)
                .map_err(|_| journal_invalid())?;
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
        let applied = match (
            row.try_get::<Option<String>>("", "applied_owner")?,
            row.try_get::<Option<String>>("", "applied_revision")?,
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
        Ok(Self {
            actor_id,
            receipt: QuotaChangeReceipt {
                operation_id,
                phase,
                pending_activation: pending_activation::<P>(phase),
                source_before: intent.edit.expected_source_hash.clone(),
                source_after: intent.source_after.clone(),
                patch: intent.edit.patch,
                applied,
                created_at_ms: time_amount(row.try_get("", "created_at_ms")?)?,
                updated_at_ms: time_amount(row.try_get("", "updated_at_ms")?)?,
            },
            intent,
        })
    }
}

fn pending_activation<P: GlobalQuotaPatch>(
    phase: QuotaChangePhase,
) -> Option<QuotaPendingActivation> {
    (phase == DesiredCommitted && P::REQUIRES_PROCESS_RESTART)
        .then_some(QuotaPendingActivation::ProcessRestart)
}

fn validate_transition(
    current: QuotaChangePhase,
    next: QuotaChangePhase,
    acknowledge_owner: bool,
) -> NGResult<()> {
    let allowed = match (current, next) {
        (Prepared, RecoveryRequired)
        | (Prepared | RecoveryRequired, DesiredCommitted)
        | (Prepared | RecoveryRequired, PermissionRevoked)
        | (Prepared | RecoveryRequired | DesiredCommitted, SourceConflict) => !acknowledge_owner,
        (DesiredCommitted, Applied) => acknowledge_owner,
        _ => false,
    };
    if !allowed {
        return Err(journal_invalid());
    }
    Ok(())
}

fn decode_id(value: &str) -> NGResult<Uuid> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or_else(journal_invalid)
}

fn time_amount(time: i64) -> NGResult<QuotaAmount> {
    u64::try_from(time)
        .ok()
        .filter(|value| *value != 0)
        .map(QuotaAmount)
        .ok_or_else(journal_invalid)
}

fn statement(sql: &str, arguments: impl IntoIterator<Item = Value>) -> Statement {
    Statement::from_sql_and_values(DatabaseBackend::Sqlite, sql, arguments)
}

fn journal_invalid() -> NGError {
    NGError::InvalidStateError("Resource quota journal facts are invalid".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_models::{
        domain::resource_quota::{
            app_configuration::AppConfigurationQuotaPatch,
            authorization_policy::AuthorizationPolicyQuotaPatch,
            northward_events::NorthwardEventsQuotaPatch, ExtensionStoreQuotaPatch,
        },
        settings::{
            AppConfigurationSettings, Authentication, AuthorizationPolicyQuotaLimits,
            ExtensionStoreSettings, Northward, NorthwardEventQuotaLimits,
        },
    };
    use sea_orm::{ConnectOptions, Database};
    use std::{error::Error, path::Path};

    async fn open(path: &Path) -> Result<DatabaseConnection, Box<dyn Error>> {
        let mut options = ConnectOptions::new(format!("sqlite://{}?mode=rwc", path.display()));
        options.max_connections(1).sqlx_logging(false);
        let db = Database::connect(options).await?;
        db.execute_unprepared("PRAGMA synchronous=EXTRA").await?;
        ng_gateway_storage::boot::initialize(&db).await?;
        Ok(db)
    }

    #[tokio::test]
    async fn authorization_quota_journal_requires_the_current_graph_revision(
    ) -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let db = open(&root.path().join("boot.sqlite")).await?;
        let revision = crate::auth_session::AuthSessionRepository::policy_revision(&db).await?;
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
            QuotaChange::prepare(&db, 1, request, intent.clone()).await,
            Err(NGError::ConfigurationConflict(_))
        ));
        assert!(
            QuotaChange::<AuthorizationPolicyQuotaPatch>::for_request(&db, 1, request)
                .await?
                .is_none()
        );
        assert_eq!(
            writer_availability(&db).await?,
            QuotaWriterAvailability::Available
        );

        intent.edit.expected_policy_revision = QuotaAmount(u64::try_from(revision + 1)?);
        let registered = QuotaChange::prepare(&db, 1, request, intent).await?;
        assert_eq!(
            unresolved_resource(&db).await?,
            Some(GlobalQuotaResource::AuthorizationPolicy)
        );
        let pending = QuotaChange::<AuthorizationPolicyQuotaPatch>::unresolved(&db)
            .await?
            .ok_or("expected one prepared authorization change")?;
        assert_eq!(
            pending.receipt().operation_id,
            registered.receipt().operation_id
        );
        assert_eq!(pending.intent.desired.max_policy_entries, 1024);
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn writer_reports_full_history_without_publishing_any_new_intents(
    ) -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let db = open(&root.path().join("boot.sqlite")).await?;
        assert_eq!(
            writer_availability(&db).await?,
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
            writer_availability(&db).await?,
            QuotaWriterAvailability::HistoryFull
        );
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn durable_app_configuration_waits_for_verified_startup() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let database = root.path().join("boot.sqlite");
        let db = open(&database).await?;
        let patch = AppConfigurationQuotaPatch {
            max_pending: Some(QuotaAmount(4)),
            max_request_bytes: None,
        };
        let previous = AppConfigurationSettings::default();
        let request = Uuid::new_v4();
        let mut change = QuotaChange::prepare(
            &db,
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
            writer_availability(&db).await?,
            QuotaWriterAvailability::ChangePending
        );
        change.advance(&db, DesiredCommitted, None).await?;
        assert_eq!(
            writer_availability(&db).await?,
            QuotaWriterAvailability::ChangePending
        );
        assert_eq!(
            change.receipt().pending_activation,
            Some(QuotaPendingActivation::ProcessRestart)
        );
        assert!(change.receipt().applied.is_none());
        db.close().await?;

        let db = open(&database).await?;
        let mut saved = QuotaChange::<AppConfigurationQuotaPatch>::for_request(&db, 1, request)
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
                &db,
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
        let db = open(&path).await?;
        assert_eq!(unresolved_resource(&db).await?, None);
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
        let initial = QuotaChange::prepare(&db, 1, request, intent.clone()).await?;
        let id = initial.receipt().operation_id;
        db.execute_unprepared(
            "UPDATE resource_quota_change SET intent=json_remove(intent,'$.resource')",
        )
        .await?;
        assert_eq!(
            unresolved_resource(&db).await?,
            Some(GlobalQuotaResource::ExtensionStore)
        );
        db.execute_unprepared("UPDATE resource_quota_change SET intent=json_set(intent,'$.resource','unknown-family')").await?;
        assert!(unresolved_resource(&db).await.is_err());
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
            QuotaChange::prepare(&db, 2, Uuid::new_v4(), bus_intent.clone()).await,
            Err(NGError::ConfigurationConflict(_))
        ));
        assert!(QuotaChange::<NorthwardEventsQuotaPatch>::get(&db, id)
            .await?
            .is_none());
        assert!(matches!(
            QuotaChange::prepare(&db, 2, Uuid::new_v4(), intent).await,
            Err(NGError::ConfigurationConflict(_))
        ));
        assert!(
            QuotaChange::<ExtensionStoreQuotaPatch>::for_request(&db, 2, request)
                .await?
                .is_none()
        );
        db.close().await?;

        let db = open(&path).await?;
        let mut operation = QuotaChange::<ExtensionStoreQuotaPatch>::for_request(&db, 1, request)
            .await?
            .ok_or("missing durable quota operation")?;
        let mut stale = QuotaChange::<ExtensionStoreQuotaPatch>::get(&db, id)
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
            operation.advance(&db, Applied, Some(witnessed)).await,
            Err(NGError::InvalidStateError(_))
        ));
        operation.advance(&db, DesiredCommitted, None).await?;
        assert!(matches!(
            stale.advance(&db, SourceConflict, None).await,
            Err(NGError::ConfigurationConflict(_))
        ));
        operation.advance(&db, Applied, Some(witnessed)).await?;
        db.close().await?;

        let db = open(&path).await?;
        let confirmed = QuotaChange::<ExtensionStoreQuotaPatch>::get(&db, id)
            .await?
            .ok_or("missing applied witness")?;
        assert_eq!(confirmed.receipt().phase, Applied);
        assert_eq!(
            writer_availability(&db).await?,
            QuotaWriterAvailability::Available
        );
        let applied = confirmed
            .receipt()
            .applied
            .ok_or("missing observed runtime")?;
        assert_eq!(applied.owner_id, original_owner);
        assert_eq!(applied.policy_revision, QuotaAmount(2));
        assert!(matches!(
            QuotaChange::prepare(&db, 1, request, bus_intent.clone()).await,
            Err(NGError::ConfigurationConflict(_))
        ));
        let bus_change = QuotaChange::prepare(&db, 1, Uuid::new_v4(), bus_intent).await?;
        assert_eq!(
            QuotaChange::<NorthwardEventsQuotaPatch>::unresolved(&db)
                .await?
                .ok_or("missing northward event intent")?
                .receipt()
                .operation_id,
            bus_change.receipt().operation_id
        );
        assert!(QuotaChange::<ExtensionStoreQuotaPatch>::unresolved(&db)
            .await?
            .is_none());
        Ok(())
    }
}
