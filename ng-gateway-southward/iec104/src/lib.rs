#![forbid(unsafe_code)]
mod commissioning;
pub mod connection;
mod connector;
mod control;
mod converter;
mod error;
mod framing;
mod handle;
mod metadata;
mod query;
mod session;
mod time;
mod types;

use connector::Iec104Connector;
use converter::Iec104Converter;
use metadata::build_metadata;
use ng_gateway_sdk::ng_driver_factory;

// Export factory and static metadata via C ABI for loader
ng_driver_factory!(
    name = "IEC 60870-5-104",
    description = "IEC104 protocol driver",
    driver_type = "iec104",
    component = Iec104Connector,
    metadata_fn = build_metadata,
    model_convert = Iec104Converter
);
