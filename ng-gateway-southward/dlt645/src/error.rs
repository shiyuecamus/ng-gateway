//! Adapter errors retain native failures and actual transport certainty.

use ng_gateway_sdk::error::DriverError;
use ng_proto_dlt645::error::Error as NativeError;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind},
    time::Duration,
};

/// A bounded bus operation failed before or during its owned transport exchange.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Original protocol error, including the raw error information word.
    #[error(transparent)]
    Native(#[from] NativeError),
    /// Actual I/O failed; the associated lease is retired.
    #[error("DL/T645 I/O: {0}")]
    Io(#[from] IoError),
    /// Original queue/send/read deadline expired.
    #[error("DL/T645 deadline expired after {0:?}")]
    Timeout(Duration),
    /// Original caller or attempt cancellation retired active transport work.
    #[error("DL/T645 cancelled")]
    Cancelled,
    /// The exact native lease is no longer usable.
    #[error("DL/T645 transport: {0}")]
    Transport(&'static str),
    /// Count/byte admission is bounded independently of the SDK's caller limits.
    #[error("DL/T645 request admission capacity exhausted")]
    Capacity,
    /// The actual writer proves that zero native or wakeup bytes were transferred.
    #[error("DL/T645 control was not sent: {0}")]
    NotSent(String),
}

impl Error {
    /// Preserve original deadline/cancellation semantics from the actual per-poll I/O fence.
    pub fn normalize(self, cancelled: bool) -> Self {
        match self {
            Self::Io(error) if error.kind() == StdErrorKind::TimedOut => {
                Self::Timeout(Duration::ZERO)
            }
            Self::Io(error) if cancelled && error.kind() == StdErrorKind::Interrupted => {
                Self::Cancelled
            }
            other => other,
        }
    }
}
impl From<Error> for DriverError {
    fn from(error: Error) -> Self {
        match error {
            Error::Timeout(duration) => Self::Timeout(duration),
            Error::Native(NativeError::Deadline) => Self::Timeout(Duration::ZERO),
            Error::Native(NativeError::Exception { raw }) => {
                Self::ExecutionError(format!("DL/T645 peer error information word 0x{raw:02x}"))
            }
            Error::Native(error) => Self::CodecError(error.to_string()),
            Error::Io(error) => Self::SessionError(error.to_string()),
            Error::Transport(reason) => Self::SessionError(reason.into()),
            Error::Cancelled | Error::Capacity => Self::ServiceUnavailable,
            Error::NotSent(reason) => Self::ExecutionError(reason),
        }
    }
}
