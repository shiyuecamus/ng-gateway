//! Host-owned inspection, admission and retention of native plugin images.

mod artifact_abi;

pub mod budget;
mod capability_invoke;
pub mod capability_manifest;
pub mod capability_response;
pub mod collection;
#[cfg(ng_measurement)]
pub mod collection_observation;
pub mod control_progress;
mod driver_conversion;
pub mod driver_properties;
mod endpoint;
pub mod engineering_compilation;
pub mod engineering_heap;
pub mod engineering_model;
pub mod engineering_original;
pub mod ethernet_capture;
pub mod extension;
pub mod factory;
pub mod ingress;
pub mod northward_instance;
pub mod observer;
pub mod operation;
pub mod point_metadata;
pub mod revocation;
pub mod runtime_changes;
pub mod sample_batch;
pub mod sample_generation;
pub mod southward_control;
pub mod southward_instance;
pub mod southward_material;
pub mod transport_meter;
mod wire;

pub mod bin_inspect;
mod northward;
pub mod plugin_identity;
mod southward;
