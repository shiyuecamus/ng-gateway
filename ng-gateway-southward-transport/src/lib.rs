//! Native transport owners shared by the built-in southward drivers.
#![forbid(unsafe_code)]

/// Explicitly bound network establishment for authorized commissioning sessions.
pub mod isolated;
pub mod tcp;
