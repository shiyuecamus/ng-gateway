mod connection;
pub mod connector;
mod control;
mod converter;
mod handle;
mod layout;
mod metadata;
mod planner;
mod session;
pub mod types;
mod value_codec;
mod write;

use connector::ModbusConnector;
use converter::ModbusConverter;
use metadata::build_metadata;
use ng_gateway_sdk::{ffi::allocation_observation::ObservedAllocator, ng_driver_factory};
use std::alloc::System;

#[global_allocator]
static OBSERVED: ObservedAllocator<System> = ObservedAllocator::image(System);

ng_driver_factory!(
    name = "Modbus",
    description = "Modbus RTU/TCP industrial protocol driver",
    driver_type = "modbus",
    component = ModbusConnector,
    metadata_fn = build_metadata,
    model_convert = ModbusConverter
);
