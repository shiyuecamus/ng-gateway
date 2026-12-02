//! Atomic startup recovery over the repository's installed SQLite pool.

use super::{append, begin_write, operation_from_row, statement, ControlError};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    domain::control::ControlTransition,
    error::{storage::StorageError, NGResult},
    ports::control_recovery::{ControlRecoveryStore, RecoverySummary},
};
use ng_gateway_models::control::state::ControlOperationState;
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use sea_orm::{ConnectionTrait, DatabaseConnection};

/// Own the pool used to recover control state before the host can dispatch.
pub(crate) struct SqliteControlRecovery {
    db: DatabaseConnection,
}

impl SqliteControlRecovery {
    /// Bind startup recovery to the installed pool.
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

#[async_trait]
impl ControlRecoveryStore for SqliteControlRecovery {
    async fn recover_after_restart(
        &self,
        now: DateTime<Utc>,
        receiving: &Shared<DataLease>,
    ) -> NGResult<RecoverySummary> {
        let recovery: Result<RecoverySummary, ControlError> = async {
            let transaction = begin_write(&self.db).await?;
            let rows = transaction
                .query_all_raw(statement(
                    "SELECT * FROM control_operation WHERE state IN ('registered','dispatching','selected','releasePending','awaitingTermination') ORDER BY operation_id",
                    vec![],
                ))
                .await?;
            let mut summary = RecoverySummary::default();
            for row in rows {
                let stored = operation_from_row(row)?;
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
                    &stored,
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
            transaction.commit().await?;
            Ok(summary)
        }
        .await;
        recovery.map_err(|error| match error {
            ControlError::Database(cause) => StorageError::database(cause).into(),
            other => other.into_received_error(receiving),
        })
    }
}
