//! Host-owned Ethernet interface and native/model/runtime byte admission.
//!
//! Drivers resolve the actual interface index in their network namespace before
//! acquiring. A capture owner retains its lease through confirmed stop/join;
//! dropping an HTTP waiter or a connector facade does not release the interface.

use crate::{
    error::{DriverError, DriverResult},
    ffi::{
        abi::{
            NgEthernetLeaseRequest, NgHostEthernetCapture, NG_ETHERNET_CAPTURE_LEASE,
            NG_ETHERNET_RUNTIME_LEASE,
        },
        ethernet_capture::{NativeEthernetCapture, NativeEthernetLease},
    },
};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};
use uuid::Uuid;

/// One bounded registry injected by the host, never duplicated inside a dylib.
pub struct EthernetCaptureRegistry {
    backing: RegistryBacking,
}

enum RegistryBacking {
    Local(LocalRegistry),
    Native(NativeEthernetCapture),
}

struct LocalRegistry {
    owner_id: Uuid,
    state: Mutex<RegistryState>,
    max_interfaces: usize,
    max_bytes: usize,
    faulted: AtomicBool,
}

struct RegistryState {
    interfaces: BTreeMap<u32, usize>,
    retained_bytes: usize,
    runtime_bytes: usize,
    peak_interfaces: usize,
    peak_bytes: usize,
    refused_occupied_interface: u64,
    refused_interface_count: u64,
    refused_capture_bytes: u64,
    refused_runtime_bytes: u64,
}

/// Coherent usage and refusals from the host registry's original admission lock.
#[derive(Debug, Clone, Copy)]
pub struct EthernetCaptureObservation {
    /// Unique identity of this registry incarnation.
    pub owner_id: Uuid,
    /// Maximum number of retained distinct interface owners.
    pub max_interfaces: usize,
    /// Interfaces retaining a capture lease.
    pub used_interfaces: usize,
    /// Maximum simultaneously retained interfaces.
    pub peak_interfaces: usize,
    /// Shared capture/native/model/runtime allowance.
    pub max_bytes: usize,
    /// Combined reservation under the same aggregate admission limit.
    pub total_bytes: usize,
    /// Bytes held by an exclusive capture interface lease.
    pub capture_bytes: usize,
    /// Independent model, source and staging reservations.
    pub runtime_bytes: usize,
    /// Maximum combined reservation since construction.
    pub peak_bytes: usize,
    /// Refused attempts to reacquire an interface that still has an owner.
    pub refused_occupied_interface: u64,
    /// Refused distinct interface attempts at the count limit.
    pub refused_interface_count: u64,
    /// Refused native capture byte requests.
    pub refused_capture_bytes: u64,
    /// Refused independent model/source/staging byte requests.
    pub refused_runtime_bytes: u64,
}

impl EthernetCaptureRegistry {
    /// Validate and install the original process-wide registry.
    pub fn new(max_interfaces: usize, max_bytes: usize) -> DriverResult<Arc<Self>> {
        let local = LocalRegistry::new(max_interfaces, max_bytes)?;
        Ok(Arc::new(Self {
            backing: RegistryBacking::Local(local),
        }))
    }

    /// Retain the exact original host registry for a native connector.
    ///
    /// # Safety
    /// The installing host provides and retains this original scoped table through the call.
    pub unsafe fn from_abi(raw: NgHostEthernetCapture) -> Result<Self, u32> {
        // SAFETY: The installing host keeps its original registry published until retained.
        let registry = unsafe { NativeEthernetCapture::from_abi(raw) }?;
        Ok(Self {
            backing: RegistryBacking::Native(registry),
        })
    }

