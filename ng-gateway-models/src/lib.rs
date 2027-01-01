//! Shared logical values and source observations.
#![forbid(unsafe_code)]

/// Persisted native artifact platform tags.
pub mod artifact_platform;

/// Explicit field changes for mutation commands.
pub mod change;

/// Pure collection plan descriptors and protocol capability keys.
pub mod collection;

/// Device commissioning, directory scope and source observations.
pub mod commissioning;

/// Shared control operation state and phase semantics.
pub mod broker;
pub mod control;

/// Strictly monotonic, overflow-checked runtime generations.
pub mod generation;

/// Positive persistent identifiers and independent SQLite revision domains.
pub mod identity;

/// Dense generational slot keys and fixed point scopes.
pub mod key;

/// Process run identity and confirmed publication boundaries.
pub mod lifecycle;

/// Validated windows for numbered queries.
pub mod query;

/// Source observations, freshness and clock provenance.
pub mod sample;

/// Compact state-slot revisions, provenance epochs, and quality bitflags.
pub mod snapshot;

/// Shared logical values and their backing representation.
pub mod value;
