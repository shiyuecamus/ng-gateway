//! Shared logical write validation and rejection categories.

use crate::value::{data_type::DataType, NGValueCastError};
use ng_gateway_error::control::WritePointErrorKind;
use thiserror::Error;

/// A write value rejected before the wire payload is constructed.
#[derive(Debug, Error)]
pub enum WriteValueError {
    /// The supplied value has the wrong declared logical type.
    #[error("Write value requires {expected:?}, received {actual:?}")]
    TypeMismatch {
        /// Configured logical type.
        expected: DataType,
        /// Supplied value type.
        actual: DataType,
    },
    /// The configured transform or type pair cannot encode this class of values.
    #[error("{0}")]
    InvalidMapping(&'static str),
    /// The input cannot be represented by a single valid wire value.
    #[error("{0}")]
    OutOfRange(&'static str),
    /// Numeric coercion could not represent an already type-checked logical value.
    #[error(transparent)]
    NumericCast(#[from] NGValueCastError),
}

impl WriteValueError {
    /// Report the stable control classification of an unencoded write value.
    pub fn kind(&self) -> WritePointErrorKind {
        match self {
            Self::TypeMismatch { .. } => WritePointErrorKind::TypeMismatch,
            Self::InvalidMapping(_) => WritePointErrorKind::InvalidState,
            Self::OutOfRange(_) | Self::NumericCast(_) => WritePointErrorKind::OutOfRange,
        }
    }
}