    /// Reserve one real interface index.
    pub fn acquire(
        self: &Arc<Self>,
        interface_index: u32,
        retained_bytes: usize,
    ) -> DriverResult<EthernetCaptureLease> {
        let owner = match &self.backing {
            RegistryBacking::Local(local) => {
                local.acquire(interface_index, retained_bytes)?;
                LeaseOwner::Local(Arc::clone(self))
            }
            RegistryBacking::Native(native) => {
                LeaseOwner::Native(native.acquire(NgEthernetLeaseRequest {
                    interface_index,
                    kind: NG_ETHERNET_CAPTURE_LEASE,
                    bytes: retained_bytes as u64,
                })?)
            }
        };
        Ok(EthernetCaptureLease {
            interface_index,
            owner: Some(owner),
        })
    }

    /// Reserve model, source and staging capacity independent of interface liveness.
    pub fn reserve_runtime(self: &Arc<Self>, bytes: usize) -> DriverResult<EthernetRuntimeLease> {
        let owner = match &self.backing {
            RegistryBacking::Local(local) => {
                local.reserve_runtime(bytes)?;
                LeaseOwner::Local(Arc::clone(self))
            }
            RegistryBacking::Native(native) => {
                LeaseOwner::Native(native.acquire(NgEthernetLeaseRequest {
                    interface_index: 0,
                    kind: NG_ETHERNET_RUNTIME_LEASE,
                    bytes: bytes as u64,
                })?)
            }
        };
        Ok(EthernetRuntimeLease {
            bytes,
            owner: Some(owner),
        })
    }

    /// Current conservative byte admission across all original owners.
    pub fn reserved_bytes(&self) -> DriverResult<usize> {
        match &self.backing {
            RegistryBacking::Local(local) => local.reserved_bytes(),
            RegistryBacking::Native(native) => native.observation().map(|value| value.total_bytes),
        }
    }

    /// Observe the original registry and its accrued refusal counters.
    pub fn observation(&self) -> DriverResult<EthernetCaptureObservation> {
        match &self.backing {
            RegistryBacking::Local(local) => local.observation(),
            RegistryBacking::Native(native) => native.observation(),
        }
    }
}

impl LocalRegistry {
    /// Validate the startup count limit before any capture can open.
    fn new(max_interfaces: usize, max_bytes: usize) -> DriverResult<Self> {
        if !(1..=1024).contains(&max_interfaces) || max_bytes == 0 {
            return Err(DriverError::ConfigurationError(
                "Ethernet capture interface limit must be within 1..=1024".into(),
            ));
        }
        Ok(Self {
            owner_id: Uuid::new_v4(),
            state: Mutex::new(RegistryState {
                interfaces: BTreeMap::new(),
                retained_bytes: 0,
                runtime_bytes: 0,
                peak_interfaces: 0,
                peak_bytes: 0,
                refused_occupied_interface: 0,
                refused_interface_count: 0,
                refused_capture_bytes: 0,
                refused_runtime_bytes: 0,
            }),
            max_interfaces,
            max_bytes,
            faulted: AtomicBool::new(false),
        })
    }

    /// Reserve one real interface index; aliases cannot create a second owner.
    fn acquire(&self, interface_index: u32, retained_bytes: usize) -> DriverResult<()> {
        if interface_index == 0 || retained_bytes == 0 {
            return Err(DriverError::ConfigurationError(
                "Ethernet interface index must be nonzero".into(),
            ));
        }
        let mut state = self.state.lock().map_err(|_| {
            self.faulted.store(true, Ordering::Release);
            DriverError::ServiceUnavailable
        })?;
        // A release can fault the registry while this acquisition waits for the lock.
        if self.faulted.load(Ordering::Acquire) {
            return Err(DriverError::ServiceUnavailable);
        }
        if state.interfaces.contains_key(&interface_index) {
            state.refused_occupied_interface = state.refused_occupied_interface.saturating_add(1);
            return Err(DriverError::ResourceExhausted {
                resource: format!(
                    "Ethernet interface {interface_index} already has a retained capture owner"
                ),
            });
        }
        if state.interfaces.len() >= self.max_interfaces {
            state.refused_interface_count = state.refused_interface_count.saturating_add(1);
            return Err(DriverError::ResourceExhausted {
                resource: "Ethernet capture interface count".into(),
            });
        }
        let remaining = self.max_bytes - state.runtime_bytes;
        let Some(capture_bytes) = state
            .retained_bytes
            .checked_add(retained_bytes)
            .filter(|&bytes| bytes <= remaining)
        else {
            state.refused_capture_bytes = state.refused_capture_bytes.saturating_add(1);
            return Err(DriverError::ResourceExhausted {
                resource: "Ethernet capture retained bytes".into(),
            });
        };
        state.interfaces.insert(interface_index, retained_bytes);
        state.retained_bytes = capture_bytes;
        state.peak_interfaces = state.peak_interfaces.max(state.interfaces.len());
        state.peak_bytes = state.peak_bytes.max(capture_bytes + state.runtime_bytes);
        Ok(())
    }

