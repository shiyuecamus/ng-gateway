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
#[cfg(feature = "phase01-observation")]
use ng_gateway_sdk::ffi::preparation_observer::ObservedAllocator;
use ng_gateway_sdk::ng_driver_factory;

#[cfg(feature = "phase01-observation")]
#[global_allocator]
static OBSERVED: ObservedAllocator<std::alloc::System> = ObservedAllocator::new(std::alloc::System);

ng_driver_factory!(
    name = "Modbus",
    description = "Modbus RTU/TCP industrial protocol driver",
    driver_type = "modbus",
    component = ModbusConnector,
    metadata_fn = build_metadata,
    model_convert = ModbusConverter
);
