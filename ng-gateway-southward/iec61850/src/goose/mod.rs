//! GOOSE transport ownership. No subscription capability is advertised before admission.

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod capture;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod clock;
mod projection;
pub mod receiver;

pub mod catalog;
pub mod group;
pub mod preparation;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod configuration;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod prepared;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod connector;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod runtime;
