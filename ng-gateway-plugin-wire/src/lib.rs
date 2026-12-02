//! Transport-independent wire types shared by NG Gateway plugins.
#![forbid(unsafe_code)]

/// The tagged JSON envelope and its borrowed serialization view.
pub mod envelope;

/// Typed requests and replies for app-scoped host extension storage.
pub mod extension;
