//! Engineering input and output contracts for management transport.

/// Immutable asset evidence and declaration preview.
pub mod asset;
pub mod browse;
pub mod comparison;
pub mod publication;
/// Management inputs before engineering authority is resolved.
pub mod request;

#[cfg(test)]
mod source_wire;
