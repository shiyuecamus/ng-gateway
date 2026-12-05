//! One durable idempotency record for each versioned app queue change.

use super::AppRepository;
use crate::{
    persistence::{
        app::{ActiveModel, Column as AppColumn, Entity as App},
        app_configuration::AppConfigurationRepository,
        configuration_state::ConfigurationState,
        integer_enum::Status,
    },
    writer::{WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use chrono::Utc;
use ng_gateway_domain::{
    domain::{
        configuration::ConfigurationState as DomainState,
        resource_quota::{
            northward_app_queue::{
                AppQueueQuotaChangeRequest, AppQueueQuotaEdit, AppQueueQuotaPhase,
                AppQueueQuotaReceipt, StoredAppQueueQuota,
            },
            QuotaAmount,
        },
    },
    error::{storage::StorageError, NGError, NGResult},
    ports::app::{
        AppQueueAuthority, AppQueueCommit, AppQueueKey, AppQueueReader, AppQueueScope,
        AppQueueStatus, AppQueueStore,
    },
};
use ng_gateway_sdk::northward::model::QueuePolicy;
use sea_orm::{
    ActiveValue::Set, ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait,
    FromQueryResult, QueryResult, QuerySelect, Statement, TransactionTrait, Value,
};
use serde::{Deserialize, Serialize};
use serde_json::Value as SerdeJsonValue;
use uuid::Uuid;

const MAX_RECORDS: i64 = 4096;
const COLUMNS: &str = "operation_id, request_id, app_id, desired_revision, phase, intent, applied_owner, created_at_ms, updated_at_ms";

#[derive(Deserialize, Serialize)]
struct Intent {
    edit: AppQueueQuotaEdit,
    desired: QueuePolicy,
}

/// Original authorized edit, exact applied policy, and its durable scope receipt.
struct AppQueueQuotaRecord {
    receipt: AppQueueQuotaReceipt,
    desired: QueuePolicy,
}

impl AppQueueQuotaRecord {
    async fn lookup(
        db: &impl ConnectionTrait,
        scope: AppQueueScope,
        key: AppQueueKey,
    ) -> NGResult<Option<Self>> {
        let (predicate, id) = match key {
            AppQueueKey::Request(id) => ("app_id=? AND actor_id=? AND request_id=?", id),
            AppQueueKey::Operation(id) => ("app_id=? AND actor_id=? AND operation_id=?", id),
        };
        Self::read(
            db,
            predicate,
            vec![
                scope.app_id.into(),
                scope.actor_id.into(),
                id.to_string().into(),
            ],
        )
        .await
    }

    /// Commit this record in the same transaction as the original app CAS.
    async fn register(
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
        )).await.map_err(StorageError::database)?;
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

    /// Record terminal evidence once. A failure cannot undo the app's saved revision.
    async fn settle(
        db: &impl ConnectionTrait,
        operation_id: Uuid,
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
                    operation_id.to_string().into(),
                ],
            ))
            .await
            .map_err(StorageError::database)?;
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
            .map_err(StorageError::database)?;
        data.map(Self::from_row).transpose()
    }

    fn from_row(row: QueryResult) -> NGResult<Self> {
        let phase = match row
            .try_get::<i32>("", "phase")
            .map_err(StorageError::database)?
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
                .map_err(StorageError::database)?,
        )
        .map_err(|_| invalid_record())?;
        intent.desired.validate().map_err(|_| invalid_record())?;
        let amount = |column| {
            row.try_get::<i64>("", column)
                .map_err(StorageError::database)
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
                .map_err(StorageError::database)?,
        )?;
        let request_id = uuid(
            &row.try_get::<String>("", "request_id")
                .map_err(StorageError::database)?,
        )?;
        let app_id = row
            .try_get::<i32>("", "app_id")
            .map_err(StorageError::database)?;
        let desired_revision = amount("desired_revision")?;
        let owner = row
            .try_get::<Option<String>>("", "applied_owner")
            .map_err(StorageError::database)?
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

#[derive(FromQueryResult)]
struct AppQueueRow {
    id: i32,
    queue_policy: SerdeJsonValue,
    status: Status,
    desired_revision: i64,
    applied_revision: Option<i64>,
    configuration_state: ConfigurationState,
}

impl TryFrom<AppQueueRow> for StoredAppQueueQuota {
    type Error = NGError;

    fn try_from(row: AppQueueRow) -> NGResult<Self> {
        let revision = |value| {
            u64::try_from(value)
                .ok()
                .filter(|revision| *revision > 0)
                .map(QuotaAmount)
                .ok_or_else(|| NGError::InvalidStateError("Invalid stored app revision".into()))
        };
        let desired_revision = revision(row.desired_revision)?;
        let applied_revision = row.applied_revision.map(revision).transpose()?;
        if applied_revision.is_some_and(|applied| applied.0 > desired_revision.0)
            || (matches!(
                row.configuration_state,
                ConfigurationState::Active | ConfigurationState::Disabled
            ) && applied_revision != Some(desired_revision))
        {
            return Err(NGError::InvalidStateError(
                "Incoherent stored app queue revisions".into(),
            ));
        }
        let policy = QueuePolicy::deserialize(&row.queue_policy)
            .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
        policy
            .validate()
            .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
        Ok(Self {
            app_id: row.id,
            desired_revision,
            applied_revision,
            enabled: row.status == Status::Enabled,
            state: row.configuration_state.into(),
            policy,
        })
    }
}

