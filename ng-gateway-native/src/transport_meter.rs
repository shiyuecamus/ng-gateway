//! Retain the verified native driver's original channel counters.

use crate::endpoint::Endpoint;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    ffi::abi::{
        NgHostTransportMeter, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
        NG_STATUS_RESOURCE_RETIRED, NG_TRANSPORT_BYTES_IN, NG_TRANSPORT_BYTES_OUT,
    },
    southward::transport::SouthwardTransportMeter,
};
use std::{
    ffi::c_void,
    io::Result as StdResult,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::Arc,
};

/// The original channel owns the meter even if native I/O finishes during shutdown.
pub struct TransportMeterProvider {
    context: Endpoint<Arc<dyn SouthwardTransportMeter>>,
}

impl TransportMeterProvider {
    /// Admit the actual callback context from the original channel domain.
    pub fn new(original: &ByteBudget, meter: Arc<dyn SouthwardTransportMeter>) -> StdResult<Self> {
        let context = Endpoint::new(original, || meter)?;
        Ok(Self { context })
    }

    /// Publish the meter for synchronous retention by the native driver.
    pub fn callbacks(&self) -> NgHostTransportMeter {
        NgHostTransportMeter {
            owner: self.context.callbacks(),
            add: Some(add),
        }
    }
}

unsafe extern "C" fn add(context: *mut c_void, direction: u32, bytes: u64) -> u32 {
    // SAFETY: The native meter retains this exact original channel through each report.
    let Some(meter) = (unsafe { Endpoint::<Arc<dyn SouthwardTransportMeter>>::retained(context) })
    else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    catch_unwind(AssertUnwindSafe(|| match direction {
        NG_TRANSPORT_BYTES_IN => {
            meter.add_bytes_in(bytes);
            NG_STATUS_OK
        }
        NG_TRANSPORT_BYTES_OUT => {
            meter.add_bytes_out(bytes);
            NG_STATUS_OK
        }
        _ => NG_STATUS_INVALID_BUFFER,
    }))
    .unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}
