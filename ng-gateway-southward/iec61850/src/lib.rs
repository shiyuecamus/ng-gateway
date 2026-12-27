//! IEC 61850 MMS and independently prepared ordinary Ethernet GOOSE acquisition.
//! MMS owns RCB reporting, exact parameter Write, CO control and mutual TLS.

mod association;
mod co_owner;
mod commissioning;
pub mod config;
pub mod connector;
pub mod converter;
pub mod dispatch;
mod gi_owner;
pub mod goose;
mod handle;
mod mapping;
mod metadata;
mod model;
mod observation;
mod query;
mod report_health;
mod report_owner;
mod report_projection;
mod report_stream;
mod session;
mod stream;
mod tls;

use converter::Iec61850Converter;
use dispatch::IecConnector;
use metadata::build_metadata;
use ng_gateway_sdk::ng_driver_factory;

ng_driver_factory!(
    name = "IEC 61850",
    description = "MMS polling, engineered URCB/BRCB reporting, authorized parameter Write and CO control, and independently prepared ordinary Ethernet GOOSE subscription",
    driver_type = "iec61850",
    component = IecConnector,
    metadata_fn = build_metadata,
    model_convert = Iec61850Converter
);

#[cfg(test)]
#[path = "../tests/unit/mod.rs"]
mod tests;
