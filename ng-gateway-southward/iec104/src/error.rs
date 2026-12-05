use anyhow::Error as AnyhowError;
use ng_gateway_sdk::{cancellation::CancellationError, error::DriverError};
use ng_proto_iec104::{
    asdu::{Error as AsduError, OwnedError},
    command::Error as CommandError,
    interrogation::Error as InterrogationError,
    time::Error as TimeError,
};
use std::{io::Error as IoError, time::Duration};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    /// Native cancellation storage refusal and invalid hierarchy remain distinct.
    #[error(transparent)]
    Cancellation(#[from] CancellationError),
    /// Native owned ASDU conversion retains its original request/application cause.
    #[error(transparent)]
    OwnedAsdu(#[from] OwnedError),
    #[error(transparent)]
    Asdu(#[from] AsduError),
    #[error(transparent)]
    Command(#[from] CommandError),
    #[error(transparent)]
    Interrogation(#[from] InterrogationError),
    #[error(transparent)]
    Time(#[from] TimeError),
    #[error("I/O error: {0}")]
    Io(#[from] IoError),
    #[error("connect timeout")]
    ErrConnectTimeout,

    #[error("Invalid frame")]
    ErrInvalidFrame,

    #[error("send request timed out")]
    ErrSendRequestTimeout,

    #[error("send request cancelled")]
    ErrSendRequestCancelled,

    /// Queue admission or the unsent backlog exceeded its configured bound.
    #[error("outbound control queue or byte budget is full")]
    ErrControlQueueFull,
    /// An earlier physical command or read service still owns this application key.
    #[error("IEC104 application target has an unresolved request on this association")]
    ErrApplicationTargetBusy,
    /// Read-service retention has a distinct count/byte allowance from physical commands.
    #[error("IEC104 retained interrogation count or byte budget is full")]
    ErrInterrogationCapacity,
    /// A request may already have been written; only its original owner can clear the fence.
    #[error("IEC104 interrogation deadline expired without application completion")]
    ErrInterrogationTimeout,
    /// Caller cancellation is distinct from peer rejection and positive completion.
    #[error("IEC104 interrogation wait cancelled without application completion")]
    ErrInterrogationCancelled,
    /// Association teardown proved that this queued item never crossed its writer gate.
    #[error("IEC104 association closed before this command's writer was claimed")]
    ErrControlNotSent,
    /// The complete APDU cannot be represented by IEC104 framing.
    #[error("ASDU exceeds the maximum APDU size")]
    ErrFrameTooLarge,
    /// The writer claimed this operation; a complete local write is unconfirmed.
    /// If still writing, the association is discarded rather than flushed later.
    #[error("control deadline reached after writer admission")]
    ErrControlWriteTimeout,
    /// The writer claimed this operation before cancellation; completion is uncertain.
    /// If still writing, the association is discarded rather than flushed later.
    #[error("control cancelled after writer admission")]
    ErrControlWriteCancelled,

    #[error("IEC104 association is closed")]
    ErrUseClosedConnection,
    #[error("IEC104 data transfer is inactive")]
    ErrNotActive,

    #[error(transparent)]
    ErrAnyHow(#[from] AnyhowError),
}

/// Preserve operational read-service failures at the SDK observation boundary.
impl From<Error> for DriverError {
    fn from(error: Error) -> Self {
        match error {
            Error::Cancellation(CancellationError::Capacity) => Self::ResourceExhausted {
                resource: "IEC104 native cancellation storage".into(),
            },
            Error::Cancellation(cause) => Self::ConfigurationError(cause.to_string()),
            Error::ErrInterrogationCapacity
            | Error::ErrControlQueueFull
            | Error::ErrApplicationTargetBusy => Self::ResourceExhausted {
                resource: error.to_string(),
            },
            Error::ErrInterrogationTimeout
            | Error::ErrSendRequestTimeout
            | Error::ErrControlWriteTimeout
            | Error::ErrConnectTimeout => Self::Timeout(Duration::ZERO),
            Error::ErrUseClosedConnection
            | Error::ErrNotActive
            | Error::ErrInterrogationCancelled
            | Error::ErrSendRequestCancelled
            | Error::ErrControlWriteCancelled
            | Error::ErrControlNotSent
            | Error::Io(_) => Self::ServiceUnavailable,
            Error::Interrogation(_)
            | Error::Command(_)
            | Error::Asdu(_)
            | Error::Time(_)
            | Error::ErrFrameTooLarge => Self::ConfigurationError(error.to_string()),
            other => Self::ExecutionError(other.to_string()),
        }
    }
}
