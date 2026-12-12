//! Immutable latest-state and multi-version delta observation port (P06.15).
//!
//! Replaces lock-held `MonitorSnapshots` callbacks with detached `Arc<dyn ObservedDeviceState>`
//! handles backed directly by immutable `Arc<ChannelStateVersion>` snapshots so WebSocket
//! encoding runs completely outside southward collection critical sections.

use chrono::{DateTime, Utc};
use ng_gateway_models::{key::SnapshotScope, sample::PointSample};
use std::{ops::ControlFlow, sync::Arc};

/// Client-acknowledged device state cursor `(activation_generation, version)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ObservationCursor {
    /// Monotonic channel activation generation owning the device topology.
    pub activation_generation: u64,
    /// Monotonic channel state version at which the observed device was last acknowledged.
    pub version: u64,
}

/// Callback visiting borrowed `(point_key, PointSample)` pairs outside any state critical section.
pub type ObservedSampleVisitor<'a> = dyn FnMut(&Arc<str>, &PointSample) -> ControlFlow<()> + 'a;

/// Detached immutable device state snapshot or delta view backed directly by `ChannelStateVersion`.
///
/// Calling any method performs zero state locking and retains only the immutable version handle
/// until serialization completes.
pub trait ObservedDeviceState: Send + Sync {
    /// Stable device identifier.
    fn device_id(&self) -> i32;
    /// Channel identifier currently owning this device.
    fn channel_id(&self) -> i32;
    /// Borrowed device name.
    fn device_name(&self) -> &str;
    /// Monotonic channel activation generation owning this observation.
    fn activation_generation(&self) -> u64;
    /// Exact channel state version of this observation.
    fn version(&self) -> u64;
    /// Last gateway update timestamp for this device, absent for an empty baseline.
    fn last_update(&self) -> Option<DateTime<Utc>>;
    /// Physical byte charge of the immutable version header pinned by this view.
    /// Shared pages and variable payloads have separate leases. Unmetered sources return None.
    fn version_header_bytes(&self) -> Option<usize>;
    /// Number of entries emitted in `scope` for this observation (full snapshot or delta).
    fn scope_count(&self, scope: SnapshotScope) -> usize;
    /// Visit entries in `scope` in deterministic slot order, stopping immediately on `Break`.
    fn visit_scope(&self, scope: SnapshotScope, visit: &mut ObservedSampleVisitor<'_>);
}

/// Outcome of observing one device relative to a subscriber's last acknowledged cursor.
pub enum DeviceObservation {
    /// Device state has not changed since `since`; caller omits this device from the batch.
    Unchanged,
    /// Complete device baseline snapshot (first subscribe, activation generation change,
    /// invalid cursor, or change ratio exceeding the delta threshold).
    Snapshot(Arc<dyn ObservedDeviceState>),
    /// Exact multi-version delta covering every point modified strictly after `base_version`
    /// up to `state.version()` within the same `activation_generation`.
    Delta {
        /// Client-acknowledged base version from which this delta applies cleanly.
        base_version: u64,
        /// Immutable handle emitting only points updated in `(base_version, version]`.
        state: Arc<dyn ObservedDeviceState>,
    },
}

/// Topology binding captured before assembling one resource's data.
#[derive(Clone, Copy)]
pub enum ObservationBinding {
    Device { id: i32, generation: u64 },
    Channel { id: i32, generation: u64 },
}

/// Read-only observation port returning detached immutable device state and delta views.
pub trait RuntimeObservationPort: Send + Sync {
    /// Capture the current installed channel generation for metrics admission.
    fn channel_generation(&self, channel_id: i32) -> Option<u64>;

    /// Run an enqueue synchronously while these source generations are still published.
    fn admit_current(&self, bindings: &[ObservationBinding], commit: &mut dyn FnMut()) -> bool;

    /// Resolve the installed runtime's current device-to-channel identity.
    fn device_channel_id(&self, device_id: i32) -> Option<i32>;

    /// Observe `device_id` relative to the subscriber's last acknowledged cursor.
    ///
    /// Returns `None` if the device is not registered in the current runtime.
    fn observe_device(
        &self,
        device_id: i32,
        since: Option<ObservationCursor>,
    ) -> Option<DeviceObservation>;
}