async fn source(db: &impl ConnectionTrait, app_id: i32) -> NGResult<Option<StoredAppQueueQuota>> {
    App::find_by_id(app_id)
        .select_only()
        .columns([
            AppColumn::Id,
            AppColumn::QueuePolicy,
            AppColumn::Status,
            AppColumn::DesiredRevision,
            AppColumn::AppliedRevision,
            AppColumn::ConfigurationState,
        ])
        .into_model::<AppQueueRow>()
        .one(db)
        .await
        .map_err(StorageError::database)?
        .map(StoredAppQueueQuota::try_from)
        .transpose()
}

#[async_trait]
impl AppQueueReader for AppRepository {
    async fn source(&self, app_id: i32) -> NGResult<Option<StoredAppQueueQuota>> {
        source(&self.db, app_id).await
    }

    async fn status(
        &self,
        scope: AppQueueScope,
        key: AppQueueKey,
    ) -> NGResult<Option<AppQueueStatus>> {
        let Some(record) = AppQueueQuotaRecord::lookup(&self.db, scope, key).await? else {
            return Ok(None);
        };
        let receipt = record.receipt;
        let current = source(&self.db, receipt.app_id).await?.filter(|source| {
            source.enabled
                && source.state == DomainState::Active
                && source.desired_revision == receipt.desired_revision
                && source.applied_revision == Some(receipt.desired_revision)
                && source.policy == record.desired
        });
        Ok(Some(AppQueueStatus { receipt, current }))
    }
}

#[async_trait]
impl AppQueueStore for AppRepository {
    async fn commit(
        &self,
        scope: AppQueueScope,
        request: AppQueueQuotaChangeRequest,
        check: AppQueueAuthority,
    ) -> NGResult<Option<AppQueueCommit>> {
        let deadline = check.request.deadline();
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Application,
                    bytes: 0,
                    work: 4,
                    deadline,
                },
                || {
                    Ok(ChangeQueue {
                        scope,
                        request,
                        check,
                    })
                },
            )
            .await
    }

    async fn settle(
        &self,
        committed: AppQueueCommit,
        phase: AppQueueQuotaPhase,
        owner: Option<Uuid>,
    ) -> NGResult<()> {
        let operation = committed.receipt().operation_id;
        self.writer
            .submit(
                WriteAdmission {
                    class: WriteClass::Completion,
                    bytes: 0,
                    work: 1,
                    deadline: None,
                },
                || {
                    Ok(Settle {
                        operation,
                        phase,
                        owner,
                    })
                },
            )
            .await
    }
}

struct ChangeQueue {
    scope: AppQueueScope,
    request: AppQueueQuotaChangeRequest,
    check: AppQueueAuthority,
}

#[async_trait]
impl WriteCommand for ChangeQueue {
    type Output = Option<AppQueueCommit>;
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<Self::Output> {
        let Self {
            scope,
            request,
            check,
        } = self;
        let transaction = db.begin().await.map_err(StorageError::database)?;
        let result: NGResult<_> = async {
            if let Some(previous) = AppQueueQuotaRecord::lookup(
                &transaction,
                scope,
                AppQueueKey::Request(request.request_id),
            )
            .await?
            {
                if previous.receipt.edit != request.edit {
                    return Err(NGError::ConfigurationConflict(
                        "App queue request ID was already used for another edit".into(),
                    ));
                }
                return Ok(None);
            }
            let current = source(&transaction, scope.app_id)
                .await?
                .ok_or_else(|| NGError::ConfigurationError("Northward app is missing".into()))?;
            let desired = current.propose(request.edit)?;
            let model = ActiveModel {
                id: Set(scope.app_id),
                queue_policy: Set(serde_json::to_value(desired).map_err(|_| {
                    NGError::InvalidStateError("Cannot encode the validated queue policy".into())
                })?),
                ..Default::default()
            };
            let updated = AppConfigurationRepository::advance(
                &transaction,
                model,
                current.desired_revision.0,
            )
            .await?;
            let revision = updated
                .validate_configuration()
                .map_err(|error| NGError::InvalidStateError(error.to_string()))?;
            let record = AppQueueQuotaRecord::register(
                &transaction,
                scope.app_id,
                scope.actor_id,
                request,
                QuotaAmount(revision),
                desired,
            )
            .await?;
            check.check()?;

            let activation = AppRepository::activation(updated, revision);
            Ok(Some(AppQueueCommit::new(
                record.receipt,
                activation,
                desired,
            )))
        }
        .await;
        commit.conclude(transaction, result).await
    }
}

struct Settle {
    operation: Uuid,
    phase: AppQueueQuotaPhase,
    owner: Option<Uuid>,
}
#[async_trait]
impl WriteCommand for Settle {
    type Output = ();
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<()> {
        let tx = db.begin().await.map_err(StorageError::database)?;
        let result = AppQueueQuotaRecord::settle(&tx, self.operation, self.phase, self.owner).await;
        commit.conclude(tx, result).await
    }
}
