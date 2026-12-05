//! Preserve the original host's interface ownership across driver images.

use super::{
    abi::{
        self, NgEthernetCaptureObservation, NgEthernetLeaseHandle, NgEthernetLeaseRequest,
        NgHostEthernetCapture, NG_STATUS_CONFIGURATION, NG_STATUS_ETHERNET_STATE,
        NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT,
    },
    operation::Retained,
    owned,
};
use crate::{
    admission::ByteBudget,
    error::{DriverError, DriverResult},
    ffi::owned::Prepared,
    southward::transport::ethernet::{
        EthernetCaptureLease, EthernetCaptureObservation, EthernetCaptureRegistry,
        EthernetRuntimeLease,
    },
};

use std::{
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr::{self, NonNull},
    sync::Arc,
};
use uuid::Uuid;

type Acquire =
    unsafe extern "C" fn(*mut c_void, NgEthernetLeaseRequest, *mut NgEthernetLeaseHandle) -> u32;
type Observe = unsafe extern "C" fn(*mut c_void, *mut NgEthernetCaptureObservation) -> u32;
type Release = unsafe extern "C" fn(NgEthernetLeaseHandle) -> u32;

pub(crate) struct NativeEthernetCapture {
    owner: Retained,
    acquire: Acquire,
    observe: Observe,
    release: Release,
}

impl NativeEthernetCapture {
    /// # Safety
    /// The original host table stays published until this adapter retains it.
    pub(crate) unsafe fn from_abi(raw: NgHostEthernetCapture) -> Result<Self, u32> {
        let (Some(acquire), Some(observe), Some(release)) = (raw.acquire, raw.observe, raw.release)
        else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        // SAFETY: The original host keeps the control published during retention.
        let owner = unsafe { Retained::open(raw.owner) }?;
        Ok(Self {
            owner,
            acquire,
            observe,
            release,
        })
    }

    pub(crate) fn acquire(
        &self,
        request: NgEthernetLeaseRequest,
    ) -> DriverResult<NativeEthernetLease> {
        let mut handle = ptr::null_mut();
        // SAFETY: The exact original registry retains the caller's exclusive result through return.
        let code = unsafe { (self.acquire)(self.owner.context(), request, &mut handle) };
        match (code, NonNull::new(handle)) {
            (NG_STATUS_OK, Some(handle)) => Ok(NativeEthernetLease {
                raw: Some(handle),
                release: self.release,
            }),
            (code, None) if code != NG_STATUS_OK => Err(rejection(code)),
            _ => Err(DriverError::ServiceUnavailable),
        }
    }

    pub(crate) fn observation(&self) -> DriverResult<EthernetCaptureObservation> {
        let mut raw = NgEthernetCaptureObservation::default();
        // SAFETY: The original registry remains retained and the output is exclusively lent.
        let code = unsafe { (self.observe)(self.owner.context(), &mut raw) };
        if code != NG_STATUS_OK {
            return Err(rejection(code));
        }
        raw.try_into()
    }
}

pub(crate) struct NativeEthernetLease {
    raw: Option<NonNull<c_void>>,
    release: Release,
}

// SAFETY: The original lease can be returned by its worker or the final owner.
unsafe impl Send for NativeEthernetLease {}
// SAFETY: Shared borrows never retire or mutate the original handle.
unsafe impl Sync for NativeEthernetLease {}

impl NativeEthernetLease {
    pub(crate) fn release(mut self) -> DriverResult<()> {
        self.retire()
    }

    fn retire(&mut self) -> DriverResult<()> {
        let Some(handle) = self.raw.take() else {
            return Ok(());
        };
        // SAFETY: This owner surrenders the unique reservation once to its issuing host.
        let code = unsafe { (self.release)(handle.as_ptr()) };
        if code == NG_STATUS_OK {
            Ok(())
        } else {
            Err(rejection(code))
        }
    }
}

impl Drop for NativeEthernetLease {
    fn drop(&mut self) {
        if let Err(error) = self.retire() {
            tracing::error!(%error, "original Ethernet reservation retirement was refused");
        }
    }
}

enum HostEthernetLease {
    Capture(EthernetCaptureLease),
    Runtime(EthernetRuntimeLease),
}

