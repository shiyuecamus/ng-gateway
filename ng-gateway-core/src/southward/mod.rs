use ng_gateway_native::sample_batch::PendingIngress;
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use tokio::runtime::Handle;
pub mod bus;
pub mod index;
pub(crate) mod ingress;
pub(crate) mod internal;
mod lifecycle;
pub mod loader;
mod manager;
mod material_quota;
pub(crate) mod native_driver;
pub(crate) mod native_material;
mod native_models;
pub mod observer;
mod queries;
pub(crate) mod snapshot_cache;
mod snapshot_gc;
pub mod snapshot_observation;
pub(crate) mod topology;

use self::{
    index::RuntimeIndex, loader::SouthwardRegistry, native_driver::RuntimeDriver,
    snapshot_cache::SnapshotScope, snapshot_gc::SnapshotGcRuntime,
};

use crate::{
    capability::InstalledDefinitions,
    southward::{
        ingress::{capacity::RetainedStateQuotaOwner, ChannelSampleIngress, SampleAllocation},
        loader::SouthwardRegistration,
        material_quota::MaterialQuotaOwner,
        native_models::RuntimeChannelView,
        topology::ChannelCandidateState,
    },
};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use ng_gateway_common::metrics::{southward::SouthwardChannelMetricHandles, NGMetricsHub};
use ng_gateway_models::sample::PointSample;
use ng_gateway_sdk::{
    engineering::Originals,
    revocation::Authority,
    southward::{
        transport::ethernet::EthernetCaptureRegistry,
        types::{DeviceState, Status},
        RuntimeDevice,
    },
    supervision::state::ConnectionState,
};
use std::{
    collections::HashMap,
    sync::{atomic::AtomicUsize, Arc},
};

// === Public aliases / data structures used across southward and other modules ===

/// Filter used when resolving connected devices for subscription synchronization.
#[derive(Debug, Clone)]
pub enum SubscriptionFilter {
    /// Match all devices that currently belong to connected channels.
    AllDevices,
    /// Match the provided device identifiers.
    DeviceIds(Shared<[i32]>),
}

/// Snapshot describing a currently connected device instance.
#[derive(Debug, Clone)]
pub struct ConnectedDeviceSnapshot {
    /// Device identifier.
    pub device_id: i32,
    /// Device name.
    pub device_name: Arc<str>,
    /// Device type.
    pub device_type: Arc<str>,
    /// Owning channel identifier.
    pub channel_id: i32,
    /// Owning channel name.
    pub channel_name: Arc<str>,
    /// Last activity timestamp recorded on the channel.
    pub last_activity: DateTime<Utc>,
}

/// Basic device info snapshot for observability/monitoring UIs.
#[derive(Debug, Clone)]
pub struct DeviceBasicSnapshot {
    pub device_id: i32,
    pub channel_id: i32,
    pub device_name: String,
    pub device_type: String,
    pub status: Status,
    pub state: DeviceState,
    pub last_collection: Option<DateTime<Utc>>,
    pub last_data_change: Option<DateTime<Utc>>,
}

/// Per-point snapshot entry stored in `DeviceDataSnapshot`.
///
/// Receipt timing is independent of state changes and source timestamps.
#[derive(Debug)]
pub struct PointSnapshotEntry {
    /// Monotonic time of the most recent source observation.
    pub last_observed_ms: u64,
    /// Monotonic state revision within this point's snapshot lifetime.
    pub revision: u64,
    /// Source-observation cadence, separate from semantic change detection.
    pub observation_revision: u64,
    /// Accounting owned only by the authoritative entry, never snapshot clones.
    pub(crate) allocation: Option<SampleAllocation>,
    /// Complete source evidence and gateway freshness.
    pub sample: PointSample,
}

/// Device data snapshot containing the latest telemetry and attribute values.
///
/// This snapshot is maintained for each device and updated whenever new data arrives.
/// It is used to provide full data snapshots to northward apps when they subscribe to devices.
#[derive(Debug, Clone)]
pub struct DeviceDataSnapshot {
    /// A coalesced forwarder wake, never a destination delivery receipt.
    pub(crate) wake_pending: bool,
    /// Device identifier.
    pub device_id: i32,
    /// Device name.
    pub device_name: Arc<str>,
    /// Latest telemetry values (`point_id` -> snapshot entry).
    ///
    /// `point_id` is the primary key for hot-path change detection.
    pub telemetry: HashMap<i32, PointSnapshotEntry>,
    /// Latest client attributes (`point_id` -> snapshot entry).
    pub client_attributes: HashMap<i32, PointSnapshotEntry>,
    /// Latest shared attributes (`point_id` -> snapshot entry).
    pub shared_attributes: HashMap<i32, PointSnapshotEntry>,
    /// Latest server attributes (`point_id` -> snapshot entry).
    pub server_attributes: HashMap<i32, PointSnapshotEntry>,
    /// Cached mapping from `point_id` to `point_key` for points that have ever appeared in this snapshot.
    pub point_key_by_id: HashMap<i32, Arc<str>>,
    /// Timestamp of the last update (wall clock).
    pub last_update: DateTime<Utc>,
}

