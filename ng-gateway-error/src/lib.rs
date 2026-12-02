//! Stable failure contracts shared by Gateway hosts and native extensions.
#![forbid(unsafe_code)]

/// Capability observation failures.
pub mod capability;
/// Classifications attached to control outcomes.
pub mod control;
/// Errors reporting invalid or unencodable engineering declarations.
pub mod engineering;