/// Admit the original C control before acquiring the real interface or runtime bytes.
pub fn acquire(
    registry: &Arc<EthernetCaptureRegistry>,
    original: &ByteBudget,
    request: NgEthernetLeaseRequest,
) -> Result<NgEthernetLeaseHandle, u32> {
    let bytes = usize::try_from(request.bytes).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    let storage = Prepared::new(original).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    let lease = match request.kind {
        abi::NG_ETHERNET_CAPTURE_LEASE => registry
            .acquire(request.interface_index, bytes)
            .map(HostEthernetLease::Capture),
        abi::NG_ETHERNET_RUNTIME_LEASE if request.interface_index == 0 => registry
            .reserve_runtime(bytes)
            .map(HostEthernetLease::Runtime),
        _ => return Err(NG_STATUS_INVALID_BUFFER),
    }
    .map_err(status)?;
    Ok(storage.publish(lease))
}

/// Return the exact original lease and report whether its accounting actually retired.
///
/// # Safety
/// The native peer surrenders its only live handle from this issuing host.
pub unsafe extern "C" fn release(handle: NgEthernetLeaseHandle) -> u32 {
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The original peer relinquishes this exact issued handle.
        let Some((lease, _control)) = (unsafe { owned::take::<HostEthernetLease>(handle) }) else {
            return NG_STATUS_INVALID_BUFFER;
        };
        let released = match lease {
            HostEthernetLease::Capture(lease) => lease.release(),
            HostEthernetLease::Runtime(lease) => lease.release(),
        };
        released.map_or_else(status, |()| NG_STATUS_OK)
    }));
    result.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

/// Preserve the original registry's typed refusal classes.
pub fn status(error: DriverError) -> u32 {
    match error {
        DriverError::ConfigurationError(_) => NG_STATUS_CONFIGURATION,
        DriverError::InvalidStateError(_) => NG_STATUS_ETHERNET_STATE,
        DriverError::ResourceExhausted { .. } | DriverError::DataAdmission => {
            NG_STATUS_RESOURCE_LIMIT
        }
        _ => NG_STATUS_PLUGIN_FAILURE,
    }
}

fn rejection(code: u32) -> DriverError {
    match code {
        NG_STATUS_CONFIGURATION => DriverError::ConfigurationError(
            "original Ethernet admission rejected configuration".into(),
        ),
        NG_STATUS_ETHERNET_STATE => {
            DriverError::InvalidStateError("original Ethernet state was unavailable".into())
        }
        NG_STATUS_RESOURCE_LIMIT => DriverError::ResourceExhausted {
            resource: "original Ethernet admission".into(),
        },
        _ => DriverError::ServiceUnavailable,
    }
}

impl From<EthernetCaptureObservation> for NgEthernetCaptureObservation {
    fn from(value: EthernetCaptureObservation) -> Self {
        Self {
            owner_id: *value.owner_id.as_bytes(),
            max_interfaces: value.max_interfaces as u64,
            used_interfaces: value.used_interfaces as u64,
            peak_interfaces: value.peak_interfaces as u64,
            max_bytes: value.max_bytes as u64,
            total_bytes: value.total_bytes as u64,
            capture_bytes: value.capture_bytes as u64,
            runtime_bytes: value.runtime_bytes as u64,
            peak_bytes: value.peak_bytes as u64,
            refused_occupied_interface: value.refused_occupied_interface,
            refused_interface_count: value.refused_interface_count,
            refused_capture_bytes: value.refused_capture_bytes,
            refused_runtime_bytes: value.refused_runtime_bytes,
        }
    }
}

impl TryFrom<NgEthernetCaptureObservation> for EthernetCaptureObservation {
    type Error = DriverError;

    fn try_from(value: NgEthernetCaptureObservation) -> DriverResult<Self> {
        let count = |value| usize::try_from(value).map_err(|_| DriverError::ServiceUnavailable);
        Ok(Self {
            owner_id: Uuid::from_bytes(value.owner_id),
            max_interfaces: count(value.max_interfaces)?,
            used_interfaces: count(value.used_interfaces)?,
            peak_interfaces: count(value.peak_interfaces)?,
            max_bytes: count(value.max_bytes)?,
            total_bytes: count(value.total_bytes)?,
            capture_bytes: count(value.capture_bytes)?,
            runtime_bytes: count(value.runtime_bytes)?,
            peak_bytes: count(value.peak_bytes)?,
            refused_occupied_interface: value.refused_occupied_interface,
            refused_interface_count: value.refused_interface_count,
            refused_capture_bytes: value.refused_capture_bytes,
            refused_runtime_bytes: value.refused_runtime_bytes,
        })
    }
}
