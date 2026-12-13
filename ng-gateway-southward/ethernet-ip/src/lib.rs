#![forbid(unsafe_code)]
mod collect;
pub mod connector;
mod control;
mod converter;
mod handle;
mod material;
pub mod metadata;
mod operation;
mod pool;
mod session;
pub mod types;
mod value_codec;

use connector::EthernetIpConnector;
use converter::EthernetIpConverter;
use metadata::build_metadata;
use ng_gateway_sdk::ng_driver_factory;

ng_driver_factory!(
    name = "Ethernet/IP",
    description = "Ethernet/IP industrial protocol driver for Allen-Bradley PLCs",
    driver_type = "ethernet-ip",
    component = EthernetIpConnector,
    metadata_fn = build_metadata,
    model_convert = EthernetIpConverter
);

#[cfg(test)]
#[path = "../tests/unit/loopback/mod.rs"]
mod test_support;