impl DeviceDataSnapshot {
    /// Look up the current sample in the original telemetry and attribute order.
    fn entry(&self, point_id: i32) -> Option<&PointSnapshotEntry> {
        self.telemetry
            .get(&point_id)
            .or_else(|| self.client_attributes.get(&point_id))
            .or_else(|| self.shared_attributes.get(&point_id))
            .or_else(|| self.server_attributes.get(&point_id))
    }

    /// Borrow the same authoritative point as the immutable lookup.
    fn entry_mut(&mut self, point_id: i32) -> Option<&mut PointSnapshotEntry> {
        self.telemetry
            .get_mut(&point_id)
            .or_else(|| self.client_attributes.get_mut(&point_id))
            .or_else(|| self.shared_attributes.get_mut(&point_id))
            .or_else(|| self.server_attributes.get_mut(&point_id))
    }

    /// Borrow the authoritative table for an incoming sample in this scope.
    fn entries_mut(&mut self, scope: SnapshotScope) -> &mut HashMap<i32, PointSnapshotEntry> {
        match scope {
            SnapshotScope::Telemetry => &mut self.telemetry,
            SnapshotScope::ClientAttribute => &mut self.client_attributes,
            SnapshotScope::SharedAttribute => &mut self.shared_attributes,
            SnapshotScope::ServerAttribute => &mut self.server_attributes,
        }
    }

    /// Retire rows whose registered key no longer matches their original point identity.
    fn retain_registered(&mut self, registered: &HashMap<i32, Arc<str>>) {
        let retain = |point_id: &i32, entry: &mut PointSnapshotEntry| {
            registered
                .get(point_id)
                .is_some_and(|key| key == &entry.sample.point_key)
        };
        self.telemetry.retain(retain);
        self.client_attributes.retain(retain);
        self.shared_attributes.retain(retain);
        self.server_attributes.retain(retain);
        self.point_key_by_id
            .retain(|point_id, key| registered.get(point_id) == Some(key));
    }
}

/// Active channel instance with driver and metadata.
#[derive(Clone)]
pub struct ChannelInstance {
    /// Persisted desired revision represented by this runtime instance.
    pub configuration_revision: u64,
    /// Current host admission binding; replaced together with this instance.
    pub(crate) ingress: Arc<ChannelSampleIngress>,
    /// Driver instance (direct, aligned with AppActor::plugin).
    pub(crate) driver: RuntimeDriver,
    /// Immutable definitions accepted from the issuing factory.
    pub(crate) definitions: InstalledDefinitions,
    /// Public certificate captured from this exact configured driver before transport activation.
    pub(crate) boot_certificate: Option<Shared<Buffer<u8>>>,
    /// Verified identity, display name and factory retained from this channel generation.
    pub(crate) registration: Arc<SouthwardRegistration>,
    /// Runtime channel (parsed and cached for driver init and updates).
    pub(crate) config: Arc<RuntimeChannelView>,
    /// Connection state (snapshot stream value).
    pub state: Arc<ConnectionState>,
    /// Channel status (enabled/disabled).
    pub status: Status,
    /// Southward per-channel metric handles (single source of truth in `NGMetricsHub`).
    pub prom: Arc<SouthwardChannelMetricHandles>,
    /// Cached driver label for metrics/logging (low-cardinality).
    pub driver_label: Arc<str>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last activity timestamp.
    pub last_activity: DateTime<Utc>,
}

impl ChannelInstance {
    /// Returns true when the channel is enabled.
    pub fn is_enabled(&self) -> bool {
        self.status == Status::Enabled
    }

    /// Returns true when the channel is configured as collectable (polling enabled + enabled).
    pub fn is_collectable_configured(&self) -> bool {
        self.is_enabled() && self.config.collectable()
    }

