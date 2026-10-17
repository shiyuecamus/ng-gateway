//! GOOSE wire observations and caller-clocked subscription semantics.
//!
//! Ethernet and BER decoding retain flags, timestamps and ordered values. A
//! decoded frame does not authorize a subscription or establish Current state.
//! The transport adapter owns capture interfaces and ingress admission.

pub mod binding;
pub mod source;
pub mod supervision;
pub mod wire;
