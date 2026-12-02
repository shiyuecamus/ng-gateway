use super::NGError;
use std::error::Error as StdError;
use thiserror::Error;

/// Classifies cache-related errors to avoid ad-hoc strings.
#[derive(Error, Debug, Clone)]
pub enum CacheError {
    /// Value type is incompatible with the requested operation (e.g. non-integer for incr)
    #[error("cache value type incompatible: {0}")]
    ValueType(String),
    /// Operation could not initialize or persist a value atomically
    #[error("cache initialization failure: {0}")]
    Initialization(String),
    /// Unexpected internal state was encountered
    #[error("cache unexpected state: {0}")]
    Unexpected(String),
    /// Generic cache error message
    #[error("cache error: {0}")]
    Msg(String),
    /// Key does not exist or value factory returned no value
    #[error("cache key missing: {0}")]
    KeyMiss(String),
    /// TTL or expire_at was already expired or invalid
    #[error("cache ttl expired or invalid: {0}")]
    TTLExpired(String),
    /// Concurrency conflict such as NX/XX semantics violation
    #[error("cache concurrency conflict: {0}")]
    ConcurrencyConflict(String),
    /// Cache already exists
    #[error("cache already exists: {0}")]
    AlreadyExists(String),
    /// Cache not found
    #[error("cache not found: {0}")]
    NotFound(String),
}

#[derive(Error, Debug, Default)]
pub enum StorageError {
    #[error("database unavailable")]
    #[default]
    StorageUnavailable,

    #[error("database error: `{0}`")]
    DBError(#[source] Box<dyn StdError + Send + Sync>),

    /// Both the database operation and its explicit rollback failed.
    #[error("{0}")]
    TransactionRollback(#[source] Box<TransactionRollbackFailure>),

    /// A database trigger or unexpected execution path changed the declared mutation footprint.
    #[error("{entity} mutation expected {expected} rows but affected {affected}")]
    UnexpectedMutationCount {
        entity: &'static str,
        expected: u64,
        affected: u64,
    },

    #[error("entity not found: {0}")]
    EntityNotFound(String),

    /// Structured cache error kind for better classification
    #[error("{0}")]
    CacheKind(#[from] CacheError),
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
    pub primary: NGError,
    /// Error from finalizing the failed transaction.
    pub rollback: StorageError,
}
