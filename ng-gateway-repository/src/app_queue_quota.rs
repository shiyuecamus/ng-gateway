//! One durable idempotency record for each versioned app queue change.

use chrono::Utc;
use ng_gateway_error::{storage::StorageError, NGError, NGResult};
use ng_gateway_models::domain::resource_quota::{
    northward_app_queue::{
        AppQueueQuotaChangeRequest, AppQueueQuotaEdit, AppQueueQuotaPhase, AppQueueQuotaReceipt,
    },
    QuotaAmount,
};
use ng_gateway_sdk::northward::model::QueuePolicy;
use sea_orm::{ConnectionTrait, DatabaseBackend, QueryResult, Statement, Value};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_RECORDS: i64 = 4096;
const COLUMNS: &str = "operation_id, request_id, app_id, desired_revision, phase, intent, applied_owner, created_at_ms, updated_at_ms";

#[derive(Deserialize, Serialize)]
struct Intent {
    edit: AppQueueQuotaEdit,
    desired: QueuePolicy,
}

/// Original authorized edit, exact applied policy, and its durable scope receipt.
pub struct AppQueueQuotaRecord {
    receipt: AppQueueQuotaReceipt,
    desired: QueuePolicy,
}

impl AppQueueQuotaRecord {
    /// Read the same operation by the authenticated caller's original request key.
    pub async fn by_request(
        db: &impl ConnectionTrait,
        app_id: i32,
        actor_id: i32,
        request_id: Uuid,
    ) -> NGResult<Option<Self>> {
        Self::read(
            db,
            "app_id=? AND actor_id=? AND request_id=?",
            vec![
                app_id.into(),
                actor_id.into(),
                request_id.to_string().into(),
            ],
        )
        .await
    }

    /// Read a receipt within the same app and original caller.
    pub async fn by_operation(
        db: &impl ConnectionTrait,
        app_id: i32,
        actor_id: i32,
        operation_id: Uuid,
    ) -> NGResult<Option<Self>> {
        Self::read(
            db,
            "app_id=? AND actor_id=? AND operation_id=?",
            vec![
                app_id.into(),
                actor_id.into(),
                operation_id.to_string().into(),
            ],
        )
        .await
    }

    /// Commit this record in the same transaction as the original app CAS.
    pub async fn register(
        db: &impl ConnectionTrait,
        app_id: i32,
        actor_id: i32,
        request: AppQueueQuotaChangeRequest,
        desired_revision: QuotaAmount,
        desired: QueuePolicy,
    ) -> NGResult<Self> {
        if app_id <= 0 || actor_id <= 0 || request.request_id.is_nil() {
            return Err(NGError::ConfigurationError(
                "Invalid app queue request identity".into(),
            ));
        }
        let revision = i64::try_from(desired_revision.0)
            .ok()
            .filter(|value| *value > 1)
            .ok_or_else(invalid_record)?;
        if request.edit.expected_revision.0.checked_add(1) != Some(desired_revision.0) {
            return Err(invalid_record());
        }
        let operation_id = Uuid::new_v4();
        let now = Utc::now().timestamp_millis().max(1);
        let intent = serde_json::to_string(&Intent {
            edit: request.edit,
            desired,
        })
        .map_err(|_| invalid_record())?;
        let inserted = db.execute_raw(statement(
            "INSERT INTO app_queue_quota_change
                (operation_id,request_id,actor_id,app_id,desired_revision,phase,intent,created_at_ms,updated_at_ms)
             SELECT ?,?,?,?,?,1,?,?,?
             WHERE (SELECT COUNT(*) FROM app_queue_quota_change) < ?",
            vec![
                operation_id.to_string().into(),
                request.request_id.to_string().into(),
                actor_id.into(),
                app_id.into(),
                revision.into(),
                intent.into(),
                now.into(),
                now.into(),
                MAX_RECORDS.into(),
            ],
        )).await.map_err(StorageError::from)?;
        if inserted.rows_affected() != 1 {
            return Err(NGError::ResourceExhausted(
                "App queue configuration history".into(),
            ));
        }
        Ok(Self {
            receipt: AppQueueQuotaReceipt {
                operation_id,
                request_id: request.request_id,
                app_id,
                edit: request.edit,
                desired_revision,
                phase: AppQueueQuotaPhase::DesiredCommitted,
                applied_owner_id: None,
                created_at_ms: QuotaAmount(now as u64),
                updated_at_ms: QuotaAmount(now as u64),
            },
            desired,
        })
    }

    /// The original captured scope receipt without configuration or credentials.
    pub fn receipt(&self) -> AppQueueQuotaReceipt {
        self.receipt
    }

