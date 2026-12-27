mod allocation_observation;
pub(crate) mod artifacts;
pub(crate) mod auth;
pub(crate) mod capability;
pub(crate) mod collection;
pub mod collector;
mod commissioning;
pub(crate) mod configuration;
pub(crate) mod control;
pub(crate) mod control_runtime;
#[cfg(ng_measurement)]
pub mod dirty_observation;
pub mod engineering;
pub mod gateway;
pub mod lifecycle;
mod native_operation;
pub mod network;
pub mod northward;
pub mod observer;
#[cfg(any(test, ng_measurement))]
pub mod performance_observer;
mod quota_recovery;
mod revocation;
pub mod southward;

#[cfg(test)]
#[path = "../tests/unit/request_input.rs"]
mod request_input_fixture;
