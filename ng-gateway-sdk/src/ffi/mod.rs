//! Internal FFI/runtime helpers used by macro expansions.
//!
//! # Notes
//! - This module is **not** part of the public SDK surface.
//! - It exists to keep `ng_driver_factory!` / `ng_plugin_factory!` expansions small and readable.

pub mod abi;
pub mod budget;
pub mod capability_invoke;
pub mod capability_response;
pub(crate) mod client;
/// Bounded engineering session operations for verified southward factories.
pub mod commissioning;
pub mod control_binding;
pub mod control_progress;
pub mod deadline;
pub mod driver_conversion;
pub mod driver_properties;
pub mod engineering_compilation;
pub mod engineering_model;
pub mod engineering_original;
mod engineering_sources;
pub mod ethernet_capture;
pub mod extension;
pub mod factory;
pub mod ingress;
pub mod lease;
mod lifecycle;
pub mod northward_binary;
mod northward_delivery;
pub mod northward_instance;
pub mod northward_runtime;
pub mod object;
pub mod observer;
pub mod operation;
mod owned;
pub mod point_metadata;
pub mod point_sample;
#[cfg(ng_measurement)]
mod preparation_measurement;
pub mod revocation;
pub mod runtime;
pub mod runtime_aware;
pub mod runtime_changes;
pub mod sample_batch;
pub mod sample_generation;
pub mod sample_ingress;
pub mod sample_work;
pub mod scalar;
pub mod southward_instance;
pub mod southward_material;
pub mod transport_meter;
pub mod wire;
