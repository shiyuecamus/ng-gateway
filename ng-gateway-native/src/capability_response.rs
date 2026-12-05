//! Give a native invocation the original capability response reservation.

use ng_gateway_sdk::{
    capability::Context,
    ffi::{
        abi::{
            NgCapabilityResponseLease, NgHostCapabilityResponse, NG_STATUS_INVALID_BUFFER,
            NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT,
            NG_STATUS_RESOURCE_RETIRED,
        },
        capability_response::HostCapabilityResponseLease,
        lease::Endpoint,
    },
};
use std::{
    ffi::c_void,
    io::Result as StdResult,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
};

/// A retained view of the host's exact admitted operation and original response quota.
pub struct CapabilityResponseProvider {
    endpoint: Endpoint<Context>,
}

impl CapabilityResponseProvider {
    /// Hold the existing context, count slot and response admission through actual body retirement.
    pub fn new(context: Context) -> StdResult<Self> {
        let original = context.allocation_budget().clone();
        let endpoint = Endpoint::new(&original, || context)?;
        Ok(Self { endpoint })
    }

    /// Lend the complete original response quota while the peer retains it.
    pub fn callbacks(&self) -> NgHostCapabilityResponse {
        NgHostCapabilityResponse {
            owner: self.endpoint.callbacks(),
            max_response_bytes: self.endpoint.value().response_limit() as u64,
            reserve: Some(reserve),
            release: Some(HostCapabilityResponseLease::release),
        }
    }

    /// Retire new allocations, keeping existing leases valid through their final consumer.
    pub fn close(&self) {
        self.endpoint.close();
    }
}

unsafe extern "C" fn reserve(
    context: *mut c_void,
    bytes: u64,
    output: *mut NgCapabilityResponseLease,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The requester exclusively lends this original output slot.
    unsafe { output.write(ptr::null_mut()) };
    let Ok(bytes) = usize::try_from(bytes) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    // SAFETY: The requester retains this exact installed capability through the callback.
    let Some(context) = (unsafe { Endpoint::<Context>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    let issued = catch_unwind(AssertUnwindSafe(|| {
        HostCapabilityResponseLease::admit(context, bytes)
    }));
    match issued {
        Ok(Ok(lease)) => {
            // SAFETY: The native requester still exclusively owns the output location.
            unsafe { output.write(lease) };
            NG_STATUS_OK
        }
        Ok(Err(code)) => code,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}
