#![forbid(unsafe_code)]
#[cfg(test)]
#[path = "../tests/unit/publication.rs"]
mod publication_tests;

mod bus;
pub mod connector;
mod control;
mod converter;
mod error;
mod framing;
mod handle;
mod metadata;
mod session;
mod time;
pub mod types;
mod value_codec;

use connector::Cjt188Connector;
use converter::Cjt188Converter;
use metadata::build_metadata;
use ng_gateway_sdk::ng_driver_factory;

ng_driver_factory!(
    name = "CJ/T 188",
    description = "CJ/T 188 protocol driver",
    driver_type = "cjt188",
    component = Cjt188Connector,
    metadata_fn = build_metadata,
    model_convert = Cjt188Converter
);
