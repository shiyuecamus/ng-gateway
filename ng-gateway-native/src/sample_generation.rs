//! Forward source fences through the original channel sample owner.

use crate::endpoint::Endpoint;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    ffi::abi::{
        NgHostSampleGeneration, NgSampleGeneration, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK,
        NG_STATUS_RESOURCE_RETIRED, NG_STATUS_SAMPLE_INACTIVE,
        NG_STATUS_SAMPLE_RETIREMENT_UNCONFIRMED, NG_STATUS_SAMPLE_REVISION_EXHAUSTED,
        NG_STATUS_SAMPLE_UNAVAILABLE,
    },
    ingress::{IngressError, SampleIngress},
};
use std::{
    ffi::c_void,
    io::Result as StdResult,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::Arc,
};

/// One channel's original source-generation authority.
pub struct SampleGenerationProvider {
    endpoint: Endpoint<Arc<dyn SampleIngress>>,
}

impl SampleGenerationProvider {
    /// Publish after the original channel ingress exists.
    pub fn new(original: &ByteBudget, ingress: Arc<dyn SampleIngress>) -> StdResult<Self> {
        let endpoint = Endpoint::new(original, || ingress)?;
        Ok(Self { endpoint })
    }

    /// Lend a table that the exact installed driver can retain.
    pub fn callbacks(&self) -> NgHostSampleGeneration {
        NgHostSampleGeneration {
            owner: self.endpoint.callbacks(),
            current: Some(current),
            retire: Some(retire),
        }
    }
}

unsafe extern "C" fn current(context: *mut c_void, output: *mut NgSampleGeneration) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: This borrower holds the exact output exclusively until return.
    unsafe { output.write(NgSampleGeneration::default()) };
    // SAFETY: The driver retains this exact published original channel context.
    let Some(ingress) = (unsafe { Endpoint::<Arc<dyn SampleIngress>>::accepting(context) }) else {
        return NG_STATUS_SAMPLE_UNAVAILABLE;
    };
    match catch_unwind(AssertUnwindSafe(|| ingress.generation())) {
        Ok(Ok(generation)) => {
            // SAFETY: The original output is still borrowed exclusively.
            unsafe { output.write(generation.into()) };
            NG_STATUS_OK
        }
        Ok(Err(error)) => status(error),
        Err(_) => NG_STATUS_SAMPLE_UNAVAILABLE,
    }
}

unsafe extern "C" fn retire(context: *mut c_void, generation: NgSampleGeneration) -> u32 {
    // SAFETY: The driver retains this exact published original channel context.
    let Some(ingress) = (unsafe { Endpoint::<Arc<dyn SampleIngress>>::accepting(context) }) else {
        return NG_STATUS_SAMPLE_UNAVAILABLE;
    };
    match catch_unwind(AssertUnwindSafe(|| {
        ingress.retire_generation(generation.try_into()?)
    })) {
        Ok(Ok(())) => NG_STATUS_OK,
        Ok(Err(error)) => status(error),
        Err(_) => NG_STATUS_SAMPLE_RETIREMENT_UNCONFIRMED,
    }
}

fn status(error: IngressError) -> u32 {
    match error {
        IngressError::ObsoleteGeneration => NG_STATUS_RESOURCE_RETIRED,
        IngressError::Inactive => NG_STATUS_SAMPLE_INACTIVE,
        IngressError::RevisionExhausted => NG_STATUS_SAMPLE_REVISION_EXHAUSTED,
        IngressError::Unavailable => NG_STATUS_SAMPLE_UNAVAILABLE,
        _ => NG_STATUS_SAMPLE_RETIREMENT_UNCONFIRMED,
    }
}
