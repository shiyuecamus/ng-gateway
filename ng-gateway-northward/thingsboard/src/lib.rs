#![forbid(unsafe_code)]
pub mod config;
mod connector;
mod converter;
mod handle;
mod handlers;
mod identity;
mod inbox;
mod incoming;
mod io_capacity;
mod metadata;
mod mqtt;
pub(crate) mod payload;
mod provision;
mod readback;
mod session;
mod topics;
mod types;

use connector::ThingsBoardConnector;
use converter::ThingsBoardConverter;
use metadata::build_metadata;
use ng_gateway_sdk::ng_plugin_factory;

// Export factory and static metadata via C ABI for loader
ng_plugin_factory!(
    name = "ThingsBoard",
    description = "ThingsBoard northward plugin",
    plugin_type = "thingsboard",
    component = ThingsBoardConnector,
    metadata_fn = build_metadata,
    model_convert = ThingsBoardConverter,
    channel_capacity = 1000
);

mod protocol_store;

mod tls_transport;
