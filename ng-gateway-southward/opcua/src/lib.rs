#![forbid(unsafe_code)]
mod capacity;
mod commissioning;
pub mod connector;
mod converter;
mod credential;
mod handle;
mod metadata;
mod model;
pub mod node_ref;
mod session;
mod subscribe;
mod task;
mod trust;
pub mod types;
pub mod value_codec;

use connector::OpcUaConnector;
use converter::OpcUaConverter;
use metadata::build_metadata;
use ng_gateway_sdk::ng_driver_factory;

ng_driver_factory!(
    name = "OPC UA",
    description = "OPC Unified Architecture industrial protocol driver",
    driver_type = "opcua",
    component = OpcUaConnector,
    metadata_fn = build_metadata,
    model_convert = OpcUaConverter
);
