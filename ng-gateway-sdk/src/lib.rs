pub mod admission;
pub mod allocation;
pub mod cancellation;
pub mod capability;
pub mod collection;
pub mod control;
pub mod control_operation;
pub mod delivery;
pub mod delivery_view;
pub mod engineering;
pub mod error;
#[doc(hidden)]
pub mod ffi;
pub mod ingress;
pub mod installation;
pub mod log;
#[cfg(any(test, ng_measurement))]
#[doc(hidden)]
pub mod measurement;
pub mod mqtt;
pub mod northward;
pub mod retry;
pub mod revocation;
pub mod southward;
pub mod supervision;
pub mod transform;
pub mod ui_schema;

/// Public SDK constants for loader/driver macros to reference.
///
/// These constants are embedded via build.rs and used to form export symbols
/// for dynamic driver loading gates and routing.
pub mod sdk {
    include!(concat!(env!("OUT_DIR"), "/sdk_build_identity.rs"));
}

#[cfg(test)]
#[path = "../tests/unit/allocation_windows.rs"]
mod allocation_windows;
