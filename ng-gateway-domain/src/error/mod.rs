use crate::error::{
    auth::AuthError,
    engineering::EngineeringError,
    lifecycle::{
        ApplicationShutdownFailure, GatewayShutdownFailure, ProcessFailure, ProcessStateError,
        StartupFailure, StartupInterrupted,
    },
    material::MaterialError,
    network::{ApChangeFailure, ApFileFault, ApServiceFailure, ApServiceFault, ProbeFailure},
    storage::WriterError,
};
use ng_gateway_runtime::cancellation::CancellationError;
use uuid::Uuid;
pub mod auth;
pub mod engineering;
pub mod init;
pub mod lifecycle;
pub mod network;
pub mod rbac;
pub mod storage;

use anyhow::{Error as AnyhowError, Result as AnyhowResult};
use config::ConfigError;
use init::InitContextError;
use network::NetworkAdmissionError;
use ng_gateway_error::{capability::CapabilityError, control::WritePointErrorKind};
use ng_gateway_models::{broker::Refusal, control::write::WriteValueError};
use serde_json::Error as SerdeJsonError;
use std::{
    error::Error as StdError,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    num::TryFromIntError,
    sync::Arc,
};
use storage::StorageError;
use thiserror::Error;
use tokio::{task::JoinError, time::Duration};

pub type NGResult<T, E = NGError> = AnyhowResult<T, E>;

pub mod material;
pub type StorageResult<T, E = StorageError> = Result<T, E>;

