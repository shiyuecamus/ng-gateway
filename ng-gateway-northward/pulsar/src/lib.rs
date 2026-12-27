#![forbid(unsafe_code)]
mod attempt;
pub mod config;
mod connector;
mod converter;
mod error;
mod executor;
mod handle;
mod ingress;
mod metadata;
mod payload;
mod producer;
mod readback;
mod session;
mod subscription;
mod tls;

#[cfg(test)]
mod test_runtime;

use connector::PulsarConnector;
use converter::PulsarConverter;
use metadata::build_metadata;
use ng_gateway_sdk::ng_plugin_factory;

// Export factory and static metadata via C ABI for loader
ng_plugin_factory!(
    name = "Pulsar",
    description = "Apache Pulsar northward plugin",
    plugin_type = "pulsar",
    component = PulsarConnector,
    metadata_fn = build_metadata,
    model_convert = PulsarConverter
);
