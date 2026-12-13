#![forbid(unsafe_code)]
mod connection;
mod connector;
mod control;
mod converter;
mod error;
mod framing;
mod handle;
mod metadata;
mod session;
mod types;
mod value_codec;

use connector::S7Connector;
use converter::S7Converter;
use metadata::build_metadata;
use ng_gateway_sdk::ng_driver_factory;

// Export factory and static metadata via C ABI for loader
ng_driver_factory!(
    name = "Siemens S7",
    description = "Siemens S7 protocol driver",
    driver_type = "s7",
    component = S7Connector,
    metadata_fn = build_metadata,
    model_convert = S7Converter
);