/// A typed policy failed validation or JSON conversion.
#[derive(Debug, Error)]
pub enum PolicyError {
    /// The requested policy falls outside its accepted domain.
    #[error("Type Error: {0}")]
    Invalid(String),
    /// The policy could not be converted to or from its wire representation.
    #[error("Json Error: {0}")]
    Json(#[from] SerdeJsonError),
}

#[derive(Error, Debug, Default)]
pub enum NGError {
    /// Definitive refusal before any new control was registered.
    #[error("broker control rejected: {0:?}")]
    BrokerRefused(Refusal),
    /// The original data domain refused receiving storage without allocating a diagnostic.
    #[error("control data admission refused")]
    DataAdmission,
    /// The stable device or member identity did not select one installed target.
    #[error("invalid control target: {0}")]
    ControlTargetRejected(&'static str),
    /// Validation refused the exact point write before any native dispatch.
    #[error("{reason}")]
    PointWriteRejected {
        kind: WritePointErrorKind,
        reason: &'static str,
    },
    /// The device lacks a required physical control route.
    #[error("Verify the device's physical control authority and route before control")]
    ControlRouteUnavailable,
    /// Retain the original request authority failure before or during native networking.
    #[error("{0}")]
    NetworkAdmission(#[from] NetworkAdmissionError),
    /// Retain the codec's actual refusal before any native control is sent.
    #[error(transparent)]
    WireWriteValue(#[from] WriteValueError),
    /// A temporary AP probe keeps primary and cleanup outcomes without allocating diagnostics.
    #[error(transparent)]
    NetworkProbe(#[from] ProbeFailure),
    /// Fixed AP file failures preserve native detail without allocating a late diagnostic.
    #[error(transparent)]
    ApFile(#[from] ApFileFault),
    /// Admitted AP change evidence retains primary, rollback and service recovery outcomes.
    #[error(transparent)]
    ApChange(#[from] ApChangeFailure),
    /// Original service job and independent recovery outcomes use preaccepted immutable storage.
    #[error(transparent)]
    ApService(#[from] ApServiceFailure),
    /// A fixed primary fault leaves its actual operation owner available for accepted rollback.
    #[error(transparent)]
    ApServiceFault(#[from] ApServiceFault),
    /// The original process failure reuses storage admitted before activation.
    #[error(transparent)]
    Process(#[from] ProcessFailure),
    /// Cancellation admission failures remain typed without allocating a wrapper.
    #[error("{0}")]
    Cancellation(#[from] CancellationError),
    /// Every failed gateway retirement stage keeps its original source.
    #[error("{0}")]
    GatewayShutdown(#[from] Arc<GatewayShutdownFailure>),
    /// The original activation deadline/cancellation witness rejected work.
    #[error("{0}")]
    StartupInterrupted(#[from] StartupInterrupted),
    /// Keeps primary initialization and rollback failures independently typed.
    #[error("{0}")]
    ApplicationStartup(#[from] Arc<StartupFailure>),
    /// Retains every failed application retirement stage and its original cause.
    #[error("{0}")]
    ApplicationShutdown(#[from] ApplicationShutdownFailure),
    /// Pre-transaction material compilation is independent of field activation.
    #[error("{0}")]
    Material(#[from] MaterialError),
    /// Engineering errors do not imply a field protocol or control failure.
    #[error("{0}")]
    Engineering(#[from] EngineeringError),
    #[error("{0}")]
    Authentication(#[from] AuthError),
    #[error("service unavailable")]
    #[default]
    ServiceUnavailable,
    #[error("read/write timeout")]
    Timeout(Duration),
    #[error("{0}")]
    JoinError(#[from] JoinError),
    #[error("{0}")]
    StdError(#[from] Box<dyn StdError + Send + Sync>),
    #[error("{0}")]
    Error(String),
    #[error("{0}")]
    IoError(#[from] IoError),
    #[error("{0}")]
    Msg(String),
    #[error("{0}")]
    Anyhow(#[from] AnyhowError),
    #[error("{0}")]
    Json(#[from] SerdeJsonError),
    #[error("{0}")]
    ConfigError(#[from] ConfigError),
    #[error("{0}")]
    TryFromIntError(#[from] TryFromIntError),
    #[error("{0}")]
    StorageError(#[from] StorageError),
    #[error("{0}")]
    InitContextError(#[from] InitContextError),
    #[error("Driver error: {0}")]
    DriverError(String),
    #[error("Configuration error: {0}")]
    ConfigurationError(String),
    /// The northward configuration owner has no free slot for another request.
    #[error("northward configuration request capacity exhausted")]
    AppConfigurationBusy,
    #[error("Configuration conflict: {0}")]
    ConfigurationConflict(String),
    #[error("Resource exhausted: {0}")]
    ResourceExhausted(String),
    /// The current resident runtime policy cannot admit another native artifact.
    #[error("{0}")]
    NativeRuntimeCapacity(String),
    #[error("Initialization error: {0}")]
    InitializationError(String),
    #[error("Shutdown error: {0}")]
    ShutdownError(String),
    #[error("Serialization error: {0}")]
    SerializationError(String),
    #[error("Deserialization error: {0}")]
    DeserializationError(String),
    #[error("Invalid state error: {0}")]
    InvalidStateError(String),
    #[error("Unknown error")]
    None,
    /// Fixed process refusals preserve their typed cause without allocating text.
    #[error(transparent)]
    ProcessState(#[from] ProcessStateError),
}

impl NGError {
    /// Identify a write whose original physical outcome must be reconciled before releasing prepared state.
    pub fn unconfirmed_write(&self) -> Option<Uuid> {
        match self {
            Self::StorageError(StorageError::Writer(
                WriterError::CommitUnknown { operation_id, .. }
                | WriterError::RollbackUnconfirmed { operation_id, .. },
            )) => Some(*operation_id),
            _ => None,
        }
    }

    /// Classify an I/O error at a native network admission boundary while keeping its source.
    pub fn network_admission(source: IoError) -> Self {
        let error = match source.kind() {
            StdErrorKind::OutOfMemory | StdErrorKind::WouldBlock => {
                NetworkAdmissionError::Capacity(source)
            }
            StdErrorKind::TimedOut => NetworkAdmissionError::Deadline(source),
            _ => NetworkAdmissionError::Unavailable(source),
        };
        Self::NetworkAdmission(error)
    }

    /// Project a Core error to the typed result carried back to the originating plugin.
    pub fn point_write_kind(&self) -> WritePointErrorKind {
        match self {
            Self::PointWriteRejected { kind, .. } => *kind,
            Self::ControlRouteUnavailable => WritePointErrorKind::InvalidState,
            Self::WireWriteValue(error) => error.kind(),
            Self::Authentication(
                AuthError::Forbidden
                | AuthError::InvalidCredentials
                | AuthError::InvalidSession
                | AuthError::PasswordChangeRequired,
            ) => WritePointErrorKind::AccessDenied,
            Self::ResourceExhausted(_)
            | Self::AppConfigurationBusy
            | Self::DataAdmission
            | Self::Authentication(AuthError::Capacity) => WritePointErrorKind::ResourceExhausted,
            Self::ServiceUnavailable => WritePointErrorKind::NotConnected,
            Self::InvalidStateError(_) | Self::ConfigurationConflict(_) => {
                WritePointErrorKind::InvalidState
            }
            Self::ControlTargetRejected(_) | Self::ConfigurationError(_) => {
                WritePointErrorKind::InvalidRequest
            }
            Self::Timeout(_) => WritePointErrorKind::QueueTimeout,
            _ => WritePointErrorKind::DriverError,
        }
    }
}

impl From<()> for NGError {
    fn from(_: ()) -> Self {
        Self::default()
    }
}

impl From<String> for NGError {
    fn from(e: String) -> Self {
        NGError::Msg(e)
    }
}

impl From<&str> for NGError {
    fn from(e: &str) -> Self {
        NGError::Msg(e.to_string())
    }
}

impl From<CapabilityError> for NGError {
    fn from(error: CapabilityError) -> Self {
        match error {
            CapabilityError::ConfigurationError(reason) => Self::ConfigurationError(reason),
            CapabilityError::ExecutionError(reason) => Self::Error(reason),
            CapabilityError::ServiceUnavailable => Self::ServiceUnavailable,
            CapabilityError::Timeout(duration) => Self::Timeout(duration),
            CapabilityError::ResourceExhausted { resource } => {
                Self::ResourceExhausted(resource.into())
            }
        }
    }
}

#[cfg(test)]
mod source_tests {
    use super::{CapabilityError, IoError, NGError, StdError, StorageError};
    use ng_gateway_error::engineering::DeclarationError;
    use std::{
        io::{ErrorKind as StdErrorKind, Result as StdResult, Write},
        time::Duration,
    };

    #[test]
    fn causes_reach_typed_sources() {
        let database = NGError::from(StorageError::database(IoError::from(
            StdErrorKind::NotFound,
        )));
        let cause = database
            .source()
            .and_then(StdError::source)
            .and_then(|error| error.downcast_ref::<IoError>())
            .map(IoError::kind);
        assert_eq!(cause, Some(StdErrorKind::NotFound));

        let original: Box<dyn StdError + Send + Sync> =
            Box::new(IoError::from(StdErrorKind::ConnectionReset));
        let error = NGError::from(original);
        let cause = error
            .source()
            .and_then(|error| error.downcast_ref::<IoError>())
            .map(IoError::kind);
        assert_eq!(cause, Some(StdErrorKind::ConnectionReset));
    }

    #[test]
    fn shared_errors_keep_host_categories_and_the_native_encoding_cause() {
        assert!(matches!(
            NGError::from(CapabilityError::ConfigurationError("binding".into())),
            NGError::ConfigurationError(reason) if reason == "binding"
        ));
        assert!(matches!(
            NGError::from(CapabilityError::ExecutionError("response".into())),
            NGError::Error(reason) if reason == "response"
        ));
        assert!(matches!(
            NGError::from(CapabilityError::ServiceUnavailable),
            NGError::ServiceUnavailable
        ));
        let deadline = Duration::from_millis(12);
        assert!(matches!(
            NGError::from(CapabilityError::Timeout(deadline)),
            NGError::Timeout(actual) if actual == deadline
        ));
        assert!(matches!(
            NGError::from(CapabilityError::ResourceExhausted { resource: "response backing" }),
            NGError::ResourceExhausted(resource) if resource == "response backing"
        ));

        struct ClosedWriter;
        impl Write for ClosedWriter {
            fn write(&mut self, _: &[u8]) -> StdResult<usize> {
                Err(StdErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> StdResult<()> {
                Ok(())
            }
        }
        let original = serde_json::to_writer(ClosedWriter, &"fixture")
            .expect_err("the documented engineering writer must refuse");
        let projected = NGError::from(DeclarationError::Encoding(original));
        assert!(matches!(
            projected,
            NGError::Json(cause) if cause.io_error_kind() == Some(StdErrorKind::BrokenPipe)
        ));
    }
}

#[cfg(test)]
mod point_write_error_tests {
    use super::*;
    use crate::error::auth::AuthError;

    #[test]
    fn core_write_rejection_keeps_the_original_category() {
        let known = NGError::PointWriteRejected {
            kind: WritePointErrorKind::NotWritable,
            reason: "not writable",
        };
        let generic = NGError::ConfigurationError("not writable".into());
        let denied = NGError::Authentication(AuthError::Forbidden);
        assert_eq!(known.point_write_kind(), WritePointErrorKind::NotWritable);
        assert_eq!(
            generic.point_write_kind(),
            WritePointErrorKind::InvalidRequest
        );
        assert_eq!(denied.point_write_kind(), WritePointErrorKind::AccessDenied);
        assert_eq!(
            NGError::ControlRouteUnavailable.point_write_kind(),
            WritePointErrorKind::InvalidState
        );
        assert_eq!(
            NGError::from(WriteValueError::OutOfRange("reserve")).point_write_kind(),
            WritePointErrorKind::OutOfRange
        );
    }
}
