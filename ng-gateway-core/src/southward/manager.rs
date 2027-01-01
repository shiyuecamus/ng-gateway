use super::{
    super::southward::index::RuntimeIndex,
    ingress::capacity::RetainedStateQuotaOwner,
    material_quota::MaterialQuotaOwner,
    state::{dirty::DirtyQueue, slots::SlotDirectory},
    NGSouthwardManager, SouthwardRuntime,
};
use crate::southward::loader::SouthwardRegistry;
use dashmap::DashMap;
use ng_gateway_common::metrics::{southward::SouthwardChannelMetricHandles, NGMetricsHub};
use ng_gateway_domain::{
    core::metrics::{ChannelStatsSnapshot, SouthwardManagerMetricsSnapshot},
    domain::configuration::ConfigurationState,
    error::{NGError, NGResult},
    settings::Southward,
    SouthwardManager,
};
use ng_gateway_models::identity::ConfigurationRevision;
use ng_gateway_native::sample_batch::PendingIngress;
use ng_gateway_runtime::execution::ProcessMemory;
use ng_gateway_sdk::{
    engineering::Originals,
    revocation::Authority,
    southward::{transport::ethernet::EthernetCaptureRegistry, RuntimeAction, RuntimePoint},
    supervision::state::ConnectionState,
};
use std::{
    io::Result as StdResult,
    sync::{atomic::AtomicUsize, Arc},
};
use tokio::runtime::Handle;

impl NGSouthwardManager {
    /// Create a new data manager
    pub fn new(
        southward_registry: SouthwardRegistry,
        metrics_hub: Arc<NGMetricsHub>,
        southward_cfg: Arc<Southward>,
        revocations: Arc<dyn Authority>,
        originals: Arc<dyn Originals>,
        memory: ProcessMemory,
        host_runtime: Handle,
    ) -> NGResult<Self> {
        let index = Arc::new(RuntimeIndex::default());
        let allocation_budget = memory.runtime().clone();
        let runtime = Arc::new(SouthwardRuntime {
            originals,
            material_quota: Arc::new(MaterialQuotaOwner::new(southward_cfg.as_ref().into())?),
            revocations,
            ethernet_captures: EthernetCaptureRegistry::new(
                southward_cfg.ethernet_capture_max_interfaces(),
                southward_cfg.ethernet_capture_max_bytes(),
            )
            .map_err(|error| NGError::ConfigurationError(error.to_string()))?,
            candidates: Arc::new(DashMap::new()),
            ingress_bytes: Arc::new(AtomicUsize::new(0)),
            retained_memory: memory.category(memory.usage().1)?,
            retained_state_quota: Arc::new(RetainedStateQuotaOwner::new(
                southward_cfg.as_ref().into(),
            )?),
            pending_ingress: PendingIngress::try_from(
                memory.category(southward_cfg.ingress_max_pending_bytes())?,
            )?,
            southward_cfg,
            index,
            slot_directory: Arc::new(SlotDirectory::new()),
            dirty_queue: Arc::new(DirtyQueue::new()),
        });
        Ok(Self {
            allocation_budget,
            model_budget: memory.models().clone(),
            host_runtime,
            runtime,
            southward_registry,
            metrics_hub,
        })
    }

    /// Get a clone of the internal runtime index.
    ///
    /// This is intended for core-internal adapters (e.g. `NorthwardRuntimeApi`) and should not
    /// be exposed outside of core.
    pub(crate) fn runtime_index(&self) -> Arc<RuntimeIndex> {
        Arc::clone(&self.runtime.index)
    }

    /// Get pre-resolved per-channel metric handles for the given channel.
    ///
    /// # Notes
    /// These handles are created during channel instance construction and are backed by
    /// `NGMetricsHub` (single source of truth).
    pub fn get_channel_metric_handles(
        &self,
        channel_id: i32,
    ) -> Option<Arc<SouthwardChannelMetricHandles>> {
        self.runtime
            .index
            .channels
            .get(&channel_id)
            .map(|e| Arc::clone(&e.prom))
    }

    // === Thin delegates to `RuntimeIndex` (control-plane helpers) ===

    /// Get device ids bound to a channel (best-effort snapshot).
    pub fn channel_device_ids(&self, channel_id: i32) -> Vec<i32> {
        self.runtime.index.channel_device_ids(channel_id)
    }

    /// Get points for a specific device (returns a cached empty slice when missing).
    pub fn get_device_points(&self, device_id: i32) -> Arc<[Arc<dyn RuntimePoint>]> {
        self.runtime.index.get_device_points(device_id)
    }

