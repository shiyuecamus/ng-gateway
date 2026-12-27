//! Shared physical authority, operation states and phase grants.

/// Physical authority identity and its bounded exclusion footprint.
pub mod binding;

/// Canonical object-bound OPC UA Method declarations.
pub mod method;

/// Independently granted phases of a physical control.
pub mod phase;

/// Live invocation identity and cancellation registration.
pub mod runtime;

/// Durable operation state and permitted transitions.
pub mod state;

/// Shared write validation errors and outcome categories.
pub mod write;
