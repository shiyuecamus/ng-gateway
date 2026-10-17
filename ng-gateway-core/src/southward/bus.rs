//! Coalesced notifications for authoritative southward state.
//!
//! No point value lives in this bus. Notify retains one wake permit while the
//! forwarder is busy; periodic reconciliation also retries sink admission.

use ng_gateway_sdk::ingress::IngressError;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::Notify;

/// A bounded wake permit and the host configuration generation allocator.
#[derive(Debug, Default)]
pub struct SouthwardDataBus {
    notify: Notify,
    next_configuration: AtomicU64,
    lifecycle_dirty: AtomicBool,
}

impl SouthwardDataBus {
    /// Create a wake bus without a second copy of latest point values.
    pub fn new() -> Self {
        Self::default()
    }

    /// Coalesce concurrent notifications into one pending wake.
    pub fn notify(&self) {
        self.notify.notify_one();
    }

    /// Await a change, then rescan authoritative state.
    pub async fn notified(&self) {
        self.notify.notified().await;
    }

    /// Request topology/lifecycle reconciliation without retaining event payloads.
    pub(crate) fn notify_lifecycle(&self) {
        self.lifecycle_dirty.store(true, Ordering::Release);
        self.notify();
    }

    /// Consume the coalesced control-plane scan request.
    pub(crate) fn take_lifecycle_dirty(&self) -> bool {
        self.lifecycle_dirty.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn next_configuration_epoch(&self) -> Result<u64, IngressError> {
        self.next_configuration
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                value.checked_add(1)
            })
            .map(|previous| previous + 1)
            .map_err(|_| IngressError::RevisionExhausted)
    }
}
