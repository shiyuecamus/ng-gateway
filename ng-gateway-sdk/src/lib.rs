pub mod bin_inspect;
pub mod capability;
pub mod collection;
pub mod control;
pub mod control_binding;
pub mod control_operation;
pub mod delivery;
pub mod engineering;
pub mod error;
#[doc(hidden)]
pub mod ffi;
pub mod ingress;
pub mod log;
pub mod mqtt;
pub mod northward;
pub mod plugin_identity;
pub mod retry;
pub mod revocation;
pub mod sample;
pub mod southward;
pub mod supervision;
pub mod transform;
pub mod ui_schema;
pub mod value;

/// Public SDK constants for loader/driver macros to reference.
///
/// These constants are embedded via build.rs and used to form export symbols
/// for dynamic driver loading gates and routing.
pub mod sdk {
    include!(concat!(env!("OUT_DIR"), "/sdk_build_identity.rs"));
}