    /// Reserve model/source/staging capacity before constructing its bounded owner.
    /// The lease is independent of interface liveness: a retained model stays charged
    /// through reconnects, and session storage remains charged until all sources stop.
    fn reserve_runtime(&self, bytes: usize) -> DriverResult<()> {
        if bytes == 0 {
            return Err(DriverError::ConfigurationError(
                "Ethernet runtime byte reservation must be nonzero".into(),
            ));
        }
        let mut state = self.state.lock().map_err(|_| {
            self.faulted.store(true, Ordering::Release);
            DriverError::ServiceUnavailable
        })?;
        if self.faulted.load(Ordering::Acquire) {
            return Err(DriverError::ServiceUnavailable);
        }
        let remaining = self.max_bytes - state.retained_bytes;
        let Some(runtime_bytes) = state
            .runtime_bytes
            .checked_add(bytes)
            .filter(|&bytes| bytes <= remaining)
        else {
            state.refused_runtime_bytes = state.refused_runtime_bytes.saturating_add(1);
            return Err(DriverError::ResourceExhausted {
                resource: "Ethernet native/model/runtime retained bytes".into(),
            });
        };
        state.runtime_bytes = runtime_bytes;
        state.peak_bytes = state.peak_bytes.max(runtime_bytes + state.retained_bytes);
        Ok(())
    }

    /// Current conservative byte admission across all native and runtime owners.
    fn reserved_bytes(&self) -> DriverResult<usize> {
        let state = self.state.lock().map_err(|_| {
            self.faulted.store(true, Ordering::Release);
            DriverError::ServiceUnavailable
        })?;
        if self.faulted.load(Ordering::Acquire) {
            return Err(DriverError::ServiceUnavailable);
        }
        state
            .retained_bytes
            .checked_add(state.runtime_bytes)
            .ok_or_else(|| {
                DriverError::InvalidStateError("Ethernet reservation accounting overflowed".into())
            })
    }

    /// Observe the original leases and refusal reasons without opening a capture handle.
    fn observation(&self) -> DriverResult<EthernetCaptureObservation> {
        let state = self.state.lock().map_err(|_| {
            self.faulted.store(true, Ordering::Release);
            DriverError::ServiceUnavailable
        })?;
        if self.faulted.load(Ordering::Acquire) {
            return Err(DriverError::ServiceUnavailable);
        }
        Ok(EthernetCaptureObservation {
            owner_id: self.owner_id,
            max_interfaces: self.max_interfaces,
            used_interfaces: state.interfaces.len(),
            peak_interfaces: state.peak_interfaces,
            max_bytes: self.max_bytes,
            total_bytes: state.retained_bytes + state.runtime_bytes,
            capture_bytes: state.retained_bytes,
            runtime_bytes: state.runtime_bytes,
            peak_bytes: state.peak_bytes,
            refused_occupied_interface: state.refused_occupied_interface,
            refused_interface_count: state.refused_interface_count,
            refused_capture_bytes: state.refused_capture_bytes,
            refused_runtime_bytes: state.refused_runtime_bytes,
        })
    }

