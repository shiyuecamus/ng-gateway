//! Engineering ingestion failures, separate from live protocol connectivity.

use std::io;

impl From<ng_gateway_sdk::engineering::declarations::DeclarationError> for crate::NGError {
    /// Adapt canonical SDK declaration failures at the host engineering boundary.
    fn from(value: ng_gateway_sdk::engineering::declarations::DeclarationError) -> Self {
        match value {
            ng_gateway_sdk::engineering::declarations::DeclarationError::Invalid(reason) => {
                EngineeringError::InvalidInput(reason.into()).into()
            }
            ng_gateway_sdk::engineering::declarations::DeclarationError::Encoding(error) => {
                Self::Json(error)
            }
        }
    }
}

/// Failure before an engineering asset or configuration can be published.
#[derive(Debug, thiserror::Error)]
pub enum EngineeringError {
    /// Bytes or declarations violate the accepted XML/SCL input contract.
    #[error("invalid engineering input: {0}")]
    InvalidInput(String),
    /// The exact pinned XSD rejected the complete document.
    #[error("engineering XML schema validation failed: {0}")]
    SchemaRejected(String),
    /// A quota was exhausted before accepting more owned work.
    #[error("engineering resource exhausted: {0}")]
    Capacity(&'static str),
    /// The caller's absolute deadline expired; owners retain unfinished cleanup.
    #[error("engineering request deadline exceeded")]
    Deadline,
    /// Shutdown has fenced all new engineering mutations.
    #[error("engineering service is stopping")]
    Stopping,
    /// The external validator could not establish its required resource boundary.
    #[error("engineering validator unavailable: {0}")]
    ValidatorUnavailable(String),
    /// One of the process pipes exceeded its cumulative output quota.
    #[error("engineering validator diagnostic output exceeds its byte budget")]
    DiagnosticLimit,
    /// A content digest is absent from the durable catalog.
    #[error("engineering asset not found")]
    NotFound,
    /// Persisted metadata and immutable asset content disagree.
    #[error("engineering asset integrity failure: {0}")]
    Integrity(&'static str),
    /// A storage transaction could not complete.
    #[error("engineering catalog failure: {0}")]
    Storage(String),
    /// Named filesystem/process operation failed without losing the cause.
    #[error("engineering {operation} failed: {source}")]
    Io {
        /// Action whose ownership failed.
        operation: &'static str,
        /// Original operating-system error.
        #[source]
        source: io::Error,
    },
    /// An owned task failed; no successful partial result can be returned.
    #[error("engineering task failed: {0}")]
    Task(String),
}

impl EngineeringError {
    /// Attach a stable operation name to an I/O failure.
    pub fn io(operation: &'static str, source: io::Error) -> Self {
        Self::Io { operation, source }
    }
}
