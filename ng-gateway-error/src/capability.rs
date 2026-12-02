//! Shared capability observation failures.

use std::time::Duration;

/// Original observation failure shared by driver, plugin and host adapters.
#[derive(Debug, thiserror::Error)]
pub enum CapabilityError {
    /// A static registration is malformed or unsupported.
    #[error("Capability configuration: {0}")]
    ConfigurationError(String),
    /// Encoded output is invalid or changed during bounded serialization.
    #[error("Capability execution: {0}")]
    ExecutionError(String),
    /// Cancellation or shutdown revoked this exact observation.
    #[error("Capability observation is unavailable")]
    ServiceUnavailable,
    /// The original absolute lifetime expired.
    #[error("Capability observation timed out")]
    Timeout(Duration),
    /// The original host allocation domain refused work before allocation.
    #[error("Capability resource exhausted: {resource}")]
    ResourceExhausted {
        /// Fixed, secret-free resource diagnostic.
        resource: &'static str,
    },
}
