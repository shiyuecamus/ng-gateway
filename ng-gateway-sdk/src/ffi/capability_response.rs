//! Retain the original host's admitted capability response through the actual encoded body.

use super::{
    abi::{
        NgCapabilityResponseLease, NgHostCapabilityResponse, NG_STATUS_CONFIGURATION,
        NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
        NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
    },
    operation::Retained,
    owned,
};
use crate::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
    cancellation::Authority,
    capability::Context,
    ffi::owned::Prepared,
};

use ng_gateway_error::capability::CapabilityError;
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    time::{Duration, Instant},
};

type Reserve = unsafe extern "C" fn(*mut c_void, u64, *mut NgCapabilityResponseLease) -> u32;
type Release = unsafe extern "C" fn(NgCapabilityResponseLease) -> u32;

pub(crate) struct NativeResponse {
    owner: Retained,
    limit: usize,
    reserve: Reserve,
    release: Release,
    original: ByteBudget,
}

impl NativeResponse {
    /// # Safety
    /// The installing host keeps this original response table published through retain.
    pub(crate) unsafe fn receive(
        response: NgHostCapabilityResponse,
        original: &ByteBudget,
    ) -> Result<Shared<Self>, CapabilityError> {
        let (Some(reserve), Some(release)) = (response.reserve, response.release) else {
            return Err(status(NG_STATUS_INVALID_BUFFER));
        };
        let limit = usize::try_from(response.max_response_bytes)
            .ok()
            .filter(|limit| *limit > 0)
            .ok_or_else(|| status(NG_STATUS_INVALID_BUFFER))?;
        // SAFETY: The installing host lends the exact original response owner through retention.
        let owner = unsafe { Retained::open(response.owner) }.map_err(status)?;
        Shared::try_new(original, || NativeResponse {
            owner,
            limit,
            reserve,
            release,
            original: original.clone(),
        })
        .map_err(|_| capacity())
    }

    pub(crate) fn response_limit(&self) -> usize {
        self.limit
    }

    pub(crate) fn allocation_budget(&self) -> &ByteBudget {
        &self.original
    }

    pub(crate) fn reserve_response(
        &self,
        bytes: usize,
    ) -> Result<NativeResponseLease, CapabilityError> {
        if bytes > self.limit {
            return Err(capacity());
        }
        let mut raw = ptr::null_mut();
        // SAFETY: The original host reservation is retained and lends this actual lease only once.
        let code = unsafe { (self.reserve)(self.owner.context(), bytes as u64, &mut raw) };
        match (code, NonNull::new(raw)) {
            (NG_STATUS_OK, Some(handle)) => Ok(NativeResponseLease {
                handle,
                release: self.release,
            }),
            (code, None) if code != NG_STATUS_OK => Err(status(code)),
            _ => Err(status(NG_STATUS_INVALID_BUFFER)),
        }
    }
}

impl Context {
    /// Install the exact host response reservation in the receiving native library.
    ///
    /// # Safety
    /// The installing host keeps the complete table published through retain and admits its original leases.
    #[doc(hidden)]
    pub unsafe fn from_native_response(
        response: NgHostCapabilityResponse,
        original: &ByteBudget,
        deadline: Instant,
        cancel: Authority,
    ) -> Result<Self, CapabilityError> {
        // SAFETY: The installing host lends the exact original response owner through retention.
        let response = unsafe { NativeResponse::receive(response, original) }?;
        Self::from_native(deadline, cancel, response)
    }
}

pub(crate) struct NativeResponseLease {
    handle: NonNull<c_void>,
    release: Release,
}

// SAFETY: The original host permits final body ownership and release on any receiver thread.
unsafe impl Send for NativeResponseLease {}
// SAFETY: Shared body readers cannot release the unique original receipt.
unsafe impl Sync for NativeResponseLease {}

impl Drop for NativeResponseLease {
    fn drop(&mut self) {
        // SAFETY: This is the final holder of the exact original host response lease.
        let code = unsafe { (self.release)(self.handle.as_ptr()) };
        if code != NG_STATUS_OK {
            tracing::error!(code, "original capability response lease release refused");
        }
    }
}

/// The original host retains the one actual response credit through the opaque handle.
pub struct HostCapabilityResponseLease {
    _credit: ByteLease,
}

impl HostCapabilityResponseLease {
    /// Publish the existing credit without charging its payload again.
    pub fn admit(context: &Context, bytes: usize) -> Result<NgCapabilityResponseLease, u32> {
        let credit = context
            .reserve_host_response(bytes)
            .map_err(|error| match error {
                CapabilityError::ServiceUnavailable => NG_STATUS_RESOURCE_RETIRED,
                CapabilityError::Timeout(_) => NG_STATUS_EXPIRED,
                CapabilityError::ResourceExhausted { .. } => NG_STATUS_RESOURCE_LIMIT,
                CapabilityError::ConfigurationError(_) => NG_STATUS_CONFIGURATION,
                CapabilityError::ExecutionError(_) => NG_STATUS_PLUGIN_FAILURE,
            })?;
        let original = context.allocation_budget();
        if !credit.is_admitted_by(original) {
            return Err(NG_STATUS_CONFIGURATION);
        }
        let storage = Prepared::new(original).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
        Ok(storage.publish(Self { _credit: credit }))
    }

    /// Retire the unique original receipt only after its actual encoded backing has gone.
    ///
    /// # Safety
    /// The caller surrenders the exact live handle allocated by this original host.
    pub unsafe extern "C" fn release(handle: NgCapabilityResponseLease) -> u32 {
        // SAFETY: The native guest gives up the sole receipt through its creating host.
        if unsafe { owned::retire::<Self>(handle) } {
            NG_STATUS_OK
        } else {
            NG_STATUS_INVALID_BUFFER
        }
    }
}

fn capacity() -> CapabilityError {
    CapabilityError::ResourceExhausted {
        resource: "original capability response backing",
    }
}

fn status(code: u32) -> CapabilityError {
    match code {
        NG_STATUS_RESOURCE_RETIRED => CapabilityError::ServiceUnavailable,
        NG_STATUS_EXPIRED => CapabilityError::Timeout(Duration::ZERO),
        NG_STATUS_RESOURCE_LIMIT => capacity(),
        NG_STATUS_INVALID_BUFFER | NG_STATUS_CONFIGURATION => {
            CapabilityError::ConfigurationError("invalid host capability response authority".into())
        }
        NG_STATUS_PLUGIN_FAILURE => {
            CapabilityError::ExecutionError("host capability response admission failed".into())
        }
        _ => CapabilityError::ExecutionError("unknown host capability response status".into()),
    }
}
