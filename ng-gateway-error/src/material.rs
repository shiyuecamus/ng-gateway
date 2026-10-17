//! Configuration material failures preserve admission, deadline and validation semantics.

use thiserror::Error;

/// The preparation stage never implies a field connection or control execution result.
#[derive(Debug, Error)]
pub enum MaterialError {
    /// Exact original, permission, crypto, policy or security-floor validation failed.
    #[error("Material rejected: {0}")]
    Invalid(String),
    /// Count or logical bytes cannot be admitted without releasing another owner.
    #[error("Material capacity exhausted: {0}")]
    Capacity(String),
    /// Original absolute observation authority expired; work remains owned until joined.
    #[error("Material preparation deadline exceeded")]
    Deadline,
    /// The host or required security authority cannot accept preparation.
    #[error("Material preparation is unavailable")]
    Unavailable,
    /// The native compiler failed independently of operator-supplied material validity.
    #[error("Native material compiler failed: {0}")]
    Native(String),
}
