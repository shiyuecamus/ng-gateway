//! IEC schema assessment for one isolated invocation of the Gateway binary.
#![forbid(unsafe_code)]

#[cfg(feature = "dialect")]
pub mod dialect;
#[cfg(feature = "engine")]
pub mod engine;
#[cfg(feature = "engine")]
mod request;
pub mod wire;

#[cfg(feature = "engine")]
use request::Request;
#[cfg(feature = "engine")]
use std::{ffi::OsString, io};

/// Handle a single bounded frame. The parent retains the deadline and owns
/// termination. Arm the process heap ceiling before reading any instance bytes.
#[cfg(feature = "engine")]
pub fn run(
    arguments: impl Iterator<Item = OsString>,
    host_build: &str,
    activate: impl FnOnce(usize),
) -> i32 {
    let Some(request) = Request::parse(arguments, host_build) else {
        return wire::UNAVAILABLE;
    };
    activate(request.heap);
    request
        .execute(io::stdin().lock(), io::stdout().lock(), io::stderr().lock())
        .unwrap_or(wire::UNAVAILABLE)
}
