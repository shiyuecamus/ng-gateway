//! Borrow and retire one original channel source generation.

use super::{
    abi::{
        NgHostSampleGeneration, NgSampleGeneration, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK,
        NG_STATUS_RESOURCE_RETIRED, NG_STATUS_SAMPLE_INACTIVE,
        NG_STATUS_SAMPLE_RETIREMENT_UNCONFIRMED, NG_STATUS_SAMPLE_REVISION_EXHAUSTED,
    },
    operation::Retained,
};
use crate::ingress::{IngressError, IngressGeneration};
use ng_gateway_models::generation::{ConfigEpoch, SessionEpoch};
use std::ffi::c_void;

type Current = unsafe extern "C" fn(*mut c_void, *mut NgSampleGeneration) -> u32;
type Retire = unsafe extern "C" fn(*mut c_void, NgSampleGeneration) -> u32;

/// Authority for the driver to capture or permanently retire its original connection generation.
pub struct NativeSampleGeneration {
    endpoint: Retained,
    current: Current,
    retire: Retire,
}

impl NativeSampleGeneration {
    /// Retain the original channel's generation service.
    ///
    /// # Safety
    /// The installed host provides this intact table and retains it through the initial borrow.
    pub unsafe fn from_abi(raw: NgHostSampleGeneration) -> Result<Self, u32> {
        let (Some(current), Some(retire)) = (raw.current, raw.retire) else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        // SAFETY: The original channel service publishes the context through this call.
        let endpoint = unsafe { Retained::open(raw.owner) }?;
        Ok(Self {
            endpoint,
            current,
            retire,
        })
    }

    /// Capture the exact current source fence at connection initialization.
    pub fn current(&self) -> Result<IngressGeneration, IngressError> {
        let mut generation = NgSampleGeneration::default();
        // SAFETY: The endpoint and exclusively borrowed output stay live through the call.
        let status = unsafe { (self.current)(self.endpoint.context(), &mut generation) };
        status_result(status)?;
        generation.try_into()
    }

    /// Confirm retirement and withdrawal of the given generation in the original host.
    pub fn retire(&self, generation: IngressGeneration) -> Result<(), IngressError> {
        // SAFETY: The original host endpoint is retained and receives only fixed values.
        let status = unsafe { (self.retire)(self.endpoint.context(), generation.into()) };
        status_result(status)
    }
}

impl TryFrom<NgSampleGeneration> for IngressGeneration {
    type Error = IngressError;

    fn try_from(generation: NgSampleGeneration) -> Result<Self, Self::Error> {
        Ok(Self {
            config_epoch: ConfigEpoch::from_raw(generation.config_epoch)
                .ok_or(IngressError::ObsoleteGeneration)?,
            session_epoch: SessionEpoch::from_raw(generation.session_epoch)
                .ok_or(IngressError::ObsoleteGeneration)?,
        })
    }
}

impl From<IngressGeneration> for NgSampleGeneration {
    fn from(generation: IngressGeneration) -> Self {
        Self {
            config_epoch: generation.config_epoch.get(),
            session_epoch: generation.session_epoch.get(),
        }
    }
}

fn status_result(status: u32) -> Result<(), IngressError> {
    match status {
        NG_STATUS_OK => Ok(()),
        NG_STATUS_RESOURCE_RETIRED => Err(IngressError::ObsoleteGeneration),
        NG_STATUS_SAMPLE_INACTIVE => Err(IngressError::Inactive),
        NG_STATUS_SAMPLE_RETIREMENT_UNCONFIRMED => Err(IngressError::RetirementUnconfirmed),
        NG_STATUS_SAMPLE_REVISION_EXHAUSTED => Err(IngressError::RevisionExhausted),
        _ => Err(IngressError::Unavailable),
    }
}