    /// Return only this runtime owner's admission, never a live interface reservation.
    fn release_runtime(&self, bytes: usize) -> DriverResult<()> {
        let mut state = self.state.lock().map_err(|_| {
            self.faulted.store(true, Ordering::Release);
            DriverError::ServiceUnavailable
        })?;
        state.runtime_bytes = state.runtime_bytes.checked_sub(bytes).ok_or_else(|| {
            self.faulted.store(true, Ordering::Release);
            DriverError::InvalidStateError("Ethernet runtime byte accounting underflowed".into())
        })?;
        Ok(())
    }

    fn release(&self, interface_index: u32) -> DriverResult<()> {
        let mut state = self.state.lock().map_err(|_| {
            self.faulted.store(true, Ordering::Release);
            DriverError::ServiceUnavailable
        })?;
        let Some(bytes) = state.interfaces.remove(&interface_index) else {
            self.faulted.store(true, Ordering::Release);
            return Err(DriverError::InvalidStateError(
                "Ethernet capture lease was absent during release".into(),
            ));
        };
        state.retained_bytes = state.retained_bytes.checked_sub(bytes).ok_or_else(|| {
            self.faulted.store(true, Ordering::Release);
            DriverError::InvalidStateError(
                "Ethernet capture retained byte accounting underflowed".into(),
            )
        })?;
        Ok(())
    }
}

enum LeaseOwner {
    Local(Arc<EthernetCaptureRegistry>),
    Native(NativeEthernetLease),
}

impl LeaseOwner {
    fn retire(
        self,
        release_local: impl FnOnce(&LocalRegistry) -> DriverResult<()>,
    ) -> DriverResult<()> {
        match self {
            Self::Native(lease) => lease.release(),
            Self::Local(registry) => match &registry.backing {
                RegistryBacking::Local(local) => release_local(local),
                RegistryBacking::Native(_) => Err(DriverError::ServiceUnavailable),
            },
        }
    }
}

/// One model/session's host-wide logical admission, retained by the actual owner.
pub struct EthernetRuntimeLease {
    bytes: usize,
    owner: Option<LeaseOwner>,
}

impl EthernetRuntimeLease {
    /// Capacity guaranteed to this owner before any of its allocation starts.
    pub const fn bytes(&self) -> usize {
        self.bytes
    }

    /// Confirm return after model/source/sample owners and their work have ended.
    pub fn release(mut self) -> DriverResult<()> {
        self.owner
            .take()
            .ok_or_else(|| {
                DriverError::InvalidStateError("Ethernet runtime lease was already released".into())
            })?
            .retire(|registry| registry.release_runtime(self.bytes))
    }
}

impl Drop for EthernetRuntimeLease {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            if let Err(error) = owner.retire(|registry| registry.release_runtime(self.bytes)) {
                tracing::error!(bytes=self.bytes, %error, "Ethernet registry remains faulted after runtime release failure");
            }
        }
    }
}

/// A retained capture owner's exclusive physical-interface reservation.
pub struct EthernetCaptureLease {
    interface_index: u32,
    owner: Option<LeaseOwner>,
}

impl EthernetCaptureLease {
    /// Confirm release after the actual capture handle and worker have ended.
    pub fn release(mut self) -> DriverResult<()> {
        match self.owner.take() {
            Some(owner) => owner.retire(|registry| registry.release(self.interface_index)),
            None => Err(DriverError::InvalidStateError(
                "Ethernet capture lease was already released".into(),
            )),
        }
    }
}

impl Drop for EthernetCaptureLease {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            if let Err(error) = owner.retire(|registry| registry.release(self.interface_index)) {
                tracing::error!(interface_index=self.interface_index, error=%error, "Ethernet capture registry remains faulted after lease release failure");
            }
        }
    }
}
