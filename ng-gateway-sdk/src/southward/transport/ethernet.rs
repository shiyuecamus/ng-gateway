//! Host-owned Ethernet interface and native/model/runtime byte admission.
//!
//! Drivers resolve the actual interface index in their network namespace before
//! acquiring. A capture owner retains its lease through confirmed stop/join;
//! dropping an HTTP waiter or a connector facade does not release the interface.

use crate::error::{DriverError, DriverResult};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

/// One bounded registry injected by the host, never duplicated inside a dylib.
pub struct EthernetCaptureRegistry {
    state: Mutex<RegistryState>,
    max_interfaces: usize,
    max_bytes: usize,
    faulted: AtomicBool,
}

struct RegistryState {
    interfaces: BTreeMap<u32, usize>,
    retained_bytes: usize,
    runtime_bytes: usize,
}

impl EthernetCaptureRegistry {
    /// Validate the startup count limit before any capture can open.
    pub fn new(max_interfaces: usize, max_bytes: usize) -> DriverResult<Arc<Self>> {
        if !(1..=1024).contains(&max_interfaces) || max_bytes == 0 {
            return Err(DriverError::ConfigurationError(
                "Ethernet capture interface limit must be within 1..=1024".into(),
            ));
        }
        Ok(Arc::new(Self {
            state: Mutex::new(RegistryState {
                interfaces: BTreeMap::new(),
                retained_bytes: 0,
                runtime_bytes: 0,
            }),
            max_interfaces,
            max_bytes,
            faulted: AtomicBool::new(false),
        }))
    }

    /// Reserve one real interface index; aliases cannot create a second owner.
    pub fn acquire(
        self: &Arc<Self>,
        interface_index: u32,
        retained_bytes: usize,
    ) -> DriverResult<EthernetCaptureLease> {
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
            return Err(DriverError::ResourceExhausted {
                resource: format!(
                    "Ethernet interface {interface_index} already has a retained capture owner"
                ),
            });
        }
        if state.interfaces.len() >= self.max_interfaces {
            return Err(DriverError::ResourceExhausted {
                resource: "Ethernet capture interface count".into(),
            });
        }
        let total = state
            .retained_bytes
            .checked_add(retained_bytes)
            .filter(|value| {
                value
                    .checked_add(state.runtime_bytes)
                    .is_some_and(|total| total <= self.max_bytes)
            })
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "Ethernet capture retained bytes".into(),
            })?;
        state.interfaces.insert(interface_index, retained_bytes);
        state.retained_bytes = total;
        Ok(EthernetCaptureLease {
            interface_index,
            registry: Some(Arc::clone(self)),
        })
    }

    /// Reserve model/source/staging capacity before constructing its bounded owner.
    /// The lease is independent of interface liveness: a retained model stays charged
    /// through reconnects, and session storage remains charged until all sources stop.
    pub fn reserve_runtime(self: &Arc<Self>, bytes: usize) -> DriverResult<EthernetRuntimeLease> {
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
        let runtime_bytes = state
            .runtime_bytes
            .checked_add(bytes)
            .filter(|next| {
                next.checked_add(state.retained_bytes)
                    .is_some_and(|total| total <= self.max_bytes)
            })
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "Ethernet native/model/runtime retained bytes".into(),
            })?;
        state.runtime_bytes = runtime_bytes;
        Ok(EthernetRuntimeLease {
            bytes,
            registry: Some(Arc::clone(self)),
        })
    }

    /// Current conservative byte admission across all native and runtime owners.
    pub fn reserved_bytes(&self) -> DriverResult<usize> {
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

/// One model/session's host-wide logical admission, retained by the actual owner.
pub struct EthernetRuntimeLease {
    bytes: usize,
    registry: Option<Arc<EthernetCaptureRegistry>>,
}

impl EthernetRuntimeLease {
    /// Capacity guaranteed to this owner before any of its allocation starts.
    pub const fn bytes(&self) -> usize {
        self.bytes
    }

    /// Confirm return after model/source/sample owners and their work have ended.
    pub fn release(mut self) -> DriverResult<()> {
        self.registry
            .take()
            .ok_or_else(|| {
                DriverError::InvalidStateError("Ethernet runtime lease was already released".into())
            })?
            .release_runtime(self.bytes)
    }
}

impl Drop for EthernetRuntimeLease {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.take() {
            if let Err(error) = registry.release_runtime(self.bytes) {
                tracing::error!(bytes=self.bytes, %error, "Ethernet registry remains faulted after runtime release failure");
            }
        }
    }
}

/// A retained capture owner's exclusive physical-interface reservation.
pub struct EthernetCaptureLease {
    interface_index: u32,
    registry: Option<Arc<EthernetCaptureRegistry>>,
}

impl EthernetCaptureLease {
    /// Confirm release after the actual capture handle and worker have ended.
    pub fn release(mut self) -> DriverResult<()> {
        match self.registry.take() {
            Some(registry) => registry.release(self.interface_index),
            None => Err(DriverError::InvalidStateError(
                "Ethernet capture lease was already released".into(),
            )),
        }
    }
}

impl Drop for EthernetCaptureLease {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.take() {
            if let Err(error) = registry.release(self.interface_index) {
                tracing::error!(interface_index=self.interface_index, error=%error, "Ethernet capture registry remains faulted after lease release failure");
            }
        }
    }
}
