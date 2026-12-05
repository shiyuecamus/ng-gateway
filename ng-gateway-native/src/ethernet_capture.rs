//! Retain the original process-wide Ethernet accounting for admitted native drivers.

use crate::{budget::HostBudgetProvider, endpoint::Endpoint};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    admission::ByteBudget as SdkBudget,
    ffi::{
        abi::{
            NgEthernetCaptureObservation, NgEthernetLeaseHandle, NgEthernetLeaseRequest,
            NgHostEthernetCapture, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK,
            NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_RETIRED,
        },
        ethernet_capture,
    },
    southward::transport::ethernet::EthernetCaptureRegistry,
};
use std::{
    ffi::c_void,
    io::Result as StdResult,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::Arc,
};

struct Installed {
    original: SdkBudget,
    registry: Arc<EthernetCaptureRegistry>,
}

/// One published handle for the host's canonical Ethernet registry.
pub struct EthernetCaptureProvider {
    endpoint: Endpoint<Installed>,
}

impl EthernetCaptureProvider {
    /// Retain the original registry and its byte admission for C controls.
    pub fn new(original: &ByteBudget, registry: Arc<EthernetCaptureRegistry>) -> StdResult<Self> {
        let allocation = HostBudgetProvider::retained_sdk(original)?;
        let endpoint = Endpoint::new(original, || Installed {
            original: allocation,
            registry,
        })?;
        Ok(Self { endpoint })
    }

    /// Lend the original registry to the installing native driver.
    pub fn callbacks(&self) -> NgHostEthernetCapture {
        NgHostEthernetCapture {
            owner: self.endpoint.callbacks(),
            acquire: Some(acquire),
            observe: Some(observe),
            release: Some(ethernet_capture::release),
        }
    }
}

unsafe extern "C" fn acquire(
    context: *mut c_void,
    request: NgEthernetLeaseRequest,
    output: *mut NgEthernetLeaseHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: This call owns the driver's exact exclusive result.
    unsafe { output.write(ptr::null_mut()) };
    // SAFETY: The driver keeps the actual original registry context retained.
    let Some(host) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    let result = catch_unwind(AssertUnwindSafe(|| {
        ethernet_capture::acquire(&host.registry, &host.original, request)
    }));
    match result {
        Ok(Ok(handle)) => {
            // SAFETY: This call retains the driver's exclusive result through return.
            unsafe { output.write(handle) };
            NG_STATUS_OK
        }
        Ok(Err(code)) => code,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}

unsafe extern "C" fn observe(
    context: *mut c_void,
    output: *mut NgEthernetCaptureObservation,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The driver keeps the original registry retained through observation.
    let Some(host) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    match catch_unwind(AssertUnwindSafe(|| host.registry.observation())) {
        Ok(Ok(value)) => {
            // SAFETY: This call exclusively holds the original output until return.
            unsafe { output.write(value.into()) };
            NG_STATUS_OK
        }
        Ok(Err(error)) => ethernet_capture::status(error),
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}
