//! Immutable latest-state and multi-version delta observation port.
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

/// A subscription selects all points, a bounded page of stable names or
/// explicit persistent point identities. Page offsets count matched bindings.
#[derive(Clone, Copy, Debug)]
pub enum ObservationFilter<'a> {
    All,
    Page {
        offset: u32,
        limit: u16,
        query: &'a str,
        scope: Option<SnapshotScope>,
    },
    Points(&'a [i32]),
}

/// Slot positions are relative to the device in one immutable topology.
#[derive(Clone, Debug)]
pub enum ObservationSlots {
    All,
    Selected(Arc<[u32]>),
}

/// The immutable selection is invalid after replacement of its activation.
#[derive(Clone, Debug)]
pub struct DeviceProjection {
    pub device_id: i32,
    pub channel_id: i32,
    pub activation_generation: u64,
    pub matched: u32,
    pub selected: u32,
    pub slots: ObservationSlots,
}

/// Visit one stable device-relative slot and its original scope, outside all data locks.
pub type ObservedSampleVisitor<'a> =
    dyn FnMut(u32, SnapshotScope, &PointSample) -> ControlFlow<()> + 'a;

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
    /// Visit the inclusive slot suffix. A break must stop the tree walk, not
    /// just suppress callbacks. Return the number of inspected leaf entries.
    fn visit_from(&self, start: u32, visit: &mut ObservedSampleVisitor<'_>) -> usize;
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
#[derive(Clone)]
pub enum ObservationBinding {
    /// The subscription is still installed, independent of individual gaps.
    DeviceTopology {
        id: i32,
        generation: u64,
    },
    Device {
        id: i32,
        generation: u64,
    },
    /// A data fragment or receipt pinned to one immutable device version.
    FrozenDevice {
        id: i32,
        generation: u64,
        version: u64,
        slots: ObservationSlots,
    },
    Channel {
        id: i32,
        generation: u64,
    },
}

/// Read-only observation port returning detached immutable device state and delta views.
pub trait RuntimeObservationPort: Send + Sync {
    /// Capture the current installed channel generation for metrics admission.
    fn channel_generation(&self, channel_id: i32) -> Option<u64>;

    /// Run an enqueue synchronously while these source generations are still published.
    fn admit_current(&self, bindings: &[ObservationBinding], commit: &mut dyn FnMut()) -> bool;

    /// Resolve a bounded point selection after the device permission check.
    fn select_device(
        &self,
        device_id: i32,
        filter: ObservationFilter<'_>,
    ) -> Option<DeviceProjection>;

    /// Observe exactly this topology and filter. A retired projection returns None.
    fn observe_device(
        &self,
        projection: &DeviceProjection,
        since: Option<ObservationCursor>,
    ) -> Option<DeviceObservation>;
}
