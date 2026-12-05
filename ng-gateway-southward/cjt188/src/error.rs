//! Adapter failures retain complete native error/status facts and original stop semantics.

use ng_gateway_sdk::error::DriverError;
use ng_proto_cjt188::error::Error as NativeError;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind},
    time::Duration,
};

/// One original bus operation failed without an unowned transport or hidden retry.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Original native protocol failure.
    #[error(transparent)]
    Native(#[from] NativeError),
    /// Actual metered transport failure.
    #[error("CJ/T188 I/O: {0}")]
    Io(#[from] IoError),
    /// Queue or quiet-window expiry transferred no native transport authority.
    #[error("CJ/T188 admission deadline expired")]
    AdmissionExpired,
    /// Queued cancellation transferred no native transport authority.
    #[error("CJ/T188 admission cancelled")]
    AdmissionCancelled,
    /// The caller's original absolute budget expired.
    #[error("CJ/T188 original deadline expired")]
    Deadline,
    /// Caller or attempt cancellation retires active original transport work.
    #[error("CJ/T188 cancelled")]
    Cancelled,
    /// Original bus lease is no longer usable.
    #[error("CJ/T188 transport lease retired")]
    Retired,
    /// Native count/byte admission could not accept more work.
    #[error("CJ/T188 bounded request admission exhausted")]
    Capacity,
}
impl From<Error> for DriverError {
    fn from(error: Error) -> Self {
        match error {
            Error::AdmissionExpired | Error::Deadline | Error::Native(NativeError::Deadline) => {
                Self::Timeout(Duration::ZERO)
            }
            Error::Native(NativeError::Rejected { status }) => {
                Self::ExecutionError(format!("CJ/T188 peer ST=0x{status:04x}"))
            }
            Error::Native(error) => Self::CodecError(error.to_string()),
            Error::Io(error) if error.kind() == StdErrorKind::TimedOut => {
                Self::Timeout(Duration::ZERO)
            }
            Error::Io(error) if error.kind() == StdErrorKind::Interrupted => {
                Self::ServiceUnavailable
            }
            Error::Io(error) => Self::SessionError(error.to_string()),
            Error::Retired => Self::SessionError("CJ/T188 original transport lease retired".into()),
            Error::AdmissionCancelled | Error::Cancelled => Self::ServiceUnavailable,
            Error::Capacity => Self::ResourceExhausted {
                resource: "CJ/T188 original bus requests/bytes".into(),
            },
        }
    }
}
