//! Engineering ingestion failures, separate from live protocol connectivity.

use crate::error::NGError;
use ng_gateway_error::engineering::DeclarationError;
use ng_gateway_models::commissioning::Problem;
use std::{error::Error as StdError, io::Error as IoError};

impl From<DeclarationError> for NGError {
    /// Adapt declaration failures at the host engineering boundary.
    fn from(value: DeclarationError) -> Self {
        match value {
            DeclarationError::Invalid(reason) => {
                EngineeringError::InvalidInput(reason.into()).into()
            }
            DeclarationError::Encoding(error) => Self::Json(error),
        }
    }
}

/// Failure before an engineering asset or configuration can be published.
#[derive(Debug, thiserror::Error)]
pub enum EngineeringError {
    /// Bytes or declarations violate the accepted XML/SCL input contract.
    #[error("invalid engineering input: {0}")]
    InvalidInput(String),
    /// An identical effective configuration requires no preview or revision.
    #[error("the proposal does not change the installed configuration")]
    Unchanged,
    /// Closed discovery failure classification with no private credential material.
    #[error("commissioning failed ({0})")]
    Discovery(Problem),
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
    /// The isolated worker could not establish an authoritative XSD result.
    #[error("engineering validator unavailable: {0}")]
    ValidatorUnavailable(String),
    /// One of the process pipes exceeded its cumulative output quota.
    #[error("engineering validator diagnostic output exceeds its byte budget")]
    DiagnosticLimit,
    /// A row is absent from the caller's authorized scope. Never include a foreign identifier.
    #[error("{0} not found")]
    NotFound(&'static str),
    /// An immutable input or aggregate would exceed a fixed limit. A retry cannot make it fit.
    #[error("{resource} exceeds its limit ({requested} requested, maximum {maximum})")]
    Limit {
        /// Stable bounded resource name for presentation.
        resource: &'static str,
        /// Measured size in the resource's stated units.
        requested: usize,
        /// Active limit in the same units.
        maximum: usize,
    },
    /// Persisted metadata and immutable asset content disagree.
    #[error("engineering asset integrity failure: {0}")]
    Integrity(&'static str),
    /// The durable catalog could not read, validate or commit its original metadata.
    #[error("engineering catalog failure: {0}")]
    Storage(#[source] Box<dyn StdError + Send + Sync>),
    /// A persisted field cannot be mapped to or from its declared contract.
    #[error("engineering catalog field {field} failed conversion to {target}: {source}")]
    CatalogConversion {
        /// The failing field in the durable catalog.
        field: &'static str,
        /// Expected representation at the conversion boundary.
        target: &'static str,
        /// Original owned validation, serialization or numeric failure.
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
    /// Named filesystem/process operation failed without losing the cause.
    #[error("engineering {operation} failed: {source}")]
    Io {
        /// Action whose ownership failed.
        operation: &'static str,
        /// Original operating-system error.
        #[source]
        source: IoError,
    },
    /// An owned task failed; no successful partial result can be returned.
    #[error("engineering task failed: {0}")]
    Task(String),
}

impl EngineeringError {
    /// Retain the original catalog failure for diagnostics and recovery decisions.
    pub fn storage(source: impl StdError + Send + Sync + 'static) -> Self {
        Self::Storage(Box::new(source))
    }

    /// Attach the durable field and its conversion target to the exact original error.
    pub fn catalog_conversion(
        field: &'static str,
        target: &'static str,
        source: impl StdError + Send + Sync + 'static,
    ) -> Self {
        Self::CatalogConversion {
            field,
            target,
            source: Box::new(source),
        }
    }

    /// Attach a stable operation name to an I/O failure.
    pub fn io(operation: &'static str, source: IoError) -> Self {
        Self::Io { operation, source }
    }
}