    /// Exact full desired policy needed to match any later boot observation.
    pub fn desired(&self) -> QueuePolicy {
        self.desired
    }

    /// Record terminal evidence once. A failure cannot undo the app's saved revision.
    pub async fn settle(
        self,
        db: &impl ConnectionTrait,
        phase: AppQueueQuotaPhase,
        owner: Option<Uuid>,
    ) -> NGResult<()> {
        if phase == AppQueueQuotaPhase::DesiredCommitted
            || owner.is_some() != (phase == AppQueueQuotaPhase::Applied)
            || owner.is_some_and(|value| value.is_nil())
        {
            return Err(invalid_record());
        }
        let changed = db
            .execute_raw(statement(
                "UPDATE app_queue_quota_change
                SET phase=?,applied_owner=?,updated_at_ms=MAX(updated_at_ms,?)
             WHERE operation_id=? AND phase=1",
                vec![
                    (phase as i32).into(),
                    owner.map(|value| value.to_string()).into(),
                    Utc::now().timestamp_millis().into(),
                    self.receipt.operation_id.to_string().into(),
                ],
            ))
            .await
            .map_err(StorageError::from)?;
        if changed.rows_affected() != 1 {
            return Err(invalid_record());
        }
        Ok(())
    }

    async fn read(
        db: &impl ConnectionTrait,
        predicate: &'static str,
        arguments: Vec<Value>,
    ) -> NGResult<Option<Self>> {
        let data = db
            .query_one_raw(statement(
                format!("SELECT {COLUMNS} FROM app_queue_quota_change WHERE {predicate}"),
                arguments,
            ))
            .await
            .map_err(StorageError::from)?;
        data.map(Self::from_row).transpose()
    }

    fn from_row(row: QueryResult) -> NGResult<Self> {
        let phase = match row
            .try_get::<i32>("", "phase")
            .map_err(StorageError::from)?
        {
            1 => AppQueueQuotaPhase::DesiredCommitted,
            2 => AppQueueQuotaPhase::Applied,
            3 => AppQueueQuotaPhase::SavedDisabled,
            4 => AppQueueQuotaPhase::ApplyFailed,
            5 => AppQueueQuotaPhase::AuthorityChanged,
            6 => AppQueueQuotaPhase::VerificationPending,
            _ => return Err(invalid_record()),
        };
        let intent: Intent = serde_json::from_str(
            &row.try_get::<String>("", "intent")
                .map_err(StorageError::from)?,
        )
        .map_err(|_| invalid_record())?;
        intent.desired.validate().map_err(|_| invalid_record())?;
        let amount = |column| {
            row.try_get::<i64>("", column)
                .map_err(StorageError::from)
                .map_err(NGError::from)
                .and_then(|value| {
                    u64::try_from(value)
                        .map(QuotaAmount)
                        .map_err(|_| invalid_record())
                })
        };
        let uuid = |value: &str| {
            Uuid::parse_str(value)
                .ok()
                .filter(|id| !id.is_nil())
                .ok_or_else(invalid_record)
        };
        let operation_id = uuid(
            &row.try_get::<String>("", "operation_id")
                .map_err(StorageError::from)?,
        )?;
        let request_id = uuid(
            &row.try_get::<String>("", "request_id")
                .map_err(StorageError::from)?,
        )?;
        let app_id = row
            .try_get::<i32>("", "app_id")
            .map_err(StorageError::from)?;
        let desired_revision = amount("desired_revision")?;
        let owner = row
            .try_get::<Option<String>>("", "applied_owner")
            .map_err(StorageError::from)?
            .as_deref()
            .map(uuid)
            .transpose()?;
        let created_at_ms = amount("created_at_ms")?;
        let updated_at_ms = amount("updated_at_ms")?;
        if app_id <= 0
            || intent.edit.expected_revision.0.checked_add(1) != Some(desired_revision.0)
            || owner.is_some() != (phase == AppQueueQuotaPhase::Applied)
            || created_at_ms.0 == 0
            || updated_at_ms.0 < created_at_ms.0
        {
            return Err(invalid_record());
        }
        Ok(Self {
            receipt: AppQueueQuotaReceipt {
                operation_id,
                request_id,
                app_id,
                edit: intent.edit,
                desired_revision,
                phase,
                applied_owner_id: owner,
                created_at_ms,
                updated_at_ms,
            },
            desired: intent.desired,
        })
    }
}

fn statement(sql: impl Into<String>, values: Vec<Value>) -> Statement {
    Statement::from_sql_and_values(DatabaseBackend::Sqlite, sql, values)
}

fn invalid_record() -> NGError {
    NGError::InvalidStateError("Invalid app queue configuration journal".into())
}