    /// Get actions for a specific device (returns a cached empty slice when missing).
    pub fn get_device_actions(&self, device_id: i32) -> Arc<[Arc<dyn RuntimeAction>]> {
        self.runtime.index.get_device_actions(device_id)
    }

    /// Get readable points for a device (best-effort snapshot).
    pub fn get_readable_data_points(&self, device_id: i32) -> Vec<Arc<dyn RuntimePoint>> {
        self.runtime.index.get_readable_data_points(device_id)
    }

    /// Get writable points for a device (best-effort snapshot).
    pub fn get_writable_data_points(&self, device_id: i32) -> Vec<Arc<dyn RuntimePoint>> {
        self.runtime.index.get_writable_data_points(device_id)
    }

    /// Publish static topology gauges after one complete index installation or removal.
    /// Connection and device-activity transitions retain their fenced incremental owners.
    pub(crate) fn refresh_topology_metrics(&self) {
        self.metrics_hub
            .set_southward_total_channels(self.runtime.index.channels.len() as u64);
        self.metrics_hub
            .set_southward_total_devices(self.runtime.index.devices.len() as u64);
        self.metrics_hub
            .set_southward_point_total(self.runtime.index.point_entries_by_id.len() as u64);
        let total_actions = self
            .runtime
            .index
            .device_actions
            .iter()
            .map(|entry| entry.entries.len() as u64)
            .sum::<u64>();
        self.metrics_hub.set_southward_total_actions(total_actions);
    }

    /// Get manager metrics
    pub async fn get_metrics(&self) -> SouthwardManagerMetricsSnapshot {
        self.metrics_hub.snapshot_southward_manager()
    }

    /// Get a best-effort snapshot of a channel's runtime statistics.
    ///
    /// # Notes
    /// - This method is designed for **control-plane and observability** use cases (REST/WS/UI),
    ///   not for the hot-path data pipeline.
    /// - The channel retains the display name and counters for its installed driver generation.
    pub fn get_channel_snapshot(&self, channel_id: i32) -> Option<ChannelStatsSnapshot> {
        let entry = self.runtime.index.channels.get(&channel_id)?;
        let channel_name = entry.config.name().to_string();
        let driver_name = entry.registration.display_name.clone();
        let driver_label = Arc::clone(&entry.driver_label);
        let metrics = entry.prom.snapshot_metrics();
        let state = entry.state.clone();
        let created_at = entry.created_at;
        let last_activity = entry.last_activity;
        drop(entry);

        let device_count = self
            .runtime
            .index
            .channel_devices
            .get(&channel_id)
            .map(|e| e.value().len())
            .unwrap_or(0);

        Some(ChannelStatsSnapshot {
            channel_id,
            name: channel_name,
            driver_name,
            state: state.as_ref().clone(),
            device_count,
            metrics,
            control_metrics: self
                .metrics_hub
                .snapshot_control_channel_metrics(channel_id, &driver_label),
            created_at,
            last_activity,
        })
    }
}

// Implement the trait for accessing connection states
#[async_trait::async_trait]
impl SouthwardManager for NGSouthwardManager {
    fn activation_state(
        &self,
        channel_id: i32,
        desired: ConfigurationRevision,
        stored: ConfigurationState,
    ) -> ConfigurationState {
        if !matches!(
            stored,
            ConfigurationState::Activating
                | ConfigurationState::Confirming
                | ConfigurationState::Active
        ) {
            return stored;
        }
        match self
            .runtime
            .index
            .channels
            .get(&channel_id)
            .filter(|channel| channel.configuration_revision == u64::from(desired))
            .and_then(|channel| channel.confirmation)
            .filter(|claim| {
                claim.owner.channel_id == channel_id && claim.owner.revision == u64::from(desired)
            }) {
            Some(claim) if claim.retry_required => ConfigurationState::Blocked,
            Some(_) => ConfigurationState::Confirming,
            None => stored,
        }
    }

    fn get_channel_connection_state(&self, channel_id: i32) -> Option<Arc<ConnectionState>> {
        self.runtime
            .index
            .channels
            .get(&channel_id)
            .map(|entry| entry.state.clone())
    }

    /// Keep the original channel guard through the single synchronous borrowed visit.
    fn visit_channel_runtime_driver_type(
        &self,
        channel_id: i32,
        visitor: &mut dyn FnMut(&str) -> StdResult<()>,
    ) -> StdResult<bool> {
        let Some(channel) = self.runtime.index.channels.get(&channel_id) else {
            return Ok(false);
        };
        // The original runtime guard retains the string through synchronous admission/copy.
        visitor(&channel.registration.identity().driver_type)?;
        Ok(true)
    }
}
