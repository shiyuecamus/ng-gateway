#![forbid(unsafe_code)]
pub mod connector;
mod control;
mod converter;
mod handle;
mod handler;
mod metadata;
mod points;
mod session;
mod tls;
pub mod types;
mod value_codec;

use connector::Dnp3Connector;
use converter::Dnp3Converter;
use metadata::build_metadata;
use ng_gateway_sdk::ng_driver_factory;

ng_driver_factory!(
    name = "DNP3",
    description = "DNP3 protocol driver",
    driver_type = "dnp3",
    component = Dnp3Connector,
    metadata_fn = build_metadata,
    model_convert = Dnp3Converter
);

#[cfg(test)]
#[path = "../tests/unit/reports.rs"]
mod report_tests;
