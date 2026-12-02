//! Network management transport contracts.

/// Protected network command bodies and route parameters.
pub mod request;
/// Observations returned by the installed network owner.
pub mod response;

#[cfg(test)]
mod wire;
