use ng_gateway_models::generation::ActivationGeneration;
use ng_gateway_native::sample_batch::PendingIngress;
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use tokio::runtime::Handle;
pub mod bus;
pub(crate) mod commissioning;
#[cfg(all(ng_measurement, unix))]
pub mod commissioning_observation;
pub mod index;
pub(crate) mod ingress;
pub(crate) mod internal;
mod lifecycle;
pub mod loader;
mod manager;
mod material_quota;
pub(crate) mod native_driver;
pub(crate) mod native_material;
pub(crate) mod native_models;
pub mod observations;
pub mod observer;
mod queries;
#[cfg(ng_measurement)]
pub mod snapshot_observation;
pub(crate) mod state;
pub(crate) mod topology;

use self::{
    index::RuntimeIndex,
    loader::SouthwardRegistry,
    native_driver::RuntimeDriver,
    state::{dirty::DirtyQueue, slots::SlotDirectory},
};
use crate::{
    capability::InstalledDefinitions,
    collection::plan::ChannelCollectionPlanner,
    southward::{
        ingress::{capacity::RetainedStateQuotaOwner, ChannelSampleIngress},
        loader::SouthwardRegistration,
        material_quota::MaterialQuotaOwner,
        native_models::RuntimeChannelView,
        topology::ChannelCandidateState,
    },
};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use ng_gateway_common::metrics::{southward::SouthwardChannelMetricHandles, NGMetricsHub};
use ng_gateway_domain::{ports::channel_activation::Attempt, settings::Southward};
use ng_gateway_sdk::{
    engineering::Originals,
    ingress::IngressGeneration,
    revocation::Authority,
    southward::{
        transport::ethernet::EthernetCaptureRegistry,
        types::{DeviceState, Status},
        RuntimeDevice,
    },
    supervision::state::ConnectionState,
};
use std::sync::{atomic::AtomicUsize, Arc};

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
    /// Database device identifier.
    pub device_id: i32,
    /// Owning channel identifier.
    pub channel_id: i32,
    /// Immutable device name.
    pub device_name: String,
    /// Immutable device type label.
    pub device_type: String,
    /// Configured enablement status.
    pub status: Status,
    /// Current runtime activity state.
    pub state: DeviceState,
    /// Last data collection timestamp.
    pub last_collection: Option<DateTime<Utc>>,
    /// Last data change timestamp.
    pub last_data_change: Option<DateTime<Utc>>,
}

/// This claim lives with the actual installation. Losing a DB reply cannot give
/// a later request permission to reinstall an already switched read map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InstalledAttempt {
    pub(crate) owner: Attempt,
    pub(crate) topology: ActivationGeneration,
    pub(crate) association: Option<IngressGeneration>,
    /// A failed acknowledgement must remain visible even if persisting
    /// the blocked diagnostic was itself unavailable.
    pub(crate) retry_required: bool,
}

/// Active channel instance with driver and metadata.
#[derive(Clone)]
pub struct ChannelInstance {
    /// Persisted desired revision represented by this runtime instance.
    pub configuration_revision: u64,
    pub(crate) confirmation: Option<InstalledAttempt>,
    /// Current host admission binding and authoritative state store owner; replaced together with this instance.
    pub(crate) ingress: Arc<ChannelSampleIngress>,
    /// Capability-fenced compiled collection plan cache bound to this activation.
    pub(crate) collection_planner: Arc<ChannelCollectionPlanner>,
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
/// This struct groups the mutable runtime tables, dense generational slot
/// directory, O(dirty) wake queue, and retained memory domains shared across
/// southward submodules.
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
    /// Logical retained sample bytes reserved across every active channel state store.
    pub(crate) ingress_bytes: Arc<AtomicUsize>,
    /// Physical retained memory budget backing all CoW state versions, pages, and payloads.
    pub(crate) retained_memory: ByteBudget,
    /// Policy and diagnostics on the authoritative logical retained counters.
    pub(crate) retained_state_quota: Arc<RetainedStateQuotaOwner>,
    /// Poll results and report patch staging share this budget until disposition.
    pub(crate) pending_ingress: PendingIngress,
    /// Southward runtime configuration limits and retry intervals.
    pub(crate) southward_cfg: Arc<Southward>,
    /// Aggregated runtime index (channels, devices, points, actions, mappings).
    pub(crate) index: Arc<RuntimeIndex>,
    /// Process-wide dense generational slot directory (`DeviceKey` / `PointKey`).
    pub(crate) slot_directory: Arc<SlotDirectory>,
    /// O(dirty), generation-fenced device wake queue and pre-allocated dirty bitmaps.
    pub(crate) dirty_queue: Arc<DirtyQueue>,
}

/// High-performance southward manager with connection pooling and health monitoring.
#[derive(Clone)]
pub struct NGSouthwardManager {
    /// Exact process original retained for actual driver output construction.
    pub(crate) allocation_budget: ByteBudget,
    /// Shared across staged, installed and retiring immutable driver models.
    pub(crate) model_budget: ByteBudget,
    pub(super) host_runtime: Handle,
    /// Aggregated runtime state (index + slot directory + dirty queue + retained domains).
    pub(crate) runtime: Arc<SouthwardRuntime>,
    /// Driver registry for creating new drivers.
    pub(crate) southward_registry: SouthwardRegistry,
    /// Metrics hub (single source of truth).
    pub(crate) metrics_hub: Arc<NGMetricsHub>,
}
