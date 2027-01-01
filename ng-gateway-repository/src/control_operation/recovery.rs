//! Atomic startup recovery over the repository's installed SQLite pool.

use super::{append, begin_write, journal::Journal, required, statement, ControlError};
use crate::writer::{SqliteWriter, WriteAdmission, WriteClass, WriteCommand, WriteCommit};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    domain::control::ControlTransition,
    error::{storage::StorageError, NGError, NGResult},
    ports::control_recovery::{ControlRecoveryStore, RecoverySummary},
};
use ng_gateway_models::control::state::ControlOperationState;
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use sea_orm::{ConnectionTrait, DatabaseConnection};
use std::sync::Arc;

/// Own the pool used to recover control state before the host can dispatch.
pub(crate) struct SqliteControlRecovery {
    writer: Arc<SqliteWriter>,
}

impl SqliteControlRecovery {
    /// Bind startup recovery to the installed pool.
    pub(crate) fn new(writer: Arc<SqliteWriter>) -> Self {
        Self { writer }
    }
}

#[async_trait]
impl ControlRecoveryStore for SqliteControlRecovery {
    async fn recover_after_restart(
        &self,
        now: DateTime<Utc>,
        receiving: &Shared<DataLease>,
    ) -> NGResult<RecoverySummary> {
        let maximum = self.writer.recovery_batch();
        let mut total = RecoverySummary::default();
        let mut after = String::new();
        loop {
            let (batch, last) = self
                .writer
                .submit(
                    WriteAdmission {
                        class: WriteClass::Completion,
                        bytes: after.capacity(),
                        work: maximum.max(1),
                        deadline: None,
                    },
                    || {
                        Ok(Recover {
                            now,
                            after,
                            maximum,
                            receiving: receiving.clone(),
                        })
                    },
                )
                .await
                .map_err(|error: ControlError| match error {
                    ControlError::Database(cause) => NGError::from(StorageError::database(cause)),
                    other => other.into_received_error(receiving),
                })?;
            total.cancelled += batch.cancelled;
            total.expired += batch.expired;
            total.indeterminate += batch.indeterminate;
            match last {
                Some(cursor) => after = cursor,
                None => return Ok(total),
            }
        }
    }
}

struct Recover {
    after: String,
    maximum: usize,
    now: DateTime<Utc>,
    receiving: Shared<DataLease>,
}

#[async_trait]
impl WriteCommand for Recover {
    type Output = (RecoverySummary, Option<String>);
    type Error = ControlError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<Self::Output, Self::Error> {
        let Self {
            now,
            after,
            maximum,
            receiving,
        } = self;
        let receiving = &receiving;
        let transaction = begin_write(db).await?;
        let result: Result<_, ControlError> = async {
        let rows = transaction
                .query_all_raw(statement(
                    "SELECT operation_id FROM control_operation WHERE state IN ('registered','dispatching','selected','releasePending','awaitingTermination') AND operation_id > ? ORDER BY operation_id LIMIT ?",
                    vec![after.into(), (maximum as i64).into()],
                ))
                .await?;
        let mut summary = RecoverySummary::default();
        let mut last = None;
        for row in rows {
            let id = row.try_get::<String>("", "operation_id")?;
            let stored = required(&transaction, super::uuid(&id)?).await?;
            last = Some(id);
            let state = match stored.operation.state {
                ControlOperationState::Registered if stored.operation.deadline <= now => {
                    summary.expired += 1;
                    ControlOperationState::Expired
                }
                ControlOperationState::Registered => {
                    summary.cancelled += 1;
                    ControlOperationState::Cancelled
                }
                _ => {
                    summary.indeterminate += 1;
                    ControlOperationState::Indeterminate
                }
            };
            append(
                &transaction,
                &Journal::from(&stored),
                ControlTransition {
                    state,
                    reason: "Process restarted; no automatic control retransmission".into(),
                    evidence: None,
                },
                None,
                stored.operation.phase,
                now,
                receiving,
            )
            .await?;
        }

        Ok((summary, last))
        }.await;
        commit.conclude(transaction, result).await
    }
}
