//! Shared logical values and source observations.
#![forbid(unsafe_code)]

/// Persisted native artifact platform tags.
pub mod artifact_platform;

/// Explicit field changes for mutation commands.
pub mod change;

/// Shared control operation state and phase semantics.
pub mod control;

/// Process run identity and confirmed publication boundaries.
pub mod lifecycle;

/// Validated windows for numbered queries.
pub mod query;

/// Source observations, freshness and clock provenance.
pub mod sample;

/// Shared logical values and their backing representation.
pub mod value;
