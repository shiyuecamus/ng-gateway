//! NorthwardManager: Centralized management for all northward apps
//!
//! Responsibilities:
//! - Plugin registry and factory management
//! - App actor lifecycle management
//! - Data routing (device -> apps via SubscriptionRouter)
//! - Topology initialization from installed app revisions

use super::{
    super::{lifecycle::StartPolicy, southward::NGSouthwardManager},
    actor::AppActor,
    alarm_monitor::QuotaAlarmMonitor,
    canonical_batch::CanonicalSampleBatch,
    extension::HostExtensionStoreHub,
    latest_delivery::LatestDelivery,
    native::{configuration_outcome, configuration_start_error},
    router::{SubscriptionInfo, SubscriptionRouter},
    subscription_sync::{compute_sync_plan, DeviceSyncStatus, SubscriptionSyncTracker, SyncPlan},
};
use crate::{
    native_operation::{ComponentBackend, OperationScope},
    northward::{bus::NorthwardEventsBus, loader::NorthwardRegistry},
    southward::SubscriptionFilter,
};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::{runtime::Handle, sync::Mutex as SyncMutex, time::Instant as TimeInstant};
use uuid::Uuid;

use dashmap::{try_result::TryResult, DashMap};
use ng_gateway_common::metrics::NGMetricsHub;
use ng_gateway_domain::{
    core::metrics::{AppActorState, NorthwardAppStatsSnapshot, NorthwardManagerMetricsSnapshot},
    domain::{
        app::AppActivation,
        app_sub::AppSubInfo,
        resource_alarm::{AppAlarmClock, QuotaAlarmHealth, QuotaAlarmResource},
        resource_quota::{
            web_http_ingress::{QuotaManagementSnapshot, QuotaManagementSource},
            ExtensionStoreQuotaSnapshot,
        },
    },
    error::{NGError, NGResult},
    settings::ExtensionStoreSettings,
    NorthwardManager,
};
use ng_gateway_models::{generation::RouteGeneration, lifecycle::DeliveryDrain};
use ng_gateway_native::budget::HostBudgetProvider;
use ng_gateway_repository::app_ext::AppExtensionStore;
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::{
    admission::ByteBudget as PluginBudget,
    ingress::SampleIngress,
    northward::{
        model::{DeviceConnectedData, DeviceDisconnectedData, PointMeta},
        NorthwardData,
    },
    southward::types::DataPointType,
    supervision::state::ConnectionState,
};
use std::{
    iter,
    num::NonZeroU64,
    sync::{Arc, OnceLock, Weak},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SnapshotAdmission {
    Admitted,
    /// Splitting can fit these rows individually. No transport has seen them.
    Split,
    /// A single row cannot fit while the current lifecycle images are retained.
    Oversized,
    /// Temporary count or byte pressure can clear when other owners retire.
    Capacity,
    Deferred,
    /// A newer revision already owns this point. The device cursor stays valid.
    Superseded,
    Obsolete,
    AwaitingAnnouncement,
}

/// Northward manager for all apps and plugins
#[derive(Clone)]
pub struct NGNorthwardManager {
    pub(super) owner: Weak<Self>,
    /// The same process original already retained by the actual southward manager.
    pub(super) allocation_budget: ByteBudget,
    /// Plugin data and replies retain this account on the same host aggregate.
    pub(super) plugin_budget: PluginBudget,
    pub(super) host_runtime: Handle,
    /// Plugin registry: plugin_id -> Factory (passed from Gateway)
    pub(super) plugin_registry: NorthwardRegistry,

    /// Active app actors: app_id -> AppActor
    pub(super) app_actors: Arc<DashMap<i32, Arc<AppActor>>>,
    deliveries: Arc<Mutex<Option<DeliveryDrain>>>,

    /// Subscription router for device -> apps resolution
    pub(super) router: Arc<SubscriptionRouter>,

    /// Metrics hub (single source of truth) for creating instrumented queues/observers.
    pub(super) metrics_hub: Arc<NGMetricsHub>,

    /// Reference to southward manager for runtime snapshots.
    pub(super) southward_manager: Arc<NGSouthwardManager>,

    /// Tracker storing per-app subscription reconciliation state.
    pub(super) subscription_tracker: Arc<SubscriptionSyncTracker>,
    /// Serialize lifecycle admission per app across API updates and wake scans.
    subscription_sync_locks: Arc<DashMap<i32, Arc<SyncMutex<()>>>>,
    /// Serialize create, stop and replace for the same application identity.
    app_lifecycle_locks: Arc<DashMap<i32, Arc<SyncMutex<()>>>>,

    /// Host-owned extension store hub (actor-backed).
    pub(super) extension_store_hub: HostExtensionStoreHub,
    /// Original Web management admission identity, installed once after startup.
    pub(super) quota_management: Arc<OnceLock<Shared<dyn QuotaManagementSource>>>,
    /// A single sampling task retained through the original northward shutdown.
    pub(super) quota_alarms: Arc<QuotaAlarmMonitor>,
}

impl NGNorthwardManager {
    /// Bind the actual management source once for both direct readback and alarm observations.
    pub(crate) fn bind_quota_management(
        &self,
        source: Shared<dyn QuotaManagementSource>,
    ) -> NGResult<()> {
        self.quota_management.set(source).map_err(|_| {
            NGError::InvalidStateError(
                "The independent resource quota management owner is already bound".into(),
            )
        })
    }

    /// Read the same source used by the durable sampler, regardless of journal health.
    pub(crate) fn quota_management_usage(&self) -> Option<QuotaManagementSnapshot> {
        self.quota_management.get()?.sample_quota_management()
    }

    /// Validate a candidate before the host commits or stops the active app.
    /// The plugin factory owns protocol-specific certificate identity rules.
    pub(crate) async fn validate_app_config_transition(
        &self,
        plugin_id: i32,
        previous: Option<&Value>,
        candidate: &Value,
        deadline: Option<Instant>,
    ) -> NGResult<()> {
        let registration = self
            .plugin_registry
            .get(&plugin_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| {
                NGError::ConfigurationError(format!(
                    "northward plugin {plugin_id} is unavailable for configuration validation"
                ))
            })?;
        match registration.factory.backend() {
            ComponentBackend::Native(native) => {
                let scope = OperationScope::new()?;
                let next = scope.convert(&native.factory, candidate, deadline).await?;
                if let Some(previous) = previous {
                    let current = scope.convert(&native.factory, previous, deadline).await?;
                    let validation = native
                        .factory
                        .validate_configuration_transition(scope.key()?, current, next)
                        .map_err(configuration_start_error)?;
                    configuration_outcome(validation, deadline).await?;
                }
            }
            ComponentBackend::Fixture(factory) => {
                let next = factory
                    .convert_plugin_config(candidate.clone())
                    .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
                if let Some(previous) = previous {
                    let current = factory
                        .convert_plugin_config(previous.clone())
                        .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
                    factory
                        .validate_config_transition(current.as_ref(), next.as_ref())
                        .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
                }
            }
        }
        Ok(())
    }

    /// An inbound command is restricted to this live producer and its configured device scope.
    pub(crate) fn permits_device_control(&self, source: &Arc<AppActor>, device_id: i32) -> bool {
        source.state() == AppActorState::Running
            && self
                .get_app(source.app_id())
                .is_some_and(|current| Arc::ptr_eq(&current, source))
            && self.router.permits(source.app_id(), device_id)
    }

    /// Create a new NorthwardManager
    pub fn new(
        plugin_registry: NorthwardRegistry,
        metrics_hub: Arc<NGMetricsHub>,
        southward_manager: Arc<NGSouthwardManager>,
        store: AppExtensionStore,
        host_runtime: Handle,
        extension_store: ExtensionStoreSettings,
    ) -> NGResult<Arc<Self>> {
        let quota_management = Arc::new(OnceLock::new());
        let app_actors = Arc::new(DashMap::new());
        let quota_alarms = Arc::new(QuotaAlarmMonitor::new(
            Arc::clone(&quota_management),
            Arc::clone(&app_actors),
        ));
        let plugin_budget = HostBudgetProvider::retained_sdk(&southward_manager.allocation_budget)?;
        let extension_store_hub =
            HostExtensionStoreHub::new(store, host_runtime.clone(), extension_store)?;
        Ok(Arc::new_cyclic(|owner| Self {
            owner: owner.clone(),
            allocation_budget: southward_manager.allocation_budget.clone(),
            plugin_budget,
            host_runtime: host_runtime.clone(),
            plugin_registry,
            app_actors,
            deliveries: Arc::default(),
            router: Arc::new(SubscriptionRouter::new(
                southward_manager.allocation_budget.clone(),
            )),
            metrics_hub,
            southward_manager,
            subscription_tracker: Arc::new(SubscriptionSyncTracker::default()),
            subscription_sync_locks: Arc::new(DashMap::new()),
            app_lifecycle_locks: Arc::new(DashMap::new()),
            extension_store_hub,
            quota_management,
            quota_alarms,
        }))
    }

    // === Data routing ===

    /// Synchronously admit one shared [`CanonicalSampleBatch`] to every subscribed actor
    /// using the pre-compiled `ArcSwap` route table without awaiting or re-dirtying southward state.
    ///
    /// A slow, full, or unannounced sink records only its own local `repair_devices` marker,
    /// leaving healthy sinks completely isolated from backpressure or network stalls.
    pub(crate) fn route_canonical_batch(&self, batch: &Arc<CanonicalSampleBatch>) -> bool {
        let device_id = batch.device_id;
        let table = self.router.load_table();
        let mut all_admitted = true;
        for target in table.targets_for_device(device_id) {
            let admitted = self
                .get_app(target.app_id)
                .is_some_and(|actor| actor.offer_snapshot(self, target.route_generation, batch));
            all_admitted &= admitted;
        }
        all_admitted
    }

    /// Coalesce control-plane changes independently on each destination worker.
    pub(crate) fn request_device_sync(&self) {
        for app in self.app_actors.iter() {
            app.value().request_device_sync();
        }
    }

    pub(super) fn admit_snapshot(
        &self,
        app: i32,
        route: RouteGeneration,
        batch: &CanonicalSampleBatch,
        ledger: &mut LatestDelivery,
    ) -> SnapshotAdmission {
        if ledger.route_generation() != route {
            return SnapshotAdmission::Deferred;
        }
        self.router
            .try_admit(app, batch.device_id, route, || {
                self.southward_manager
                    .runtime
                    .slot_directory
                    .try_at_publication(|root| {
                        let Some(first) = batch.entries.first() else {
                            return SnapshotAdmission::Obsolete;
                        };
                        let Some(device) = root.resolve_device(first.device_key) else {
                            return SnapshotAdmission::Obsolete;
                        };
                        let Some(store) = root.channel_store(device.channel_id) else {
                            return SnapshotAdmission::Obsolete;
                        };
                        let active = store.connected_source.load();
                        let source = active.as_deref().copied();
                        if device.device_id != batch.device_id || !batch.source_matches(source) {
                            return SnapshotAdmission::Obsolete;
                        }
                        if store.try_admit_points(root, &batch.entries) != Some(true) {
                            return SnapshotAdmission::Deferred;
                        }
                        if !ledger.is_announced(device.device_id, device.key, source) {
                            return SnapshotAdmission::AwaitingAnnouncement;
                        }
                        if let Some(outcome) =
                            ledger.retention_refusal(batch, &self.allocation_budget)
                        {
                            return outcome;
                        }
                        match ledger.admit(batch, Instant::now()) {
                            Ok(true) => SnapshotAdmission::Admitted,
                            Ok(false) => SnapshotAdmission::Capacity,
                            Err(error) => {
                                warn!(app_id = app, %error, "Snapshot admission deferred");
                                SnapshotAdmission::Deferred
                            }
                        }
                    })
                    .unwrap_or(SnapshotAdmission::Deferred)
            })
            .unwrap_or(SnapshotAdmission::Deferred)
    }

    pub(super) async fn reconcile_sink(&self, app_id: i32) -> NGResult<bool> {
        let Some(actor) = self.get_app(app_id) else {
            return Ok(false);
        };
        let admissions = match actor.snapshot_admissions() {
            Ok(admissions) => admissions,
            Err(error) => {
                warn!(app_id, %error, "Unable to read latest delivery admission fence");
                return Ok(true);
            }
        };
        let Some(subscription) = self.router.get_subscription_info(app_id) else {
            return Ok(false);
        };
        let devices = &self.southward_manager.runtime.index.devices;
        let allowed = if subscription.all_devices {
            SyncPlan::ids(
                &self.allocation_budget,
                devices.len(),
                devices.iter().map(|entry| *entry.key()),
            )
        } else {
            SyncPlan::ids(
                &self.allocation_budget,
                subscription.device_ids().len(),
                subscription
                    .device_ids()
                    .iter()
                    .copied()
                    .filter(|id| devices.contains_key(id)),
            )
        };
        let ids = match allowed {
            Ok(ids) => ids,
            Err(error) => {
                debug!(app_id, %error, "Lifecycle ID admission will be retried");
                return Ok(true);
            }
        };
        {
            let slots = self.southward_manager.runtime.slot_directory.load();
            if !self
                .router
                .get_subscription_info(app_id)
                .is_some_and(|current| Shared::ptr_eq(&current, &subscription))
                || !actor.retain_snapshots(&slots, &subscription, admissions)?
            {
                return Ok(true);
            }
        }
        let current = match self
            .southward_manager
            .list_connected_devices(SubscriptionFilter::DeviceIds(ids))
        {
            Ok(current) => current,
            Err(error) => {
                debug!(app_id, %error, "Lifecycle snapshot admission will be retried");
                return Ok(true);
            }
        };
        let Ok(mut generations) = Buffer::try_with_capacity(&self.allocation_budget, current.len())
        else {
            debug!(app_id, "Lifecycle generation admission will be retried");
            return Ok(true);
        };
        for device in current.iter() {
            let ingress = self
                .southward_manager
                .get_channel(device.channel_id)
                .map(|channel| Arc::clone(&channel.ingress));
            if let Some(generation) = ingress.and_then(|ingress| ingress.generation().ok()) {
                if let Err(error) = generations.try_push_with(|| (device.device_id, generation)) {
                    warn!(app_id, %error, "Lifecycle generation roster was inconsistent");
                    return Ok(true);
                }
            }
        }
        generations.sort_unstable_by_key(|(id, _)| *id);
        let disconnect_ids = match self.subscription_tracker.connected_device_ids(
            &self.allocation_budget,
            app_id,
            |id, state| {
                let generation = generations.binary_search_by_key(&id, |(id, _)| *id);
                generation
                    .ok()
                    .is_none_or(|index| generations[index].1 != state.generation)
            },
        ) {
            Ok(ids) => ids,
            Err(error) => {
                debug!(app_id, %error, "Lifecycle disconnection ID admission will be retried");
                return Ok(true);
            }
        };
        let disconnect = SyncPlan {
            connect_filter: None,
            disconnect_ids,
        };
        let retry_disconnect = self.execute_subscription_sync(app_id, disconnect).await?;
        let ids = match SyncPlan::ids(
            &self.allocation_budget,
            generations.len(),
            generations.iter().map(|(id, _)| *id),
        ) {
            Ok(ids) => ids,
            Err(error) => {
                debug!(app_id, %error, "Lifecycle connection ID admission will be retried");
                return Ok(true);
            }
        };
        let connect = SyncPlan {
            connect_filter: Some(SubscriptionFilter::DeviceIds(ids)),
            disconnect_ids: None,
        };
        Ok(self.execute_subscription_sync(app_id, connect).await? || retry_disconnect)
    }

    /// Send data to a specific app (for RPC responses)
    ///
    /// This is for precise replies, not broadcast routing
    pub async fn send_to_app(&self, data: Arc<NorthwardData>, app_id: i32) {
        // IMPORTANT: never hold DashMap guards across `.await`.
        let actor = self
            .app_actors
            .get(&app_id)
            .map(|entry| Arc::clone(entry.value()));
        if let Some(actor) = actor {
            match actor.send_data(data).await {
                Ok(true) => {
                    debug!("Sent data to app {}", app_id);
                }
                Ok(false) => {
                    warn!("Data dropped by app {} (backpressure)", app_id);
                }
                Err(e) => {
                    error!("Failed to send data to app {}: {}", app_id, e);
                }
            }
        } else {
            error!("App {} not found", app_id);
        }
    }

    // === App lifecycle management ===

    /// Start an app actor with the specified policy using shared lifecycle helper.
    ///
    /// This delegates the common "start + wait" logic to the core lifecycle
    /// helper while keeping app-specific bookkeeping (metrics, router) inside
    /// the manager.
    pub(super) async fn start_app_with_policy(
        &self,
        actor: &Arc<AppActor>,
        policy: StartPolicy,
    ) -> NGResult<()> {
        let actor_for_start = Arc::clone(actor);
        let start_fn = move || async move { actor_for_start.start().await };

        let actor_for_wait = Arc::clone(actor);
        let wait_fn = move |timeout_ms: u64| async move {
            actor_for_wait.wait_for_connected(timeout_ms).await
        };

        policy.start(start_fn, wait_fn).await
    }

    /// Restart an app with new configuration and subscriptions
    ///
    /// This provides a high-level "restart" semantic:
    /// - If the app is currently running, stop and remove it (router + metrics)
    /// - Create a fresh `AppActor` with the latest configuration
    /// - Apply subscriptions and execute subscription synchronization plan
    /// - Start the app with `StartPolicy::SyncWaitConnected`
    ///
    /// It is safe to call this even when the app is currently stopped (no actor in registry).
    ///
    /// # Arguments
    /// * `app` - Exact installed application revision
    /// * `sub` - Latest subscription projection for this app
    /// * `global_events_tx` - Global event channel sender for forwarding app events
    /// * `shutdown_token` - Cancellation token for graceful shutdown
    /// * `timeout_ms` - Maximum time to wait for connection (default: 30000ms)
    pub(crate) async fn restart_app(
        &self,
        app: &AppActivation,
        sub: Option<AppSubInfo>,
        northward_events_bus: Arc<NorthwardEventsBus>,
        shutdown_token: CancellationToken,
        timeout_ms: u64,
    ) -> NGResult<()> {
        let lock = self.app_lifecycle_lock(app.id);
        let lifecycle_guard = lock.lock().await;
        self.teardown_app_locked(app.id, None).await?;
        let result = self
            .create_app_locked(
                app,
                sub,
                northward_events_bus,
                shutdown_token,
                StartPolicy::SyncWaitConnected { timeout_ms },
            )
            .await;
        drop(lifecycle_guard);
        result
    }

    fn app_lifecycle_lock(&self, app_id: i32) -> Arc<SyncMutex<()>> {
        // Retired IDs with no holder/waiter need not accumulate forever. A held
        // or queued lock is never removed and therefore cannot split its epoch.
        self.app_lifecycle_locks
            .retain(|id, lock| Arc::strong_count(lock) > 1 || self.app_actors.contains_key(id));
        Arc::clone(
            self.app_lifecycle_locks
                .entry(app_id)
                .or_insert_with(|| Arc::new(SyncMutex::new(())))
                .value(),
        )
    }

    /// Install the original app revision under its selected start policy.
    pub(crate) async fn create_app_with_policy(
        &self,
        app: &AppActivation,
        sub: Option<AppSubInfo>,
        events: Arc<NorthwardEventsBus>,
        shutdown: CancellationToken,
        policy: StartPolicy,
    ) -> NGResult<()> {
        let lock = self.app_lifecycle_lock(app.id);
        let lifecycle_guard = lock.lock().await;
        let result = self
            .create_app_locked(app, sub, events, shutdown, policy)
            .await;
        drop(lifecycle_guard);
        result
    }

    async fn create_app_locked(
        &self,
        app: &AppActivation,
        sub: Option<AppSubInfo>,
        events: Arc<NorthwardEventsBus>,
        shutdown: CancellationToken,
        policy: StartPolicy,
    ) -> NGResult<()> {
        if self.app_actors.contains_key(&app.id) {
            return Err(NGError::InvalidStateError(format!(
                "App {} already exists, including any quarantined instance",
                app.id
            )));
        }
        let (actor, pending_plan) = self
            .prepare_app_runtime(app, sub, &events, shutdown)
            .await?;
        // Publish ownership before any awaited startup. Cancellation of the API
        // request must not discard supervision or permit a replacement instance.
        self.app_actors.insert(app.id, Arc::clone(&actor));
        let startup = async {
            self.start_app_event_bridge(app.id, &actor, events).await?;
            self.start_app_with_policy(&actor, policy).await?;
            if let Some(plan) = pending_plan {
                if self.execute_subscription_sync(app.id, plan).await? {
                    actor.request_device_sync();
                }
            }
            Ok::<(), NGError>(())
        }
        .await;
        if let Err(start_error) = startup {
            self.remove_route(app.id);
            if let Err(stop_error) = actor.stop(None).await {
                self.refresh_metrics_from_registry();
                return Err(NGError::ShutdownError(format!("App {} startup failed: {start_error}; candidate remains quarantined because shutdown is incomplete: {stop_error}", app.id)));
            }
            self.app_actors
                .remove_if(&app.id, |_, current| Arc::ptr_eq(current, &actor));
            self.metrics_hub
                .unregister_northward_app_metrics(app.id, actor.plugin_id());
            self.refresh_metrics_from_registry();
            return Err(start_error);
        }
        self.refresh_metrics_from_registry();
        Ok(())
    }

    /// Execute subscription synchronization plan for the specified application.
    /// Retry just one device against current physical and route authority. Returns
    /// whether the desired transition has actually reached the destination queue.
    pub(super) async fn retry_device_announcement(&self, app: i32, id: i32) -> NGResult<bool> {
        let Some(actor) = self.get_app(app) else {
            return Ok(true);
        };
        let target = {
            let slots = self.southward_manager.runtime.slot_directory.load();
            slots.device_key(id).and_then(|key| {
                let device = slots.resolve_device(key)?;
                let source = slots
                    .channel_store(device.channel_id)?
                    .connected_source
                    .load_full()?;
                self.router.permits(app, id).then_some((key, *source))
            })
        };
        let ids = SyncPlan::ids(&self.allocation_budget, 1, iter::once(id))?;
        match target {
            Some((key, source)) => {
                if !actor.has_announcement(id, key, source)? {
                    self.execute_subscription_sync(
                        app,
                        SyncPlan {
                            connect_filter: Some(SubscriptionFilter::DeviceIds(ids)),
                            disconnect_ids: None,
                        },
                    )
                    .await?;
                }
                actor.has_announcement(id, key, source)
            }
            None => {
                self.execute_subscription_sync(
                    app,
                    SyncPlan {
                        connect_filter: None,
                        disconnect_ids: Some(ids),
                    },
                )
                .await?;
                Ok(!self
                    .subscription_tracker
                    .get_state(app, id)
                    .is_some_and(|state| state.status == DeviceSyncStatus::Connected))
            }
        }
    }

    pub(super) async fn execute_subscription_sync(
        &self,
        app_id: i32,
        plan: SyncPlan,
    ) -> NGResult<bool> {
        if plan.is_empty() {
            return Ok(false);
        }
        let sync_lock = Arc::clone(
            self.subscription_sync_locks
                .entry(app_id)
                .or_insert_with(|| Arc::new(SyncMutex::new(())))
                .value(),
        );
        let sync_guard = sync_lock.lock().await;

        let SyncPlan {
            connect_filter,
            disconnect_ids,
        } = plan;

        let route = self.router.app_route_generation(app_id);
        let actor = self
            .app_actors
            .get(&app_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or(NGError::Error(format!("App {} not found for sync", app_id)))?;

        if actor.state() != AppActorState::Running {
            return Err(NGError::InvalidStateError(format!(
                "App {} not running, cannot synchronize subscription",
                app_id
            )));
        }

        let mut retry = false;
        if let Some(filter) = connect_filter {
            let snapshots = self.southward_manager.list_connected_devices(filter)?;
            for snapshot in snapshots.into_iter() {
                let ingress = self
                    .southward_manager
                    .get_channel(snapshot.channel_id)
                    .map(|channel| Arc::clone(&channel.ingress));
                let Some(generation) = ingress.and_then(|ingress| ingress.generation().ok()) else {
                    continue;
                };
                let Some(key) = self
                    .southward_manager
                    .runtime
                    .slot_directory
                    .load()
                    .device_key(snapshot.device_id)
                else {
                    continue;
                };
                let already_connected =
                    actor.has_announcement(snapshot.device_id, key, generation)?;
                if already_connected {
                    continue;
                }

                // 1. Non-blocking DeviceConnected admission so slow sinks never block the forwarder.
                let payload = Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
                    device_id: snapshot.device_id,
                    device_name: snapshot.device_name.to_string(),
                    device_type: snapshot.device_type.to_string(),
                }));

                let Some(admission) =
                    self.router
                        .try_admit(app_id, snapshot.device_id, route, || {
                            let accepted = actor.try_send_data_immediate(payload)?;
                            if accepted {
                                actor.record_announcement(
                                    snapshot.device_id,
                                    key,
                                    Some(generation),
                                    route,
                                )?;
                                self.subscription_tracker
                                    .mark_connected(app_id, &snapshot, generation);
                            }
                            Ok::<_, NGError>(accepted)
                        })
                else {
                    retry |= actor.defer_announcement(snapshot.device_id)?;
                    continue;
                };
                match admission {
                    Ok(true) => {
                        debug!(
                            app_id,
                            device_id = snapshot.device_id,
                            channel_id = snapshot.channel_id,
                            "Subscription sync emitted DeviceConnected"
                        );
                    }
                    Ok(false) => {
                        retry |= actor.defer_announcement(snapshot.device_id)?;
                        warn!(
                            app_id,
                            device_id = snapshot.device_id,
                            channel_id = snapshot.channel_id,
                            "Subscription sync deferred DeviceConnected without blocking other sinks"
                        );
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        for device_id in disconnect_ids
            .as_deref()
            .unwrap_or_default()
            .iter()
            .copied()
        {
            let Some(state) = self.subscription_tracker.get_state(app_id, device_id) else {
                continue;
            };

            if state.status != DeviceSyncStatus::Connected {
                continue;
            }

            let payload = Arc::new(NorthwardData::DeviceDisconnected(DeviceDisconnectedData {
                device_id,
                device_name: state.device_name.to_string(),
                device_type: state.device_type.to_string(),
            }));

            match actor.try_send_data_immediate(payload) {
                Ok(true) => {
                    if let Some(key) = self
                        .southward_manager
                        .runtime
                        .slot_directory
                        .load()
                        .device_key(device_id)
                    {
                        actor.record_announcement(device_id, key, None, route)?;
                    }
                    self.subscription_tracker
                        .mark_disconnected(app_id, device_id);
                    debug!(
                        app_id,
                        device_id,
                        channel_id = state.channel_id,
                        "Subscription sync emitted DeviceDisconnected"
                    );
                }
                Ok(false) => {
                    retry |= actor.defer_announcement(device_id)?;
                    warn!(
                        app_id,
                        device_id,
                        channel_id = state.channel_id,
                        "Subscription sync deferred DeviceDisconnected without blocking other sinks"
                    );
                }
                Err(e) => return Err(e),
            }
        }

        drop(sync_guard);
        Ok(retry)
    }

    /// Stop one app; failed cleanup keeps its identity quarantined in the registry.
    pub async fn stop_and_remove_app(&self, app_id: i32) -> NGResult<()> {
        let lock = self.app_lifecycle_lock(app_id);
        let lifecycle_guard = lock.lock().await;
        let result = self.teardown_app_locked(app_id, None).await;
        drop(lifecycle_guard);
        result
    }

    async fn teardown_app_locked(
        &self,
        app_id: i32,
        deadline: Option<TimeInstant>,
    ) -> NGResult<()> {
        let actor = self
            .app_actors
            .get(&app_id)
            .map(|entry| Arc::clone(entry.value()));
        // Stop admitting output immediately. Registry ownership and diagnostics
        // remain until every native/owned task has actually stopped.
        self.remove_route(app_id);
        let Some(actor) = actor else {
            return Ok(());
        };
        if let Err(error) = actor.stop(deadline).await {
            self.refresh_metrics_from_registry();
            return Err(error);
        }
        self.app_actors
            .remove_if(&app_id, |_, current| Arc::ptr_eq(current, &actor));
        self.metrics_hub
            .unregister_northward_app_metrics(app_id, actor.plugin_id());
        self.refresh_metrics_from_registry();
        info!(
            app_id,
            "Northward app stopped and removed after confirmed cleanup"
        );
        Ok(())
    }

    /// Recalculate manager-level metrics based on the current app registry.
    ///
    /// This recalculates the manager-level metrics based on the current app registry.
    /// This should be called after app creation, restart, or stop to keep the metrics
    /// consistent with the actual runtime state.
    pub(super) fn refresh_metrics_from_registry(&self) {
        let total = self.app_actors.len() as u64;
        let active = self
            .app_actors
            .iter()
            .filter(|e| e.value().state() == AppActorState::Running)
            .count() as u64;
        self.metrics_hub.set_northward_apps_total(total);
        self.metrics_hub.set_northward_apps_active(active);
    }

    /// Get all app IDs
    pub fn get_app_ids(&self) -> Vec<i32> {
        self.app_actors.iter().map(|e| *e.key()).collect()
    }

    /// Get app actor by ID
    pub fn get_app(&self, app_id: i32) -> Option<Arc<AppActor>> {
        self.app_actors.get(&app_id).map(|e| e.value().clone())
    }

    /// Observe whether the current runtime owns this application.
    pub(crate) fn admit_app_observations(
        &self,
        apps: &[(i32, NonZeroU64)],
        commit: &mut dyn FnMut(),
    ) -> bool {
        let mut pinned = Vec::with_capacity(apps.len());
        for &(id, expected) in apps {
            let TryResult::Present(actor) = self.app_actors.try_get(&id) else {
                return false;
            };
            if actor.app_instance_id() != expected {
                return false;
            }
            pinned.push(actor);
        }
        commit();
        drop(pinned);
        true
    }

    pub(crate) fn has_app(&self, app_id: i32) -> bool {
        self.app_actors.contains_key(&app_id)
    }

    /// Return the current point metadata and point kind from the runtime index.
    ///
    /// # Notes
    /// This is a low-frequency control-plane helper used by export/reporting
    /// endpoints. It clones cheap `Arc<PointMeta>` values and avoids exposing
    /// the internal runtime index shape to web handlers.
    pub fn point_metadata_and_kind(
        &self,
        point_id: i32,
    ) -> Option<(Arc<PointMeta>, DataPointType)> {
        let index = self.southward_manager.runtime_index();
        index.point_entries_by_id.get(&point_id).map(|entry| {
            let value = entry.value();
            (Arc::clone(&value.meta), value.point.r#type())
        })
    }

    /// Get manager status
    pub async fn get_status(&self) -> NorthwardManagerMetricsSnapshot {
        self.metrics_hub.snapshot_northward_manager()
    }

    /// Get app statistics by ID
    pub fn get_app_snapshot(&self, app_id: i32) -> Option<NorthwardAppStatsSnapshot> {
        let actor = self.app_actors.get(&app_id)?;
        let actor = actor.value();

        let conn_state = actor.get_connection_state();

        Some(self.metrics_hub.build_northward_app_snapshot(
            actor.app_id(),
            actor.plugin_id(),
            actor.app_name(),
            actor.state(),
            conn_state,
        ))
    }

    /// Get all app statistics
    pub async fn get_all_app_snapshot(&self) -> Vec<NorthwardAppStatsSnapshot> {
        let mut stats = Vec::new();

        // Release iteration guards before reading individual actor snapshots.
        let app_ids: Vec<i32> = self.app_actors.iter().map(|e| *e.key()).collect();
        for app_id in app_ids {
            if let Some(stat) = self.get_app_snapshot(app_id) {
                stats.push(stat);
            }
        }

        stats
    }

    /// Start lightweight event bridge for a specific app
    ///
    /// This spawns a simple forwarding task that takes events from the app's
    /// internal channel and forwards them to the Gateway's global event channel.
    ///
    /// The bridge task automatically terminates when the app is stopped (events_rx closes).
    ///
    /// # Arguments
    /// * `app_id` - Application ID for event tagging
    /// * `actor` - Application actor reference
    /// * `global_events_tx` - Global event channel for forwarding to Gateway
    pub(super) async fn start_app_event_bridge(
        &self,
        app_id: i32,
        actor: &Arc<AppActor>,
        events: Arc<NorthwardEventsBus>,
    ) -> NGResult<()> {
        let registered = actor.app_id() == app_id
            && self
                .app_actors
                .get(&app_id)
                .is_some_and(|current| Arc::ptr_eq(current.value(), actor));
        if !registered {
            return Err(NGError::InvalidStateError(
                "event bridge source is not the registered app instance".into(),
            ));
        }
        actor
            .attach_event_bridge(Arc::clone(&self.metrics_hub), events)
            .await
    }

    /// Update subscription in the router
    ///
    /// This replaces the previous subscription for this app in the router.
    /// The subscription should already be persisted in the database.
    pub async fn update_subscription(&self, sub: Shared<SubscriptionInfo>) -> NGResult<()> {
        let app_id = sub.app_id;
        let previous = self.router.get_subscription_info(app_id);
        self.router.update(sub)?;
        if let Some(actor) = self.get_app(app_id) {
            let table = self.router.load_table();
            actor.revoke_scope(table.app_route_generation(app_id), |device_id| {
                table.permits(app_id, device_id)
            })?;
        }

        if let Some(current) = self.router.get_subscription_info(app_id) {
            if let Some(plan) = compute_sync_plan(
                &self.allocation_budget,
                &self.subscription_tracker,
                app_id,
                previous.as_ref(),
                &current,
            )? {
                if self.execute_subscription_sync(app_id, plan).await? {
                    if let Some(actor) = self.get_app(app_id) {
                        actor.request_device_sync();
                    }
                }
            }
        }

        info!("Updated subscription for app {}", app_id);
        Ok(())
    }

    /// Remove all subscriptions for an app
    ///
    /// This removes all subscriptions for this app from the router.
    /// The subscriptions should already be deleted from the database.
    pub fn remove_subscription(&self, app_id: i32) {
        self.remove_route(app_id);
        if let Some(actor) = self.app_actors.get(&app_id) {
            if let Err(error) = actor.clear_snapshots() {
                warn!(app_id, %error, "Unable to clear removed subscription's delivery slots");
            }
        }
        info!("Removed subscription for app {}", app_id);
    }

    fn remove_route(&self, app_id: i32) {
        self.router.remove(app_id);
        if let Some(actor) = self.get_app(app_id) {
            if let Err(error) =
                actor.sync_route_generation(self.router.app_route_generation(app_id))
            {
                warn!(app_id, %error, "Unable to sync revoked route generation to app actor");
            }
        }
        self.subscription_tracker.clear_app(app_id);
        self.subscription_sync_locks.remove(&app_id);
    }

    pub(crate) fn delivery_drain(&self) -> Option<DeliveryDrain> {
        *self.deliveries.lock()
    }

    /// Retire every actor under the same process deadline.
    pub async fn shutdown(&self, deadline: TimeInstant) -> NGResult<()> {
        info!(
            "Shutting down northward manager with {} apps",
            self.app_actors.len()
        );

        let actors: Vec<_> = self
            .app_actors
            .iter()
            .map(|entry| {
                entry.value().fence_deliveries(Some(deadline));
                Arc::clone(entry.value())
            })
            .collect();

        let mut failures = Vec::new();
        let mut drained = DeliveryDrain::default();
        for actor in &actors {
            let app_id = actor.app_id();
            let lock = self.app_lifecycle_lock(app_id);
            let _guard = lock.lock().await;
            if let Err(error) = self.teardown_app_locked(app_id, Some(deadline)).await {
                failures.push(format!("app {app_id}: {error}"));
            }
            drained += actor.delivery_drain();
        }
        self.deliveries.lock().get_or_insert(drained);
        self.router.clear();
        if let Err(error) = self.quota_alarms.stop().await {
            failures.push(format!("extension storage alarms: {error}"));
        }
        if let Err(error) = self.extension_store_hub.shutdown().await {
            failures.push(format!("extension storage: {error}"));
        }
        if failures.is_empty() {
            info!("Northward manager shutdown complete");
            Ok(())
        } else {
            Err(NGError::ShutdownError(format!(
                "Quarantined northward instances remain: {}",
                failures.join("; ")
            )))
        }
    }
}

// Implement the trait for accessing connection states and capabilities.
#[async_trait::async_trait]
impl NorthwardManager for NGNorthwardManager {
    fn get_app_connection_state(&self, app_id: i32) -> Option<Arc<ConnectionState>> {
        self.app_actors
            .get(&app_id)
            .map(|actor| actor.value().get_connection_state())
    }

    fn extension_store_quota(&self) -> NGResult<ExtensionStoreQuotaSnapshot> {
        Ok(self.extension_store_hub.quota_snapshot())
    }

    fn quota_alarm_health(&self, resource: QuotaAlarmResource) -> QuotaAlarmHealth {
        self.quota_alarms.health(resource)
    }

    fn app_quota_alarm_clock(&self) -> Option<AppAlarmClock> {
        self.quota_alarms.app_clock()
    }

    fn publish_extension_store_quota(
        &self,
        expected_owner: Uuid,
        expected_revision: u64,
        policy: ExtensionStoreSettings,
    ) -> NGResult<u64> {
        self.extension_store_hub
            .publish_quota(expected_owner, expected_revision, policy)
    }
}

#[cfg(test)]
mod shutdown_tests {
    use crate::{
        lifecycle::StartPolicy,
        northward::{
            bus::NorthwardEventsBus, loader::NorthwardRegistration, manager::NGNorthwardManager,
        },
        southward::NGSouthwardManager,
    };
    use async_trait::async_trait;
    use dashmap::DashMap;
    use ng_gateway_common::metrics::{channel::bounded, NGMetricsHub};
    use ng_gateway_domain::{
        domain::{app::AppActivation, native_artifact::NorthwardProbeInfo},
        enums::common::Status,
        error::{NGError, NGResult},
        settings::{ExtensionStoreSettings, Northward, Southward},
    };
    use ng_gateway_models::artifact_platform::{BinaryArch, BinaryOsType};
    use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
    use ng_gateway_sdk::{
        allocation::{PreparedShared, Shared as AllocationShared},
        delivery::{DeliveryRequest, DeliveryTicket},
        engineering,
        error::{NorthwardError, NorthwardResult},
        northward::{
            model::QueuePolicy, NorthwardInitContext, Plugin, PluginConfig, PluginFactory,
        },
        retry::RetryPolicy,
        revocation,
        supervision::{
            observer::NorthwardObserverLabels,
            state::{ConnectionState, Phase},
        },
    };
    use ng_gateway_test_support::sqlite::InstalledSqlite;
    use serde_json::Value;
    use std::{
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::Duration,
    };
    use tokio::{runtime::Handle, sync::watch, time::Instant};
    use tokio_util::sync::CancellationToken;
    use watch::{Receiver, Sender};

    #[derive(Debug)]
    struct TestConfig;
    impl PluginConfig for TestConfig {}

    struct StopFailurePlugin {
        state: Sender<Arc<ConnectionState>>,
        stops: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl Plugin for StopFailurePlugin {
        async fn start(&self) -> NorthwardResult<()> {
            Ok(())
        }
        async fn stop(&self) -> NorthwardResult<()> {
            self.stops.fetch_add(1, Ordering::AcqRel);
            Err(NorthwardError::ShutdownIncomplete {
                reason: "test producer still owns native I/O".into(),
            })
        }
        fn subscribe_connection_state(&self) -> Receiver<Arc<ConnectionState>> {
            self.state.subscribe()
        }
        async fn submit_delivery(&self, _: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
            Err(NorthwardError::NotConnected)
        }
    }
    struct CountingFactory {
        creates: Arc<AtomicUsize>,
        stops: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl PluginFactory for CountingFactory {
        async fn create_plugin(
            &self,
            context: NorthwardInitContext,
        ) -> NorthwardResult<AllocationShared<dyn Plugin>> {
            let output_storage =
                PreparedShared::try_new(&context.allocation_budget).map_err(|error| {
                    NorthwardError::RuntimeError {
                        reason: format!("fixture plugin output admission refused: {error}"),
                    }
                })?;

            self.creates.fetch_add(1, Ordering::AcqRel);
            let initial = ConnectionState::arc_now(Phase::Connected, 1);
            context
                .observer_factory
                .create_northward(NorthwardObserverLabels {
                    app_id: context.app_id,
                    plugin_kind: Arc::from("shutdown-fixture"),
                })
                .on_state(&initial);
            let (state, _) = watch::channel(initial);
            Ok(output_storage
                .initialize(StopFailurePlugin {
                    state,
                    stops: Arc::clone(&self.stops),
                })
                .map_err(|error| NorthwardError::RuntimeError {
                    reason: format!("plugin output initialization failed: {error}"),
                })?
                .map(|value| value as &dyn Plugin))
        }
        fn convert_plugin_config(&self, _: Value) -> NorthwardResult<Arc<dyn PluginConfig>> {
            Ok(Arc::new(TestConfig))
        }
        fn validate_config_transition(
            &self,
            previous: &dyn PluginConfig,
            candidate: &dyn PluginConfig,
        ) -> NorthwardResult<()> {
            if previous.downcast_ref::<TestConfig>().is_none()
                || candidate.downcast_ref::<TestConfig>().is_none()
            {
                return Err(NorthwardError::ConfigurationError {
                    message: "test plugin config type changed".into(),
                });
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn failed_stop_and_restart_keep_exact_actor_and_never_create_a_replacement(
    ) -> NGResult<()> {
        let metrics = Arc::new(NGMetricsHub::new()?);
        let southward = Arc::new(NGSouthwardManager::new(
            Arc::new(DashMap::new()),
            Arc::clone(&metrics),
            Arc::new(Southward::default()),
            Arc::new(revocation::Unavailable),
            Arc::new(engineering::Unavailable),
            {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(
                    root.checked_add(256 * 1024 * 1024)
                        .expect("test quota total"),
                )
                .expect("test budget admission")
            }
            .into(),
            Handle::current(),
        )?);
        let creates = Arc::new(AtomicUsize::new(0));
        let stops = Arc::new(AtomicUsize::new(0));
        let plugins = Arc::new(DashMap::new());
        let factory: Shared<dyn PluginFactory> =
            Shared::try_new(&southward.allocation_budget, || CountingFactory {
                creates: Arc::clone(&creates),
                stops: Arc::clone(&stops),
            })
            .map_err(|error| NGError::Error(format!("fixture factory admission refused: {error}")))?
            .map(|value| value as &dyn PluginFactory);
        plugins.insert(
            3,
            NorthwardRegistration::fixture(
                factory,
                NorthwardProbeInfo {
                    plugin_type: "shutdown-test".into(),
                    name: "shutdown-test".into(),
                    description: None,
                    version: "1.0.0".into(),
                    boot_contract: "boot".into(),
                    sdk_version: "fixture".into(),
                    build_id: "fixture".into(),
                    metadata: Vec::new(),
                    size: 1,
                    checksum: "a".repeat(64),
                    os_type: BinaryOsType::current(),
                    os_arch: BinaryArch::current(),
                },
            ),
        );
        let directory = tempfile::tempdir()?;
        let repository =
            InstalledSqlite::open_at(&directory.path().join("extension.sqlite")).await?;
        let manager = NGNorthwardManager::new(
            plugins,
            Arc::clone(&metrics),
            southward,
            repository.app_extensions(),
            Handle::current(),
            ExtensionStoreSettings::default(),
        )?;
        let app = AppActivation {
            id: 9,
            plugin_id: 3,
            name: "shutdown-test".into(),
            config: serde_json::json!({}),
            retry_policy: serde_json::to_value(RetryPolicy::default())?,
            queue_policy: serde_json::to_value(QueuePolicy::default())?,
            status: Status::Enabled,
            revision: 1,
        };
        let (sender, receiver) = bounded(&metrics, "shutdown-test-events", 4)?;
        let events = Arc::new(NorthwardEventsBus::new(sender, &Northward::default())?);
        manager
            .create_app_with_policy(
                &app,
                None,
                Arc::clone(&events),
                CancellationToken::new(),
                StartPolicy::SyncWaitConnected { timeout_ms: 1000 },
            )
            .await?;
        let old = manager
            .get_app(app.id)
            .ok_or_else(|| NGError::Error("test actor missing".into()))?;
        assert!(matches!(manager.stop_and_remove_app(app.id).await,
            Err(NGError::StdError(error)) if matches!(error.downcast_ref::<NorthwardError>(), Some(NorthwardError::ShutdownIncomplete { .. }))));
        assert!(manager
            .get_app(app.id)
            .is_some_and(|current| Arc::ptr_eq(&current, &old)));
        assert!(matches!(manager
            .restart_app(
                &app,
                None,
                Arc::clone(&events),
                CancellationToken::new(),
                1000
            )
            .await,
            Err(NGError::StdError(error)) if matches!(error.downcast_ref::<NorthwardError>(), Some(NorthwardError::ShutdownIncomplete { .. }))));
        assert!(matches!(
            manager
                .create_app_with_policy(
                    &app,
                    None,
                    events,
                    CancellationToken::new(),
                    StartPolicy::SyncWaitConnected { timeout_ms: 1000 }
                )
                .await,
            Err(NGError::InvalidStateError(_))
        ));
        assert!(manager
            .get_app(app.id)
            .is_some_and(|current| Arc::ptr_eq(&current, &old)));
        assert_eq!(creates.load(Ordering::Acquire), 1);
        assert_eq!(stops.load(Ordering::Acquire), 1);
        assert!(matches!(
            manager
                .shutdown(Instant::now() + Duration::from_secs(2))
                .await,
            Err(NGError::ShutdownError(_))
        ));
        assert!(manager
            .get_app(app.id)
            .is_some_and(|current| Arc::ptr_eq(&current, &old)));
        drop(receiver);
        repository.close().await?;
        Ok(())
    }
}
