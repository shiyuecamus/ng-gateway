//! Bounded payload transformation and stream routing for built-in northward transports.
#![forbid(unsafe_code)]

pub mod codec;
pub mod downlink;
pub mod mapping;
#[cfg(ng_measurement)]
pub mod observation;
pub mod payload;
pub mod template;
