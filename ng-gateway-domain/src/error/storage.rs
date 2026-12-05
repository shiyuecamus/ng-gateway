use super::NGError;
use std::{error::Error as StdError, sync::Arc};
use thiserror::Error;
use uuid::Uuid;

/// The durable writer refused admission, expired queued work or lost confirmation.
#[derive(Debug, Clone, Error)]
pub enum WriterError {
    #[error("database writer admission is full")]
    Capacity,
    #[error("database write exceeds its command budget")]
    TooLarge,
    #[error("database write expired before execution")]
    Expired,
    #[error("database writer is unavailable")]
    Unavailable,
    #[error("database write {operation_id} was not committed: {cause}")]
    RolledBack {
        operation_id: Uuid,
        #[source]
        cause: Arc<dyn StdError + Send + Sync>,
    },
    #[error("database commit is unconfirmed for operation {operation_id}")]
    CommitUnknown {
        operation_id: Uuid,
        #[source]
        cause: Arc<dyn StdError + Send + Sync>,
    },
    #[error("database transaction failed")]
    TransactionRollback {
        operation_id: Uuid,
        #[source]
        failure: Arc<TransactionRollbackFailure>,
    },
    #[error("database write {operation_id} failed and rollback was not confirmed")]
    RollbackUnconfirmed {
        operation_id: Uuid,
        #[source]
        failure: Arc<TransactionRollbackFailure>,
    },
}

impl From<WriterError> for NGError {
    fn from(error: WriterError) -> Self {
        StorageError::Writer(error).into()
    }
}

#[derive(Error, Debug, Default)]
pub enum StorageError {
    /// Preserve writer refusal or uncertain commit identity across repository ports.
    #[error(transparent)]
    Writer(#[from] WriterError),
    #[error("database unavailable")]
    #[default]
    StorageUnavailable,

    #[error("database error: `{0}`")]
    DBError(#[source] Box<dyn StdError + Send + Sync>),

    /// A database trigger or unexpected execution path changed the declared mutation footprint.
    #[error("{entity} mutation expected {expected} rows but affected {affected}")]
    UnexpectedMutationCount {
        entity: &'static str,
        expected: u64,
        affected: u64,
    },

    #[error("entity not found: {0}")]
    EntityNotFound(String),
}

impl StorageError {
    /// Retain the concrete persistence failure for diagnostics at the owner.
    pub fn database(cause: impl StdError + Send + Sync + 'static) -> Self {
        Self::DBError(Box::new(cause))
    }
}

/// Keeps the first failure in the source chain and the rollback error alongside it.
#[derive(Debug, Error)]
#[error("database transaction failed")]
pub struct TransactionRollbackFailure {
    /// Original operation failure.
    #[source]
    pub primary: Arc<dyn StdError + Send + Sync>,
    /// Error from finalizing the failed transaction.
    pub rollback: Arc<dyn StdError + Send + Sync>,
}
