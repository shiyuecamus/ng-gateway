#![forbid(unsafe_code)]
mod connection;
mod connector;
mod control;
mod converter;
mod handle;
mod metadata;
mod session;
mod types;
mod value_codec;

use connector::McConnector;
use converter::McConverter;
use metadata::build_metadata;
use ng_gateway_sdk::ng_driver_factory;

// Export factory and static metadata via C ABI for loader
ng_driver_factory!(
    name = "Melsec MC",
    description = "Mitsubishi PLC MC protocol driver",
    driver_type = "mc",
    component = McConnector,
    metadata_fn = build_metadata,
    model_convert = McConverter
);
