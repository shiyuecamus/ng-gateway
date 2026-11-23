pub mod auth;
pub mod engineering;
pub mod init;
pub mod lifecycle;
pub mod network;
pub mod rbac;
pub mod storage;
pub mod web;

use anyhow::Error as AnyhowError;
use config::ConfigError;
use init::InitContextError;
use ng_gateway_sdk::{northward::model::WritePointErrorKind, southward::codec::WriteValueError};
use sea_orm::{DbErr, TransactionError};
use serde_json::Error as SerdeJsonError;
use std::{error::Error as StdError, io::Error as IoError, num::TryFromIntError};
use storage::StorageError;
use thiserror::Error;
use tokio::{task::JoinError, time::Duration};
use web::WebError;

pub type NGResult<T, E = NGError> = anyhow::Result<T, E>;

pub mod material;
pub type WebResult<T, E = WebError> = anyhow::Result<T, E>;
pub type StorageResult<T, E = StorageError> = Result<T, E>;

#[derive(Error, Debug, Default)]
pub enum NGError {
    /// The original data domain refused receiving storage without allocating a diagnostic.
    #[error("control data admission refused")]
    DataAdmission,
    /// Validation refused the exact point write before any native dispatch.
    #[error("{reason}")]
    PointWriteRejected {
        kind: WritePointErrorKind,
        reason: &'static str,
    },
    /// The device lacks a required physical control route.
    #[error("Verify the device's physical control authority and route before control")]
    ControlRouteUnavailable,
    /// Retain the codec's actual refusal before any native control is sent.
    #[error(transparent)]
    WireWriteValue(#[from] WriteValueError),
    /// A temporary AP probe keeps primary and cleanup outcomes without allocating diagnostics.
    #[error(transparent)]
    NetworkProbe(#[from] network::ProbeFailure),
    /// Fixed AP file failures preserve native detail without allocating a late diagnostic.
    #[error(transparent)]
    ApFile(#[from] network::ApFileFault),
    /// Admitted AP change evidence retains primary, rollback and service recovery outcomes.
    #[error(transparent)]
    ApChange(#[from] network::ApChangeFailure),
    /// Original service job and independent recovery outcomes use preaccepted immutable storage.
    #[error(transparent)]
    ApService(#[from] network::ApServiceFailure),
    /// A fixed primary fault leaves its actual operation owner available for accepted rollback.
    #[error(transparent)]
    ApServiceFault(#[from] network::ApServiceFault),
    /// The original process failure reuses storage admitted before activation.
    #[error(transparent)]
    Process(#[from] lifecycle::ProcessFailure),
    /// Cancellation admission failures remain typed without allocating a wrapper.
    #[error("{0}")]
    Cancellation(#[from] ng_gateway_runtime::cancellation::CancellationError),
    /// Every failed gateway retirement stage keeps its original source.
    #[error("{0}")]
    GatewayShutdown(#[from] std::sync::Arc<lifecycle::GatewayShutdownFailure>),
    /// The original activation deadline/cancellation witness rejected work.
    #[error("{0}")]
    StartupInterrupted(#[from] lifecycle::StartupInterrupted),
    /// Keeps primary initialization and rollback failures independently typed.
    #[error("{0}")]
    ApplicationStartup(#[from] std::sync::Arc<lifecycle::StartupFailure>),
    /// Retains every failed application retirement stage and its original cause.
    #[error("{0}")]
    ApplicationShutdown(#[from] lifecycle::ApplicationShutdownFailure),
    /// Pre-transaction material compilation is independent of field activation.
    #[error("{0}")]
    Material(#[from] material::MaterialError),
    /// Engineering errors do not imply a field protocol or control failure.
    #[error("{0}")]
    Engineering(#[from] engineering::EngineeringError),
    #[error("{0}")]
    Authentication(#[from] auth::AuthError),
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
    #[error("{0}")]
    WebError(#[from] WebError),
    #[error("Driver error: {0}")]
    DriverError(String),
    #[error("Configuration error: {0}")]
    ConfigurationError(String),
    #[error("Configuration conflict: {0}")]
    ConfigurationConflict(String),
    #[error("Resource exhausted: {0}")]
    ResourceExhausted(String),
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
    ProcessState(#[from] lifecycle::ProcessStateError),
}

impl NGError {
    /// Project a Core error to the typed result carried back to the originating plugin.
    pub fn point_write_kind(&self) -> WritePointErrorKind {
        match self {
            Self::PointWriteRejected { kind, .. } => *kind,
            Self::ControlRouteUnavailable => WritePointErrorKind::InvalidState,
            Self::WireWriteValue(error) => match error {
                WriteValueError::TypeMismatch { .. } => WritePointErrorKind::TypeMismatch,
                WriteValueError::InvalidMapping(_) => WritePointErrorKind::InvalidState,
                WriteValueError::OutOfRange(_) | WriteValueError::NumericCast(_) => {
                    WritePointErrorKind::OutOfRange
                }
            },
            Self::Authentication(
                auth::AuthError::Forbidden
                | auth::AuthError::InvalidCredentials
                | auth::AuthError::InvalidSession
                | auth::AuthError::PasswordChangeRequired,
            ) => WritePointErrorKind::AccessDenied,
            Self::ResourceExhausted(_)
            | Self::DataAdmission
            | Self::Authentication(auth::AuthError::Capacity) => {
                WritePointErrorKind::ResourceExhausted
            }
            Self::ServiceUnavailable => WritePointErrorKind::NotConnected,
            Self::InvalidStateError(_) | Self::ConfigurationConflict(_) => {
                WritePointErrorKind::InvalidState
            }
            Self::ConfigurationError(_) => WritePointErrorKind::InvalidRequest,
            Self::Timeout(_) => WritePointErrorKind::QueueTimeout,
            _ => WritePointErrorKind::DriverError,
        }
    }
}

impl From<()> for NGError {
    #[inline]
    fn from(_: ()) -> Self {
        Self::default()
    }
}

impl From<String> for NGError {
    #[inline]
    fn from(e: String) -> Self {
        NGError::Msg(e)
    }
}

impl From<&str> for NGError {
    #[inline]
    fn from(e: &str) -> Self {
        NGError::Msg(e.to_string())
    }
}

impl From<&NGError> for NGError {
    #[inline]
    fn from(e: &NGError) -> Self {
        NGError::Msg(e.to_string())
    }
}

impl From<DbErr> for NGError {
    #[inline]
    fn from(e: DbErr) -> Self {
        NGError::StorageError(StorageError::DBError(e))
    }
}

impl From<TransactionError<NGError>> for NGError {
    #[inline]
    fn from(e: TransactionError<NGError>) -> Self {
        NGError::Msg(e.to_string())
    }
}

impl From<Box<dyn StdError>> for NGError {
    #[inline]
    fn from(e: Box<dyn StdError>) -> Self {
        NGError::Error(e.to_string())
    }
}

impl From<NGError> for () {
    fn from(_: NGError) {}
}

impl From<ng_gateway_sdk::capability::Error> for NGError {
    fn from(error: ng_gateway_sdk::capability::Error) -> Self {
        match error {
            ng_gateway_sdk::capability::Error::ConfigurationError(reason) => {
                Self::ConfigurationError(reason)
            }
            ng_gateway_sdk::capability::Error::ExecutionError(reason) => Self::Error(reason),
            ng_gateway_sdk::capability::Error::ServiceUnavailable => Self::ServiceUnavailable,
            ng_gateway_sdk::capability::Error::Timeout(duration) => Self::Timeout(duration),
            ng_gateway_sdk::capability::Error::ResourceExhausted { resource } => {
                Self::ResourceExhausted(resource.into())
            }
        }
    }
}

#[cfg(test)]
mod point_write_error_tests {
    use super::*;

    #[test]
    fn core_write_rejection_keeps_the_original_category() {
        let known = NGError::PointWriteRejected {
            kind: WritePointErrorKind::NotWritable,
            reason: "not writable",
        };
        let generic = NGError::ConfigurationError("not writable".into());
        let denied = NGError::Authentication(auth::AuthError::Forbidden);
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