    /// Returns true when the channel is collectable at runtime (configured + connected).
    pub fn is_collectable_runtime(&self) -> bool {
        self.is_collectable_configured() && self.state.phase.is_connected()
    }

    /// Update the channel connection state snapshot.
    pub fn set_state(&mut self, state: Arc<ConnectionState>) {
        self.state = state;
    }

    /// Update the channel last activity timestamp.
    pub fn touch_activity(&mut self, now: DateTime<Utc>) {
        self.last_activity = now;
    }

    /// Snapshot the cached driver label (low-cardinality).
    pub fn snapshot_driver_label(&self) -> Arc<str> {
        Arc::clone(&self.driver_label)
    }
}

/// Active device instance with configuration and runtime data.
#[derive(Clone)]
pub struct DeviceInstance {
    /// Device configuration.
    pub config: Arc<dyn RuntimeDevice>,
    /// Device state.
    pub state: DeviceState,
    /// Device status.
    pub status: Status,
    /// Driver instance (direct, aligned with AppActor::plugin).
    pub(crate) driver: RuntimeDriver,
    /// Last data collection timestamp.
    pub last_collection: Option<DateTime<Utc>>,
    /// Last data change timestamp.
    pub last_data_change: Option<DateTime<Utc>>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
}

impl DeviceInstance {
    /// Update the device runtime status.
    pub fn set_status(&mut self, status: Status) {
        self.status = status;
    }

    /// Update the last collection timestamp.
    pub fn touch_last_collection(&mut self, now: DateTime<Utc>) {
        self.last_collection = Some(now);
    }

    /// Update the last data change timestamp.
    pub fn touch_last_data_change(&mut self, now: DateTime<Utc>) {
        self.last_data_change = Some(now);
    }
}

/// Aggregated southward runtime state.
///
/// This struct groups the mutable runtime tables and maintenance runtimes that are used across
/// multiple southward submodules.
///
/// # Notes
/// - This is **core-internal** only: it must not leak outside the `ng-gateway-core` crate.
/// - The runtime is designed for high concurrency: hot tables are backed by `DashMap`.
#[derive(Clone)]
pub(crate) struct SouthwardRuntime {
    /// Immutable-source reads share the gateway engineering owner and its actual job/byte limits.
    pub(crate) originals: Arc<dyn Originals>,
    /// Original worker and byte reservations across preparation and retained resources.
    pub(crate) material_quota: Arc<MaterialQuotaOwner>,

    /// The host's durable revocation authority is independent of channel replacement.
    pub(crate) revocations: Arc<dyn Authority>,
    /// Host-shared exclusive physical interface leases for native Ethernet captures.
    pub(crate) ethernet_captures: Arc<EthernetCaptureRegistry>,
    /// One owned candidate per channel, retained through cancellation or failed cleanup.
    pub(crate) candidates: Arc<DashMap<i32, ChannelCandidateState>>,
    /// Retained sample bytes reserved across every channel's authoritative state.
    pub(crate) ingress_bytes: Arc<AtomicUsize>,
    /// Actual current-state byte backing shared by all channel generations.
    pub(crate) retained_memory: ByteBudget,
    /// Policy and diagnostics on the same authoritative retained counters.
    pub(crate) retained_state_quota: Arc<RetainedStateQuotaOwner>,
    /// Poll results and report patch staging share this budget until disposition.
    pub(crate) pending_ingress: PendingIngress,
    /// Aggregated runtime index (channels, devices, points, actions, mappings).
    pub(crate) index: Arc<RuntimeIndex>,
    /// Device data snapshots: device_id -> DeviceDataSnapshot.
    pub(crate) device_snapshots: Arc<DashMap<i32, DeviceDataSnapshot>>,
    /// Maintenance of snapshots whose configured point identity was removed.
    pub(crate) snapshot_gc: Arc<SnapshotGcRuntime>,
}

/// High-performance southward manager with connection pooling and health monitoring.
#[derive(Clone)]
pub struct NGSouthwardManager {
    /// Exact process original retained for actual driver output construction.
    pub(crate) allocation_budget: ByteBudget,
    pub(super) host_runtime: Handle,
    /// Aggregated runtime state (index + caches + maintenance runtimes).
    pub(crate) runtime: Arc<SouthwardRuntime>,
    /// Driver registry for creating new drivers.
    pub(crate) southward_registry: SouthwardRegistry,
    /// Metrics hub (single source of truth).
    pub(crate) metrics_hub: Arc<NGMetricsHub>,
}
