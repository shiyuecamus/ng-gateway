//! Per-app event ordering and latest-state delivery with independently polled receipts.

use bytes::Bytes;
#[cfg(ng_measurement)]
use fanout_trace::{Activity, Selected};
use parking_lot::Mutex as ParkingLotMutex;
#[cfg(ng_measurement)]
pub mod fanout_trace;

use super::{
    bus::{NorthwardEventSubmission, NorthwardEventsBus},
    canonical_batch::CanonicalSampleBatch,
    latest_delivery::{
        is_lifecycle, CompletionOutcome, DeliveryFailure, EventQueueRefusal, LatestDelivery,
        QueuedEvent,
    },
    native::AppInstance,
    observer::{ConnectionStateCell, ObservedSession},
    router::SubscriptionInfo,
};
use crate::{
    capability::InstalledDefinitions,
    native_operation::ComponentBackend,
    northward::manager::{NGNorthwardManager, SnapshotAdmission},
    southward::state::slots::SlotDirectorySnapshot,
};
use chrono::{DateTime, Utc};
use dashmap::try_result::TryResult;
use ng_gateway_common::metrics::{
    channel::{bounded, InstrumentedReceiver, InstrumentedSender, QueueObserver},
    northward::NorthwardAppMetricHandles,
    queue::DropReason,
    NGMetricsHub,
};
use ng_gateway_domain::{
    core::metrics::{AppActorState, NorthwardAppMetricsSnapshot},
    domain::resource_quota::{
        northward_app_queue::{
            AppQueueDeliveryPolicy, AppQueueMailboxUsage, NorthwardAppQueueSnapshot,
        },
        QuotaAmount, QuotaPolicyWitness,
    },
    error::{NGError, NGResult},
};
use ng_gateway_models::{
    generation::{ActivationGeneration, RouteGeneration, SessionGeneration},
    key::DeviceKey,
    lifecycle::DeliveryDrain,
};
use ng_gateway_runtime::{
    admission::{ByteBudget as HostBudget, DataLease as HostDataLease},
    allocation::Shared as HostShared,
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
    capability::{Context, Reply},
    delivery::{
        DeliveryConfirmation, DeliveryError, DeliveryFencing, DeliveryReceipt, DeliveryRequest,
    },
    error::{NorthwardError, NorthwardResult},
    ingress::IngressGeneration,
    northward::{
        model::{
            ClientRpcResponse, QueuePolicy, WritePointError, WritePointResponse,
            WritePointResponseTarget,
        },
        types::DropPolicy,
        NorthwardData, NorthwardEvent, NorthwardIngress,
    },
    supervision::state::{ConnectionState, Phase},
};
use std::{
    alloc::Layout,
    collections::{HashMap, HashSet, VecDeque},
    future,
    num::NonZeroU64,
    ops::Range,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex, OnceLock, TryLockError, Weak,
    },
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{
        mpsc::{
            error::{SendTimeoutError, TrySendError},
            Receiver,
        },
        watch::Receiver as WatchReceiver,
        Mutex as AsyncMutex, Notify,
    },
    task::{Id, JoinError, JoinHandle, JoinSet},
    time::{sleep_until, timeout, timeout_at, Instant as TimeInstant},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn, Instrument, Span};
use uuid::Uuid;

pub(crate) type BufferQueue = Arc<BufferedEvents>;

/// A contended offer carries no payload. Resolve the affected offsets against
/// a single topology and recheck its incarnation before using them.
#[derive(Debug, PartialEq, Eq)]
struct RepairSpan {
    device: DeviceKey,
    generation: ActivationGeneration,
    offsets: Range<u32>,
}

impl RepairSpan {
    fn capture(slots: &SlotDirectorySnapshot, batch: &CanonicalSampleBatch) -> Option<Self> {
        let device = batch.entries.first()?.device_key;
        let binding = slots.resolve_device(device)?;
        if binding.device_id != batch.device_id
            || batch.entries.len() == binding.point_count as usize
        {
            return None;
        }
        let state = slots.channel_store(binding.channel_id)?.load();
        let meta = state.topology.device(binding.local_device_idx)?;
        if meta.key != device || state.activation_generation != binding.activation_generation {
            return None;
        }
        let mut first = u32::MAX;
        let mut end = 0;
        for entry in &batch.entries {
            let point = slots.resolve_point(entry.point_key)?;
            if point.device_key != device
                || point.activation_generation != binding.activation_generation
            {
                return None;
            }
            let offset = meta.relative_offset(point.local_slot)?;
            first = first.min(offset);
            end = end.max(offset.checked_add(1)?);
        }
        Some(Self {
            device,
            generation: binding.activation_generation,
            offsets: first..end,
        })
    }

    fn merge(mut self, other: Self) -> Option<Self> {
        if self.device != other.device || self.generation != other.generation {
            return None;
        }
        self.offsets.start = self.offsets.start.min(other.offsets.start);
        self.offsets.end = self.offsets.end.max(other.offsets.end);
        Some(self)
    }

    fn current(self, slots: &SlotDirectorySnapshot, id: i32) -> Option<Range<u32>> {
        let entry = slots.resolve_device(self.device)?;
        (entry.device_id == id && entry.activation_generation == self.generation)
            .then_some(self.offsets)
    }
}

/// Only the small range descriptor is shared with the forwarder. Never wait
/// for a destination lock or retain a second copy of a point value.
#[derive(Default)]
struct ContendedDevice {
    request: ParkingLotMutex<Option<RepairRequest>>,
    sweep: AtomicBool,
}

#[derive(Debug, PartialEq, Eq)]
enum RepairRequest {
    Device(i32, Option<RepairSpan>),
    Sweep,
}

impl ContendedDevice {
    fn request(&self, id: i32, span: Option<RepairSpan>) {
        let Some(mut pending) = self.request.try_lock() else {
            self.sweep.store(true, Ordering::Release);
            return;
        };
        *pending = Some(match pending.take() {
            None if id > 0 => RepairRequest::Device(id, span),
            Some(RepairRequest::Device(old, prior)) if old == id => {
                let combined = prior.zip(span).and_then(|(a, b)| a.merge(b));
                RepairRequest::Device(id, combined)
            }
            _ => RepairRequest::Sweep,
        });
    }

    fn take(&self) -> Option<RepairRequest> {
        // A racing publisher notifies us after releasing its descriptor.
        let mut guard = self.request.try_lock()?;
        let pending = guard.take();
        if self.sweep.swap(false, Ordering::AcqRel) {
            Some(RepairRequest::Sweep)
        } else {
            pending
        }
    }

    fn pending(&self) -> bool {
        self.sweep.load(Ordering::Acquire)
            || self
                .request
                .try_lock()
                .is_none_or(|pending| pending.is_some())
    }
}

/// The disconnected event queue shares its byte reservations with the delivery ledger.
pub(crate) struct BufferedEvents {
    queue: Mutex<VecDeque<(QueuedEvent, Instant)>>,
    ledger: Arc<Mutex<LatestDelivery>>,
    sync_requested: AtomicBool,
    contended: ContendedDevice,
    notify: Arc<Notify>,
}

/// Roll back admission if an awaiting caller is cancelled before enqueueing.
struct EventReservation {
    buffer: BufferQueue,
    data: Arc<NorthwardData>,
    committed: bool,
    refusal: Option<EventQueueRefusal>,
}

impl Drop for EventReservation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        match self.buffer.ledger.lock() {
            Ok(mut ledger) => {
                if let (Some(reason), false) = (self.refusal.take(), self.data.is_reply()) {
                    ledger.record_ordinary_queue_refusal(reason);
                }
                if let Err(error) = ledger.release_event(&self.data, false) {
                    error!(%error, "Unqueued event admission reservation could not be released");
                }
            }
            Err(_) => error!("Unqueued event admission found a poisoned delivery ledger"),
        }
        self.buffer.notify.notify_one();
    }
}

static NEXT_APP_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

/// Allocate a strictly monotonic, nonzero incarnation identifier for one `AppActor`.
pub(crate) fn next_app_instance_id() -> NGResult<NonZeroU64> {
    let raw = NEXT_APP_INSTANCE_ID
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            current.checked_add(1)
        })
        .map_err(|_| {
            NGError::InvalidStateError("northward app instance identifier space exhausted".into())
        })?;
    NonZeroU64::new(raw).ok_or_else(|| {
        NGError::InvalidStateError("northward app instance identifier must be nonzero".into())
    })
}

/// Per-app transport queues and metrics shared with the supervision observer.
pub struct AppIo {
    /// Strictly monotonic host incarnation identifier for this application instance.
    pub(crate) app_instance_id: NonZeroU64,
    pub prom: Arc<NorthwardAppMetricHandles>,
    pub(crate) data_tx: InstrumentedSender<QueuedEvent>,
    pub(crate) data_rx: InstrumentedReceiver<QueuedEvent>,
    /// Independent reply mailbox; ordinary backlog cannot consume it.
    pub(crate) reply_tx: InstrumentedSender<QueuedEvent>,
    /// Sole worker receiver for the dedicated reply mailbox.
    pub(crate) reply_rx: InstrumentedReceiver<QueuedEvent>,
    pub(crate) buffer_queue: BufferQueue,
    pub buffer_observer: QueueObserver,
    pub(crate) conn_state: Arc<ConnectionStateCell>,
}

impl AppIo {
    pub(crate) fn new(
        metrics_hub: &NGMetricsHub,
        app_id: i32,
        plugin_id: i32,
        queue_policy: QueuePolicy,
        route_generation: RouteGeneration,
    ) -> NGResult<Self> {
        queue_policy
            .validate()
            .map_err(|error| NGError::Error(error.to_string()))?;
        let app_instance_id = next_app_instance_id()?;
        let prom = metrics_hub.register_northward_app_metrics(app_id, plugin_id)?;
        let (data_tx, data_rx) = bounded(
            metrics_hub,
            format!("northward_app_{app_id}"),
            queue_policy.capacity as usize,
        )?;
        let (reply_tx, reply_rx) = bounded(
            metrics_hub,
            format!("northward_app_reply_{app_id}"),
            queue_policy.reply_capacity as usize,
        )?;
        let buffer_capacity = if queue_policy.buffer_enabled {
            u64::from(queue_policy.buffer_capacity) + u64::from(queue_policy.reply_capacity)
        } else {
            0
        };
        let buffer_observer = QueueObserver::new(
            metrics_hub,
            format!("northward_app_buffer_{app_id}"),
            buffer_capacity,
        )?;
        Ok(Self {
            app_instance_id,
            prom,
            data_tx,
            data_rx,
            reply_tx,
            reply_rx,
            buffer_observer,
            buffer_queue: Arc::new(BufferedEvents {
                queue: Mutex::new(VecDeque::new()),
                sync_requested: AtomicBool::new(true),
                contended: ContendedDevice::default(),
                ledger: Arc::new(Mutex::new(LatestDelivery::new(
                    queue_policy,
                    app_instance_id,
                    route_generation,
                ))),
                notify: Arc::new(Notify::new()),
            }),
            conn_state: Arc::new(ConnectionStateCell::default()),
        })
    }
}

/// A single app owns all submission and receipt tasks until shutdown joins them.
pub struct AppActor {
    /// Existing host allocation domain for real reply receiving and rejection ownership.
    original: HostBudget,
    reply_budget: ByteBudget,
    host_runtime: Handle,
    app_id: i32,
    /// Authoritative nonzero host incarnation identity issued to this actor.
    app_instance_id: NonZeroU64,
    app_name: String,
    plugin_id: i32,
    configuration_revision: u64,
    quota_owner_id: Uuid,
    capabilities: InstalledDefinitions,
    span: Span,
    plugin: AppInstance,
    pub(crate) conn_state: Arc<ConnectionStateCell>,
    queue_policy: QueuePolicy,
    data_tx: InstrumentedSender<QueuedEvent>,
    data_rx: Mutex<Option<InstrumentedReceiver<QueuedEvent>>>,
    /// Reply admission cannot queue behind ordinary work.
    reply_tx: InstrumentedSender<QueuedEvent>,
    /// Start transfers this exact receiver to the worker; shutdown drains it.
    reply_rx: Mutex<Option<InstrumentedReceiver<QueuedEvent>>>,
    events_rx: Mutex<Option<Receiver<NorthwardIngress>>>,
    shutdown_token: CancellationToken,
    state: Arc<AtomicU8>,
    shutdown_failure: Mutex<Option<String>>,
    retirement_deadline: OnceLock<TimeInstant>,
    native_stop: AsyncMutex<Option<JoinHandle<NorthwardResult<()>>>>,
    delivery_drain: Arc<ParkingLotMutex<DeliveryDrain>>,
    prom: Arc<NorthwardAppMetricHandles>,
    buffer_queue: BufferQueue,
    buffer_observer: QueueObserver,
    manager: Option<Weak<NGNorthwardManager>>,
    tasks: AsyncMutex<JoinSet<()>>,
    lifecycle: AsyncMutex<()>,
    created_at: DateTime<Utc>,
    created_at_monotonic: Instant,
}

/// Construction inputs supplied by the northward topology owner.
pub(super) struct AppActorParams {
    /// The topology owner supplies its existing process domain, never a fresh quota.
    pub original: HostBudget,
    pub reply_budget: ByteBudget,
    pub host_runtime: Handle,
    pub app_id: i32,
    pub app_name: String,
    pub plugin_id: i32,
    /// Exact validated configuration used to construct this installed instance.
    pub configuration_revision: u64,
    /// Immutable registry from the factory that created this exact plugin.
    pub capabilities: InstalledDefinitions,
    pub plugin: AppInstance,
    pub events_rx: Receiver<NorthwardIngress>,
    pub queue_policy: QueuePolicy,
    pub shutdown_token: CancellationToken,
    pub io: AppIo,
    /// Optional southward handle used exclusively by this actor's worker to repair its
    /// own deferred devices without coupling back into the global southward dirty queue.
    pub manager: Option<Weak<NGNorthwardManager>>,
}

impl AppActor {
    pub(super) fn new(params: AppActorParams) -> NGResult<Self> {
        if params.configuration_revision == 0 {
            return Err(NGError::ConfigurationError(
                "installed app revision must be positive".into(),
            ));
        }
        params
            .queue_policy
            .validate()
            .map_err(|error| NGError::Error(error.to_string()))?;
        if params.queue_policy.delivery_max_in_flight < 2 {
            return Err(NGError::Error(
                "at least two delivery slots are required to reserve event capacity".into(),
            ));
        }
        params
            .io
            .buffer_queue
            .ledger
            .lock()
            .map_err(|_| poisoned())?
            .destination = Some((params.app_id, params.configuration_revision));
        Ok(Self {
            original: params.original,
            reply_budget: params.reply_budget,
            host_runtime: params.host_runtime,
            app_id: params.app_id,
            app_instance_id: params.io.app_instance_id,
            app_name: params.app_name,
            plugin_id: params.plugin_id,
            configuration_revision: params.configuration_revision,
            quota_owner_id: Uuid::new_v4(),
            capabilities: params.capabilities,
            span: tracing::info_span!(
                "northward-app",
                app_id = params.app_id,
                app_instance_id = params.io.app_instance_id.get(),
                plugin_id = params.plugin_id
            ),
            plugin: params.plugin,
            conn_state: params.io.conn_state,
            queue_policy: params.queue_policy,
            data_tx: params.io.data_tx,
            data_rx: Mutex::new(Some(params.io.data_rx)),
            reply_tx: params.io.reply_tx,
            reply_rx: Mutex::new(Some(params.io.reply_rx)),
            events_rx: Mutex::new(Some(params.events_rx)),
            shutdown_token: params.shutdown_token,
            state: Arc::new(AtomicU8::new(AppActorState::Uninitialized as u8)),
            shutdown_failure: Mutex::new(None),
            retirement_deadline: OnceLock::new(),
            native_stop: AsyncMutex::new(None),
            delivery_drain: Arc::default(),
            prom: params.io.prom,
            buffer_queue: params.io.buffer_queue,
            buffer_observer: params.io.buffer_observer,
            manager: params.manager,
            tasks: AsyncMutex::new(JoinSet::new()),
            lifecycle: AsyncMutex::new(()),
            created_at: Utc::now(),
            created_at_monotonic: Instant::now(),
        })
    }

    pub fn metrics_snapshot(&self) -> NorthwardAppMetricsSnapshot {
        self.prom.snapshot()
    }
    /// Read the original per-app queues without waiting behind publication or encoding.
    pub(crate) fn queue_quota_snapshot(&self) -> Option<NorthwardAppQueueSnapshot> {
        let ledger = self.buffer_queue.ledger.try_lock().ok()?;
        let lifecycle = self.state();
        if matches!(
            lifecycle,
            AppActorState::Uninitialized | AppActorState::Stopped
        ) {
            return None;
        }
        let policy = self.queue_policy;
        let now = Instant::now();
        let mailbox = |sender: &InstrumentedSender<QueuedEvent>| {
            let (limit, available) = sender.mailbox_slots();
            AppQueueMailboxUsage {
                limit: limit.into(),
                occupied: limit.saturating_sub(available).into(),
                available: available.into(),
            }
        };
        Some(NorthwardAppQueueSnapshot {
            app_id: self.app_id,
            owner_id: self.quota_owner_id,
            configuration_revision: QuotaAmount(self.configuration_revision),
            sampled_at: Utc::now(),
            owner_uptime_ms: QuotaAmount(
                now.saturating_duration_since(self.created_at_monotonic)
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
            ),
            accepting: lifecycle == AppActorState::Running
                && !self.shutdown_token.is_cancelled()
                && !self.data_tx.is_closed()
                && !self.reply_tx.is_closed(),
            connected: self.conn_state.latest.load().phase == Phase::Connected,
            ordinary_mailbox: mailbox(&self.data_tx),
            reply_mailbox: mailbox(&self.reply_tx),
            retention: ledger.quota_retention(),
            delivery: AppQueueDeliveryPolicy {
                ordinary_attempt_limit: QuotaAmount(u64::from(policy.delivery_max_in_flight)),
                latest_attempt_limit: QuotaAmount(u64::from(policy.delivery_max_in_flight - 1)),
                reply_attempt_limit: QuotaAmount(u64::from(policy.reply_max_in_flight)),
                payload_limit_bytes: QuotaAmount(policy.delivery_max_payload_bytes),
                timeout_ms: QuotaAmount(policy.delivery_timeout_ms),
                retry_ms: QuotaAmount(policy.delivery_retry_ms),
            },
            progress: {
                let mut progress = ledger.quota_progress(now);
                progress.has_pending_work |=
                    ledger.has_repair_devices() || self.buffer_queue.contended.pending();
                progress
            },
        })
    }

    /// Confirm the exact queue policy on the current original actor.
    pub(crate) fn queue_policy_witness(
        &self,
        desired_revision: QuotaAmount,
        desired: QueuePolicy,
    ) -> Option<QuotaPolicyWitness> {
        (self.configuration_revision == desired_revision.0
            && self.queue_policy == desired
            && self.state() == AppActorState::Running
            && !self.shutdown_token.is_cancelled()
            && !self.data_tx.is_closed()
            && !self.reply_tx.is_closed())
        .then_some(QuotaPolicyWitness {
            owner_id: self.quota_owner_id,
            policy_revision: desired_revision,
        })
    }

    /// Revoke accepted control operations when this exact application instance stops.
    pub(crate) fn control_cancellation(&self) -> CancellationToken {
        self.shutdown_token.child_token()
    }

    pub fn app_id(&self) -> i32 {
        self.app_id
    }

    /// Return the unique nonzero host incarnation identifier of this app actor.
    pub fn app_instance_id(&self) -> NonZeroU64 {
        self.app_instance_id
    }

    /// Synchronize the authoritative route generation for this actor and fence stale attempts.
    pub(crate) fn sync_route_generation(&self, generation: RouteGeneration) -> NGResult<()> {
        let mut ledger = self.buffer_queue.ledger.lock().map_err(|_| poisoned())?;
        ledger.set_route_generation(generation, Instant::now());
        drop(ledger);
        self.buffer_queue.notify.notify_one();
        Ok(())
    }

    /// Synchronously prune revoked devices and advance the authoritative route generation.
    pub(crate) fn revoke_scope(
        &self,
        generation: RouteGeneration,
        keep_device: impl Fn(i32) -> bool,
    ) -> NGResult<()> {
        let mut ledger = self.buffer_queue.ledger.lock().map_err(|_| poisoned())?;
        ledger.revoke_scope(generation, keep_device, Instant::now());
        drop(ledger);
        self.buffer_queue.notify.notify_one();
        Ok(())
    }

    pub(super) fn request_device_sync(&self) {
        self.buffer_queue
            .sync_requested
            .store(true, Ordering::Release);
        self.buffer_queue.notify.notify_one();
    }

    /// The shared forwarder never queues behind a destination ledger. A missed
    /// offer wakes only this destination to reread the affected source range.
    pub(super) fn offer_snapshot(
        &self,
        manager: &NGNorthwardManager,
        route: RouteGeneration,
        batch: &CanonicalSampleBatch,
    ) -> bool {
        if self.ensure_running().is_err() {
            return false;
        }
        let defer = || {
            let slots = manager.southward_manager.runtime.slot_directory.load();
            let span = RepairSpan::capture(&slots, batch);
            self.buffer_queue.contended.request(batch.device_id, span);
            self.buffer_queue.notify.notify_one();
        };
        let Ok(mut ledger) = self.buffer_queue.ledger.try_lock() else {
            defer();
            return false;
        };
        if self.ensure_running().is_err() {
            return false;
        }
        let accepted = manager.admit_snapshot(self.app_id, route, batch, &mut ledger);
        match accepted {
            SnapshotAdmission::Admitted if ledger.has_unindexed_refusal(batch.device_id) => {
                ledger.mark_repair_device(batch.device_id)
            }
            SnapshotAdmission::Deferred => {
                drop(ledger);
                defer();
                return false;
            }
            SnapshotAdmission::Capacity | SnapshotAdmission::Split => {
                ledger.mark_repair_device(batch.device_id)
            }
            SnapshotAdmission::Oversized | SnapshotAdmission::Superseded => {}
            SnapshotAdmission::AwaitingAnnouncement => {
                if !ledger.defer_announcement(batch.device_id) {
                    self.buffer_queue
                        .sync_requested
                        .store(true, Ordering::Release);
                }
            }
            SnapshotAdmission::Admitted | SnapshotAdmission::Obsolete => {}
        }
        drop(ledger);
        self.buffer_queue.notify.notify_one();
        accepted == SnapshotAdmission::Admitted
    }

    pub(super) fn has_announcement(
        &self,
        id: i32,
        key: DeviceKey,
        generation: IngressGeneration,
    ) -> NGResult<bool> {
        Ok(self
            .buffer_queue
            .ledger
            .lock()
            .map_err(|_| poisoned())?
            .is_announced(id, key, Some(generation)))
    }
    /// Return true when a refused lifecycle transition requires a roster rescan.
    pub(super) fn defer_announcement(&self, id: i32) -> NGResult<bool> {
        let indexed = self
            .buffer_queue
            .ledger
            .lock()
            .map_err(|_| poisoned())?
            .defer_announcement(id);
        self.buffer_queue.notify.notify_one();
        Ok(!indexed)
    }

    pub(super) fn record_announcement(
        &self,
        device_id: i32,
        key: DeviceKey,
        source: Option<IngressGeneration>,
        route: RouteGeneration,
    ) -> NGResult<()> {
        let mut ledger = self.buffer_queue.ledger.lock().map_err(|_| poisoned())?;
        if ledger.route_generation() == route {
            ledger.set_announcement(device_id, key, source);
        }
        drop(ledger);
        self.buffer_queue.notify.notify_one();
        Ok(())
    }
    pub fn app_name(&self) -> String {
        self.app_name.clone()
    }
    pub fn plugin_id(&self) -> i32 {
        self.plugin_id
    }
    pub fn state(&self) -> AppActorState {
        AppActorState::from(self.state.load(Ordering::Acquire))
    }
    pub fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }
    /// Own the only plugin-to-gateway bridge before or after actor startup.
    pub(crate) async fn attach_event_bridge(
        self: &Arc<Self>,
        metrics_hub: Arc<NGMetricsHub>,
        events_bus: Arc<NorthwardEventsBus>,
    ) -> NGResult<()> {
        let lifecycle_guard = self.lifecycle.lock().await;
        if self.shutdown_token.is_cancelled() {
            return Err(NGError::InvalidStateError(
                "app event bridge is stopped".into(),
            ));
        }
        let mut events = self
            .events_rx
            .lock()
            .map_err(|_| poisoned())?
            .take()
            .ok_or_else(|| {
                NGError::InvalidStateError("app event bridge already owns the receiver".into())
            })?;
        let token = self.shutdown_token.clone();
        let state = Arc::clone(&self.state);
        let app_id = self.app_id;
        let source = Arc::downgrade(self);
        self.tasks.lock().await.spawn_on(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => break,
                    event = events.recv() => {
                        let Some(event) = event else { break; };
                        metrics_hub.inc_northward_events_received();
                        if AppActorState::from(state.load(Ordering::Acquire)) != AppActorState::Running {
                            debug!(app_id, "Ignored command from an inactive app instance");
                            continue;
                        }
                        let mut submission = NorthwardEventSubmission::from(event);
                        let result = tokio::select! {
                            biased;
                            _ = token.cancelled() => break,
                            result = events_bus.submit(app_id, source.clone(), &mut submission) => result,
                        };
                        if let Err(reason) = result {
                            warn!(app_id, %reason, "Northward event admission rejected");
                            let (event, _receiving) = match submission.into_rejected() {
                                Ok(event) => event,
                                Err(error) => {
                                    error!(app_id, %error, "Northward rejected event ownership was lost");
                                    break;
                                }
                            };
                            let Some(actor) = source.upgrade() else { break; };
                            let Some(event) = event else { continue; };
                            let response = match actor.rejected_event_response(event, reason) {
                                Ok(Some(response)) => response,
                                Ok(None) => continue,
                                Err(error) => { warn!(app_id, %error, "Rejected write response receiving refused"); continue; }
                            };
                            tokio::select! {
                                biased;
                                _ = token.cancelled() => break,
                                result = actor.send_data(Arc::new(response)) => match result {
                                    Ok(true) => {},
                                    Ok(false) => warn!(app_id, "Northward event rejection response could not be admitted"),
                                    Err(error) => warn!(app_id, %error, "Northward event rejection response failed"),
                                }
                            }
                        }
                    }
                }
            }
        }.instrument(self.span.clone()), &self.host_runtime);
        drop(lifecycle_guard);
        Ok(())
    }

    /// Atomic latest replacement from a shared canonical batch; never awaits or blocks fan-out.
    #[cfg(test)]
    pub(crate) fn send_snapshot(&self, batch: &CanonicalSampleBatch) -> NGResult<bool> {
        self.ensure_running()?;
        let accepted = {
            let mut ledger = self.buffer_queue.ledger.lock().map_err(|_| poisoned())?;
            self.ensure_running()?;
            ledger.admit(batch, Instant::now())?
        };
        if accepted {
            self.buffer_queue.notify.notify_one();
        }
        Ok(accepted)
    }

    /// Non-blocking synchronous event admission for the shared forwarder and lifecycle reconciler.
    ///
    /// Unlike `send_data().await`, this never blocks on `DropPolicy::Block` so one slow or
    /// full destination cannot stall lifecycle or telemetry fan-out for healthy sinks.
    pub(crate) fn try_send_data_immediate(&self, data: Arc<NorthwardData>) -> NGResult<bool> {
        self.ensure_running()?;
        let connected = self.conn_state.latest.load().phase.is_connected();
        if !connected && !self.queue_policy.buffer_enabled {
            self.prom.record_uplink_dropped();
            return Ok(false);
        }
        let Some(queued) = self
            .buffer_queue
            .ledger
            .lock()
            .map_err(|_| poisoned())?
            .queue_event(&data)?
        else {
            self.prom.record_uplink_dropped();
            return Ok(false);
        };
        let mut reservation = EventReservation {
            buffer: Arc::clone(&self.buffer_queue),
            data: Arc::clone(&data),
            committed: false,
            refusal: None,
        };
        let reply = data.is_reply();
        let result = if !connected {
            let mut queue = self.buffer_queue.queue.lock().map_err(|_| poisoned())?;
            let capacity = if reply {
                self.queue_policy.reply_capacity
            } else {
                self.queue_policy.buffer_capacity
            } as usize;
            if self.shutdown_token.is_cancelled() {
                Err(NGError::InvalidStateError("app is stopping".into()))
            } else if queue
                .iter()
                .filter(|(queued, _)| queued.data.is_reply() == reply)
                .count()
                >= capacity
            {
                self.buffer_observer.dropped(DropReason::BufferFull);
                reservation.refusal = Some(EventQueueRefusal::DisconnectedBufferFull);
                Ok(false)
            } else {
                queue.push_back((queued, Instant::now()));
                self.buffer_observer.inc();
                Ok(true)
            }
        } else {
            let sender = if reply { &self.reply_tx } else { &self.data_tx };
            match sender.try_send(queued) {
                Ok(()) => Ok(true),
                Err(TrySendError::Full(_)) => {
                    reservation.refusal = Some(EventQueueRefusal::MailboxFull);
                    Ok(false)
                }
                Err(TrySendError::Closed(_)) => {
                    Err(NGError::Error("app event channel closed".into()))
                }
            }
        };
        if matches!(result, Ok(true)) {
            reservation.committed = true;
            self.buffer_queue.notify.notify_one();
        } else {
            self.prom.record_uplink_dropped();
        }
        result
    }

    /// Remove the revoked application's pending snapshots, retaining issued work.
    pub(crate) fn clear_snapshots(&self) -> NGResult<()> {
        self.buffer_queue
            .ledger
            .lock()
            .map_err(|_| poisoned())?
            .clear_snapshots();
        self.buffer_queue.notify.notify_one();
        Ok(())
    }

    pub(super) fn snapshot_admissions(&self) -> NGResult<u64> {
        Ok(self
            .buffer_queue
            .ledger
            .lock()
            .map_err(|_| poisoned())?
            .snapshot_admissions())
    }

    /// Prune against one captured roster, without acquiring southward locks inside the ledger.
    pub(super) fn retain_snapshots(
        &self,
        directory: &SlotDirectorySnapshot,
        route: &SubscriptionInfo,
        admissions: u64,
    ) -> NGResult<bool> {
        let applied = self
            .buffer_queue
            .ledger
            .lock()
            .map_err(|_| poisoned())?
            .retain_snapshots(
                admissions,
                |id| route.permits(id) && directory.device_key(id).is_some(),
                |entry| {
                    route.permits(entry.device_id)
                        && directory.resolve_point(entry.point_key).is_some_and(|p| {
                            p.device_key == entry.device_key && p.fixed_scope == entry.scope
                        })
                },
            );
        if applied {
            self.buffer_queue.notify.notify_one();
        }
        Ok(applied)
    }

    fn ensure_running(&self) -> NGResult<()> {
        if self.state() != AppActorState::Running || self.shutdown_token.is_cancelled() {
            return Err(NGError::InvalidStateError(format!(
                "App {} is not running",
                self.app_id
            )));
        }
        Ok(())
    }

    /// Keep the durable result's host owner through the final queued reply consumer.
    pub(crate) fn retain_control_reply(
        &self,
        original: HostShared<HostDataLease>,
    ) -> NGResult<Shared<DataLease>> {
        struct ReplyOwner {
            receiving: DataLease,
            _original: HostShared<HostDataLease>,
        }

        if !original.is_admitted_by(&self.original)
            || !HostDataLease::is_admitted_by(&original, &self.original)
        {
            return Err(NGError::DataAdmission);
        }
        Shared::try_new(&self.reply_budget, || ReplyOwner {
            receiving: DataLease::from(ByteLease::new(self.reply_budget.clone())),
            _original: original,
        })
        .map(|owner| owner.map(|reply| &reply.receiving))
        .map_err(|_| NGError::DataAdmission)
    }

    /// Admit an independent RPC/lifecycle/alarm event without coalescing its meaning.
    pub async fn send_data(&self, data: Arc<NorthwardData>) -> NGResult<bool> {
        let receiving = match data.as_ref() {
            NorthwardData::WritePointResponse(response) => {
                if !response.is_admitted_by(&self.reply_budget) {
                    return Err(NGError::DataAdmission);
                }
                Some(response.receiving().ok_or(NGError::DataAdmission)?.clone())
            }
            _ => None,
        };
        let mut working = receiving
            .as_ref()
            .map(|owner| self.response_error_work(owner))
            .transpose()?;
        let result = async {
            self.ensure_running()?;
            let connected = self.conn_state.latest.load().phase.is_connected();
            if !connected && !self.queue_policy.buffer_enabled {
                self.prom.record_uplink_dropped();
                return Ok(false);
            }
            let Some(queued) = self
                .buffer_queue
                .ledger
                .lock()
                .map_err(|_| poisoned())?
                .queue_event(&data)?
            else {
                self.prom.record_uplink_dropped();
                return Ok(false);
            };
            let mut reservation = EventReservation {
                buffer: Arc::clone(&self.buffer_queue),
                data: Arc::clone(&data),
                committed: false,
                refusal: None,
            };
            let reply = data.is_reply();
            let result = if !connected {
                let mut queue = self.buffer_queue.queue.lock().map_err(|_| poisoned())?;
                let capacity = if reply {
                    self.queue_policy.reply_capacity
                } else {
                    self.queue_policy.buffer_capacity
                } as usize;
                if self.shutdown_token.is_cancelled() {
                    Err(NGError::InvalidStateError("app is stopping".into()))
                } else if queue.iter().filter(|(queued, _)| queued.data.is_reply() == reply).count() >= capacity {
                    self.buffer_observer.dropped(DropReason::BufferFull);
                    reservation.refusal = Some(EventQueueRefusal::DisconnectedBufferFull);
                    Ok(false)
                } else {
                    queue.push_back((queued, Instant::now()));
                    self.buffer_observer.inc();
                    Ok(true)
                }
            } else {
                let sender = if reply { &self.reply_tx } else { &self.data_tx };
                match self.queue_policy.drop_policy {
                    DropPolicy::Discard => match sender.try_send(queued) {
                        Ok(()) => Ok(true),
                        Err(TrySendError::Full(_)) => {
                            reservation.refusal = Some(EventQueueRefusal::MailboxFull);
                            Ok(false)
                        }
                        Err(TrySendError::Closed(_)) => {
                            Err(NGError::Error("app event channel closed".into()))
                        }
                    },
                    DropPolicy::Block => tokio::select! {
                        biased;
                        _ = self.shutdown_token.cancelled() => Err(NGError::InvalidStateError("app is stopping".into())),
                        result = sender.send_timeout(queued, Duration::from_millis(self.queue_policy.block_duration)) => match result {
                            Ok(()) => Ok(true),
                            Err(SendTimeoutError::Timeout(_)) => {
                                reservation.refusal = Some(EventQueueRefusal::MailboxWaitElapsed);
                                Ok(false)
                            }
                            Err(SendTimeoutError::Closed(_)) => Err(NGError::Error("app event channel closed".into())),
                        }
                    }
                }
            };
            if matches!(result, Ok(true)) {
                reservation.committed = true;
                self.buffer_queue.notify.notify_one();
            } else {
                self.prom.record_uplink_dropped();
            }
            result
        }
        .await;
        match (result, receiving) {
            (Err(error), Some(receiving)) => {
                let Some(mut credit) = working.take() else {
                    drop(error);
                    return Err(NGError::DataAdmission);
                };
                if receiving.merge(&mut credit).is_err()
                    || receiving
                        .grow(Layout::new::<BackingOwner<NGError, Shared<DataLease>>>().size())
                        .is_err()
                {
                    drop(error);
                    return Err(NGError::DataAdmission);
                }
                Err(NGError::StdError(Box::new(BackingOwner::new(
                    error, receiving,
                ))))
            }
            (result, _) => result,
        }
    }

    /// Pre-admit this closed reply path's fixed Actor/native JSON-counting diagnostics.
    fn response_error_work(&self, receiving: &Shared<DataLease>) -> NGResult<ByteLease> {
        // i32 app IDs need at most the signed decimal width shown here. The only
        // writer failure for this closed serde Value graph is the fixed byte limit.
        let maximum = [
            "App -2147483648 is not running",
            "app delivery state is unavailable",
            "app is stopping",
            "app event channel closed",
            "delivery payload exceeds budget or cannot serialize: delivery payload exceeds byte limit",
        ].into_iter().map(str::len).max().ok_or(NGError::DataAdmission)?;
        let peak = maximum
            .checked_mul(2)
            .map(|n| n.max(8))
            .and_then(|n| n.checked_add(maximum))
            .and_then(|n| n.checked_add("delivery payload exceeds byte limit".len()))
            .ok_or(NGError::DataAdmission)?;
        receiving
            .budget()
            .reserve(peak)
            .ok_or(NGError::DataAdmission)
    }

    /// Flush each bounded class without letting a full ordinary head block admitted replies.
    pub(crate) fn flush_buffer(
        buffer_queue: &BufferQueue,
        data_tx: &InstrumentedSender<QueuedEvent>,
        reply_tx: &InstrumentedSender<QueuedEvent>,
        policy: QueuePolicy,
        app_id: i32,
        prom: &Arc<NorthwardAppMetricHandles>,
        observer: &QueueObserver,
    ) -> NGResult<usize> {
        let mut queue = buffer_queue.queue.lock().map_err(|_| poisoned())?;
        let count = queue.len();
        let mut flushed = 0;
        let mut ordinary_blocked = false;
        let mut reply_blocked = false;
        let mut failure = None;
        for _ in 0..count {
            let Some((queued, received)) = queue.pop_front() else {
                break;
            };
            observer.dec();
            if !is_lifecycle(&queued.data)
                && policy.buffer_expire_ms > 0
                && received.elapsed() > Duration::from_millis(policy.buffer_expire_ms)
            {
                buffer_queue
                    .ledger
                    .lock()
                    .map_err(|_| poisoned())?
                    .release_event(&queued.data, false)?;
                observer.dropped(DropReason::Expired);
                prom.record_uplink_dropped();
                continue;
            }
            let reply = queued.data.is_reply();
            let blocked = if reply {
                &mut reply_blocked
            } else {
                &mut ordinary_blocked
            };
            if *blocked {
                queue.push_back((queued, received));
                observer.inc();
                continue;
            }
            let sender = if reply { reply_tx } else { data_tx };
            match sender.try_send(queued) {
                Ok(()) => flushed += 1,
                Err(TrySendError::Full(data)) => {
                    *blocked = true;
                    queue.push_back((data, received));
                    observer.inc();
                }
                Err(TrySendError::Closed(data)) => {
                    *blocked = true;
                    queue.push_back((data, received));
                    observer.inc();
                    if failure.is_none() {
                        failure = Some(NGError::Error(format!(
                            "App {app_id} event channel closed during flush"
                        )));
                    }
                }
            }
        }
        if flushed > 0 {
            buffer_queue.notify.notify_one();
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(flushed),
        }
    }

    /// Exact installed configuration, independent of later desired database state.
    pub(crate) fn configuration_revision(&self) -> u64 {
        self.configuration_revision
    }

    /// Immutable definitions from the factory that created this exact app.
    pub(crate) fn capabilities(&self) -> InstalledDefinitions {
        self.capabilities.clone()
    }

    /// Forward only the host-admitted observation; no raw JSON object crosses this boundary.
    pub(crate) async fn invoke_capability(
        &self,
        capability_id: &str,
        request: Bytes,
        context: Context,
    ) -> NorthwardResult<Reply> {
        self.plugin
            .invoke_capability(capability_id, request, context)
            .await
    }

    pub async fn wait_for_connected(&self, timeout_ms: u64) -> NGResult<()> {
        let mut receiver = self.conn_state.subscribe();
        let outcome = match timeout(
            Duration::from_millis(timeout_ms),
            receiver.wait_for(|state| matches!(state.phase, Phase::Connected | Phase::Failed)),
        )
        .await
        {
            Ok(Ok(state)) if state.phase == Phase::Connected => Ok(()),
            Ok(Ok(state)) => Err(NGError::Error(format!(
                "Plugin connection failed: {:?}",
                state.last_failure
            ))),
            Ok(Err(_)) => Err(NGError::Error(
                "Plugin connection state channel closed".into(),
            )),
            Err(_) => Err(NGError::Error(format!(
                "Plugin connection timeout after {timeout_ms} ms"
            ))),
        };
        outcome
    }

    /// Start once; restart creates a fresh actor and fresh cancellation ownership.
    pub async fn start(&self) -> NGResult<()> {
        let lifecycle_guard = self.lifecycle.lock().await;
        if self.state() != AppActorState::Uninitialized || self.shutdown_token.is_cancelled() {
            return Err(NGError::InvalidStateError(format!(
                "Cannot start app {} from {:?}",
                self.app_id,
                self.state()
            )));
        }
        let receiver = self
            .data_rx
            .lock()
            .map_err(|_| poisoned())?
            .take()
            .ok_or_else(|| NGError::InvalidStateError("app receiver already consumed".into()))?;
        let reply_receiver = self
            .reply_rx
            .lock()
            .map_err(|_| poisoned())?
            .take()
            .ok_or_else(|| {
                NGError::InvalidStateError("app reply receiver already consumed".into())
            })?;
        self.state
            .store(AppActorState::Starting as u8, Ordering::Release);
        self.prom.set_state(AppActorState::Starting as u8 as i64);
        let worker = Worker {
            app_id: self.app_id,
            app_instance_id: self.app_instance_id,
            plugin: self.plugin.clone(),
            prom: Arc::clone(&self.prom),
            policy: self.queue_policy,
            retirement: Arc::clone(&self.delivery_drain),
            receiver,
            reply_receiver,
            data_tx: self.data_tx.clone(),
            reply_tx: self.reply_tx.clone(),
            buffer: Arc::clone(&self.buffer_queue),
            buffer_observer: self.buffer_observer.clone(),
            manager: self.manager.clone(),
            sessions: self.conn_state.subscribe_session(),
            token: self.shutdown_token.clone(),
        };
        let mut tasks = self.tasks.lock().await;
        tasks.spawn_on(
            worker.run().instrument(self.span.clone()),
            &self.host_runtime,
        );
        let plugin = self.plugin.clone();
        let token = self.shutdown_token.clone();
        let app_id = self.app_id;
        tasks.spawn_on(async move {
            tokio::select! {
                _ = token.cancelled() => {},
                result = plugin.start() => if let Err(error) = result { error!(app_id, %error, "Plugin start failed"); },
            }
        }.instrument(self.span.clone()), &self.host_runtime);
        self.state
            .store(AppActorState::Running as u8, Ordering::Release);
        self.prom.set_state(AppActorState::Running as u8 as i64);
        drop(tasks);
        drop(lifecycle_guard);
        Ok(())
    }

    /// Fence new work, retire every issued receipt, then stop its original native session.
    pub async fn stop(&self, requested: Option<TimeInstant>) -> NGResult<()> {
        let deadline = self.fence_deliveries(requested);
        let lifecycle_guard = self.lifecycle.lock().await;
        if self.state() == AppActorState::Stopped {
            return Ok(());
        }
        self.state
            .store(AppActorState::Stopping as u8, Ordering::Release);
        self.prom.set_state(AppActorState::Stopping as u8 as i64);
        if let Some(reason) = self
            .shutdown_failure
            .lock()
            .map_err(|_| poisoned())?
            .as_ref()
        {
            self.state
                .store(AppActorState::Error as u8, Ordering::Release);
            self.prom.set_state(AppActorState::Error as u8 as i64);
            return Err(incomplete_shutdown(reason.clone()));
        }
        let mut failures = Vec::new();
        let mut tasks = self.tasks.lock().await;
        let joined = timeout_at(deadline, async {
            while let Some(result) = tasks.join_next().await {
                if let Err(error) = result {
                    failures.push(format!("app task failed during stop: {error}"));
                }
            }
        })
        .await
        .is_ok();
        if joined {
            let drain = self.delivery_drain();
            if drain.unconfirmed != 0 {
                failures.push(format!(
                    "{} issued deliveries ended without confirmation",
                    drain.unconfirmed
                ));
            }
            let mut owned_stop = self.native_stop.lock().await;
            let handle = owned_stop.get_or_insert_with(|| {
                let plugin = self.plugin.clone();
                self.host_runtime.spawn(async move { plugin.stop().await })
            });
            match timeout_at(deadline, handle).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(error))) => failures.push(format!("plugin stop failed: {error}")),
                Ok(Err(error)) => failures.push(format!("plugin stop task failed: {error}")),
                Err(_) => failures
                    .push("native session did not retire before the original deadline".into()),
            }
        } else {
            failures
                .push("app task shutdown deadline expired with original owners retained".into());
        }
        if !failures.is_empty() {
            let reason = failures.join("; ").chars().take(1024).collect::<String>();
            self.state
                .store(AppActorState::Error as u8, Ordering::Release);
            self.prom.set_state(AppActorState::Error as u8 as i64);
            self.prom.record_error_event();
            *self.shutdown_failure.lock().map_err(|_| poisoned())? = Some(reason.clone());
            error!(app_id = self.app_id, %reason, "App remains quarantined after incomplete shutdown");
            return Err(incomplete_shutdown(reason));
        }
        self.state
            .store(AppActorState::Stopped as u8, Ordering::Release);
        self.prom.set_state(AppActorState::Stopped as u8 as i64);
        drop(tasks);
        drop(lifecycle_guard);
        Ok(())
    }

    /// Capture the first cutoff before any wait and stop selecting further work.
    pub(super) fn fence_deliveries(&self, requested: Option<TimeInstant>) -> TimeInstant {
        let deadline = *self.retirement_deadline.get_or_init(|| {
            requested.unwrap_or_else(|| {
                TimeInstant::now() + Duration::from_millis(self.queue_policy.delivery_timeout_ms)
            })
        });
        self.shutdown_token.cancel();
        deadline
    }

    pub(crate) fn delivery_drain(&self) -> DeliveryDrain {
        *self.delivery_drain.lock()
    }

    pub fn get_connection_state(&self) -> Arc<ConnectionState> {
        self.conn_state.latest.load_full()
    }
}

fn poisoned() -> NGError {
    NGError::Error("app delivery state is unavailable".into())
}

fn incomplete_shutdown(reason: String) -> NGError {
    NGError::StdError(Box::new(NorthwardError::ShutdownIncomplete { reason }))
}

impl AppActor {
    /// Reply to this original instance without resolving or executing the refused request.
    fn rejected_event_response(
        &self,
        event: NorthwardEvent,
        reason: NGError,
    ) -> NGResult<Option<NorthwardData>> {
        let kind = reason.point_write_kind();
        Ok(match event {
            NorthwardEvent::CommandReceived(command) => {
                let input = command.receiving.clone();
                Some(NorthwardData::RpcResponse(
                    ClientRpcResponse::error(
                        command.correlation_id,
                        command.target_type,
                        command.device_id.unwrap_or_default(),
                        command.device_name,
                        reason.to_string(),
                    )
                    .with_receiving(input, None),
                ))
            }
            NorthwardEvent::WritePoint(request) => {
                let receiving = Shared::try_new(&self.reply_budget, || {
                    DataLease::from(ByteLease::new(self.reply_budget.clone()))
                })
                .map_err(|_| NGError::DataAdmission)?;
                let labels = Layout::new::<[usize; 2]>()
                    .extend(
                        Layout::array::<u8>("unknown".len()).map_err(|_| NGError::DataAdmission)?,
                    )
                    .map_err(|_| NGError::DataAdmission)?
                    .0
                    .pad_to_align()
                    .size()
                    .checked_mul(2)
                    .ok_or(NGError::DataAdmission)?;
                let envelope = Layout::new::<[usize; 2]>()
                    .extend(Layout::new::<NorthwardData>())
                    .map_err(|_| NGError::DataAdmission)?
                    .0
                    .pad_to_align()
                    .size();
                receiving
                    .grow(
                        request
                            .request_id
                            .capacity()
                            .checked_add(labels)
                            .and_then(|n| n.checked_add(envelope))
                            .ok_or(NGError::DataAdmission)?,
                    )
                    .map_err(|_| NGError::DataAdmission)?;
                let message = receiving
                    .format(format_args!("{reason}"))
                    .map_err(|_| NGError::DataAdmission)?;
                Some(NorthwardData::WritePointResponse(
                    WritePointResponse::rejected(
                        WritePointResponseTarget {
                            request_id: request.request_id,
                            point_id: request.point_id,
                            device_id: 0,
                            device_name: Arc::from("unknown"),
                            point_key: Arc::from("unknown"),
                        },
                        WritePointError::new(kind, message),
                        Utc::now(),
                        receiving,
                    ),
                ))
            }
            NorthwardEvent::RpcResponseReceived(_) => None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EventState {
    Pending(Instant),
    Submitted(Uuid, DeliveryFencing),
    Rejected,
    Unconfirmed,
}

struct PendingEvent {
    id: Uuid,
    data: Arc<NorthwardData>,
    state: EventState,
}

impl PendingEvent {
    fn new(data: Arc<NorthwardData>) -> Self {
        Self {
            id: Uuid::new_v4(),
            data,
            state: EventState::Pending(Instant::now()),
        }
    }
}

#[derive(Clone, Copy)]
enum AttemptKind {
    Latest,
    Event(Uuid),
    /// Reply tickets use their own window and do not consume ordinary event/point slots.
    Reply(Uuid),
}

#[derive(Clone, Copy)]
struct AttemptOwner {
    id: Uuid,
    fencing: DeliveryFencing,
    kind: AttemptKind,
    started: Instant,
}

/// The same remaining slots authorize work and its next timer. Replies have
/// independent capacity. An ordinary window reserves one place for each class.
struct SendWindow {
    ordinary: usize,
    latest: usize,
    events: usize,
    replies: usize,
    event_due: Option<Instant>,
    reply_due: Option<Instant>,
}

impl SendWindow {
    fn remaining(policy: QueuePolicy, owners: &HashMap<Id, AttemptOwner>) -> Self {
        let total = policy.delivery_max_in_flight as usize;
        let mut slots = Self {
            ordinary: total,
            latest: total.saturating_sub(1),
            events: total.saturating_sub(1),
            replies: policy.reply_max_in_flight as usize,
            event_due: None,
            reply_due: None,
        };
        for owner in owners.values() {
            slots.take(owner.kind);
        }
        slots
    }

    fn take(&mut self, kind: AttemptKind) {
        match kind {
            AttemptKind::Reply(_) => self.replies -= 1,
            AttemptKind::Latest => {
                self.ordinary -= 1;
                self.latest -= 1;
            }
            AttemptKind::Event(_) => {
                self.ordinary -= 1;
                self.events -= 1;
            }
        }
    }

    fn latest_available(&self) -> bool {
        self.ordinary > 0 && self.latest > 0
    }

    fn due(&self, latest: Option<Instant>) -> Option<Instant> {
        [
            (self.replies > 0).then_some(self.reply_due).flatten(),
            (self.ordinary > 0 && self.events > 0)
                .then_some(self.event_due)
                .flatten(),
            self.latest_available().then_some(latest).flatten(),
        ]
        .into_iter()
        .flatten()
        .min()
    }
}

struct Worker {
    app_id: i32,
    app_instance_id: NonZeroU64,
    plugin: AppInstance,
    prom: Arc<NorthwardAppMetricHandles>,
    policy: QueuePolicy,
    retirement: Arc<ParkingLotMutex<DeliveryDrain>>,
    receiver: InstrumentedReceiver<QueuedEvent>,
    /// Independent bounded receiver for already admitted replies.
    reply_receiver: InstrumentedReceiver<QueuedEvent>,
    data_tx: InstrumentedSender<QueuedEvent>,
    reply_tx: InstrumentedSender<QueuedEvent>,
    buffer: BufferQueue,
    buffer_observer: QueueObserver,
    manager: Option<Weak<NGNorthwardManager>>,
    sessions: WatchReceiver<ObservedSession>,
    token: CancellationToken,
}

/// Maximum snapshot fragments per worker turn, including repeat visits.
const REPAIR_CURSOR_BATCH_LIMIT: usize = 16;

impl Worker {
    async fn repair_deferred_devices(&self, window: &SendWindow) -> bool {
        let Some(manager) = self.manager.as_ref().and_then(Weak::upgrade) else {
            return false;
        };
        let (count, displaced) = {
            let slots = manager.southward_manager.runtime.slot_directory.load();
            let routes = manager.router.load_table();
            let Ok(mut ledger) = self.buffer.ledger.lock() else {
                return false;
            };
            let displaced = match self.buffer.contended.take() {
                Some(RepairRequest::Device(id, span)) if routes.permits(self.app_id, id) => {
                    let offsets = span.and_then(|hint| hint.current(&slots, id));
                    ledger.mark_repair_range(id, offsets);
                    true
                }
                Some(RepairRequest::Sweep) => {
                    ledger.request_sweep();
                    true
                }
                Some(RepairRequest::Device(..)) | None => false,
            };
            ledger.refill_repairs(slots.device_slot_count(), |index| {
                let id = slots.device_at(index)?.device_id;
                routes.permits(self.app_id, id).then_some(id)
            });
            (
                ledger.repair_count().min(REPAIR_CURSOR_BATCH_LIMIT),
                displaced,
            )
        };
        if count == 0 {
            return false;
        }
        let mut backpressured = false;
        let mut progressed = false;
        // A fresh offer that missed the ledger must be admitted even while an
        // earlier send owns the last ticket. Consume this wake once, under the
        // same per-turn bound and the ledger's normal slot and byte limits.
        // Without a new offer, only send capacity can drive further repairs.
        let mut available = if displaced {
            REPAIR_CURSOR_BATCH_LIMIT
        } else {
            window.latest.min(window.ordinary)
        };
        // Continue a progressing cursor in the same bounded turn. Do not add a
        // timer per 64 points or spin on a refused destination.
        for visit in 0..REPAIR_CURSOR_BATCH_LIMIT {
            // Taking a position advances the round-robin cursor.
            if available == 0 || (backpressured && visit >= count) {
                break;
            }
            let position = {
                let Ok(mut ledger) = self.buffer.ledger.lock() else {
                    break;
                };
                let Some(position) = ledger.next_repair() else {
                    break;
                };
                position
            };
            if position.retry_at.is_some_and(|due| Instant::now() < due) {
                backpressured = true;
                continue;
            }
            if position.lifecycle {
                let deferred = match manager
                    .retry_device_announcement(self.app_id, position.device_id)
                    .await
                {
                    Ok(true) => None,
                    Ok(false) => Some(SnapshotAdmission::Capacity),
                    Err(error) => {
                        warn!(app_id = self.app_id, %error, "Device announcement deferred");
                        Some(SnapshotAdmission::Deferred)
                    }
                };
                if let Some(outcome) = deferred {
                    // The subscription path can notify this worker itself.
                    // Keep the original cursor parked across that wakeup.
                    let Ok(mut ledger) = self.buffer.ledger.lock() else {
                        break;
                    };
                    ledger.finish_repair(position, None, outcome);
                    backpressured = true;
                    continue;
                }
            }
            let fragment = manager.southward_manager.snapshot_fragment(
                position.device_id,
                position.offset,
                position.limit,
            );
            let Ok(mut ledger) = self.buffer.ledger.lock() else {
                break;
            };
            if ledger.route_generation() != position.route {
                continue;
            }
            let (next, outcome) = if !manager.router.permits(self.app_id, position.device_id) {
                (None, SnapshotAdmission::Obsolete)
            } else if let Ok(Some(fragment)) = fragment {
                (
                    fragment.next,
                    fragment
                        .batch
                        .as_ref()
                        .map_or(SnapshotAdmission::Admitted, |batch| {
                            let outcome = manager.admit_snapshot(
                                self.app_id,
                                position.route,
                                batch,
                                &mut ledger,
                            );
                            if outcome == SnapshotAdmission::Admitted {
                                available -= 1;
                            }
                            outcome
                        }),
                )
            } else if fragment.is_err() {
                (None, SnapshotAdmission::Deferred)
            } else {
                (None, SnapshotAdmission::Obsolete)
            };
            ledger.finish_repair(position, next, outcome);
            let delayed = matches!(
                outcome,
                SnapshotAdmission::Deferred | SnapshotAdmission::Capacity
            );
            backpressured |= delayed;
            progressed |= !delayed;
        }
        // Do not delay a progressing device merely because a sibling waits.
        // Once only waiting jobs remain their own absolute deadlines apply.
        backpressured && !progressed
    }

    async fn run(mut self) {
        let mut tickets = JoinSet::new();
        let mut owners: HashMap<Id, AttemptOwner> = HashMap::new();
        let mut events: VecDeque<PendingEvent> = VecDeque::new();
        let mut devices = HashSet::new();
        let mut applied_session: Option<Option<SessionGeneration>> = None;
        let mut sync_due: Option<Instant> = None;
        let mut first_retiring = None;
        while !self.token.is_cancelled() {
            let current_session = self.sessions.borrow_and_update().active;
            if Some(current_session) != applied_session {
                for event in &mut events {
                    // A new session cannot release a native owner or silently
                    // redeliver an operation whose previous effect is unknown.
                    if matches!(event.state, EventState::Rejected | EventState::Pending(_)) {
                        event.state = EventState::Pending(Instant::now());
                    }
                }
                match self.buffer.ledger.lock() {
                    Ok(mut ledger) => ledger.set_session(current_session, Instant::now()),
                    Err(_) => {
                        error!(
                            app_id = self.app_id,
                            app_instance_id = self.app_instance_id.get(),
                            "Delivery ledger poisoned"
                        );
                        break;
                    }
                }
                applied_session = Some(current_session);
            }
            if self.buffer.sync_requested.swap(false, Ordering::AcqRel)
                || sync_due.is_some_and(|due| due <= Instant::now())
            {
                sync_due = None;
                if let Some(manager) = self.manager.as_ref().and_then(Weak::upgrade) {
                    match manager.reconcile_sink(self.app_id).await {
                        Ok(false) => {}
                        outcome => {
                            if let Err(error) = outcome {
                                warn!(app_id = self.app_id, %error, "Device synchronization deferred");
                            }
                            sync_due = Some(
                                Instant::now()
                                    + Duration::from_millis(self.policy.delivery_retry_ms),
                            );
                        }
                    }
                }
            }
            if self.token.is_cancelled() {
                break;
            }
            let mut repair_backpressured = false;
            let mut window = SendWindow::remaining(self.policy, &owners);
            if current_session.is_some() {
                if let Err(error) = AppActor::flush_buffer(
                    &self.buffer,
                    &self.data_tx,
                    &self.reply_tx,
                    self.policy,
                    self.app_id,
                    &self.prom,
                    &self.buffer_observer,
                ) {
                    error!(app_id = self.app_id, %error, "Event buffer flush failed");
                }
                loop {
                    let replay = match self.buffer.ledger.lock() {
                        Ok(mut ledger) => ledger.next_replay_event(),
                        Err(_) => Err(poisoned()),
                    };
                    match replay {
                        Ok(Some(data)) => events.push_front(PendingEvent::new(data)),
                        Ok(None) => break,
                        Err(error) => {
                            error!(app_id = self.app_id, %error, "Lifecycle replay admission failed");
                            break;
                        }
                    }
                }
                repair_backpressured = self.repair_deferred_devices(&window).await;
                if self.token.is_cancelled() {
                    break;
                }
                devices.clear();
                self.schedule_events(
                    &mut events,
                    &mut tickets,
                    &mut owners,
                    &mut window,
                    &mut devices,
                );
                while window.latest_available() {
                    let request = match self.buffer.ledger.lock() {
                        Ok(mut ledger) => ledger.next_attempt(Instant::now()),
                        Err(_) => {
                            error!(app_id = self.app_id, "Delivery ledger poisoned");
                            None
                        }
                    };
                    let Some(request) = request else { break };
                    #[cfg(ng_measurement)]
                    let observed = Selected::from_request(&request);
                    spawn_attempt(
                        &mut tickets,
                        &mut owners,
                        self.plugin.clone(),
                        request,
                        AttemptKind::Latest,
                        self.submission(None),
                    );
                    #[cfg(ng_measurement)]
                    if let Some(observed) = observed {
                        let (limit, available) = self.data_tx.mailbox_slots();
                        Activity {
                            active: owners.len(),
                            ordinary: events.len(),
                            mailbox: limit.saturating_sub(available),
                        }
                        .submitted(self.app_id, observed);
                    }
                    window.take(AttemptKind::Latest);
                }
            }
            let next_deadline = if current_session.is_some() {
                let (ledger_due, more_repairs) = match self.buffer.ledger.lock() {
                    Ok(ledger) => (ledger.next_retry_deadline(), ledger.has_repair_devices()),
                    Err(_) => (None, false),
                };
                let repair_due = if more_repairs && window.latest_available() {
                    if repair_backpressured {
                        Some(Instant::now() + Duration::from_millis(self.policy.delivery_retry_ms))
                    } else {
                        Some(Instant::now())
                    }
                } else {
                    None
                };
                [window.due(ledger_due), repair_due]
                    .into_iter()
                    .flatten()
                    .min()
            } else {
                None
            };
            let timer = async {
                match next_deadline.into_iter().chain(sync_due).min() {
                    Some(deadline) => sleep_until(TimeInstant::from_std(deadline)).await,
                    None => future::pending::<()>().await,
                }
            };
            tokio::select! {
                _ = self.token.cancelled() => break,
                result = self.sessions.changed() => if result.is_err() { break; },
                _ = self.buffer.notify.notified() => {},
                _ = timer => {},
                incoming = self.receiver.recv() => match incoming {
                    Some(data) => {
                        match self.buffer.ledger.lock().map_err(|_| poisoned()).and_then(|mut ledger| ledger.receive_queued(data)) {
                            Ok(Some(data)) => events.push_back(PendingEvent::new(data)),
                            Ok(None) => {}
                            Err(error) => { error!(app_id = self.app_id, %error, "Event reservation transfer failed"); break; }
                        }
                    },
                    None => break,
                },
                incoming = self.reply_receiver.recv() => match incoming {
                    Some(data) => {
                        match self.buffer.ledger.lock().map_err(|_| poisoned()).and_then(|mut ledger| ledger.receive_queued(data)) {
                            Ok(Some(data)) => events.push_back(PendingEvent::new(data)),
                            Ok(None) => {}
                            Err(error) => { error!(app_id = self.app_id, %error, "Event reservation transfer failed"); break; }
                        }
                    },
                    None => break,
                },
                completed = tickets.join_next_with_id(), if !tickets.is_empty() => {
                    let mut ready = completed;
                    while let Some(result) = ready {
                        // Both branches can become ready on the same poll. Include a receipt
                        // that crossed the cutoff in the original set before removing its owner.
                        if self.token.is_cancelled() {
                            first_retiring = Some(result);
                            break;
                        }
                        self.joined(result, &mut owners, &mut events, false);
                        if !matches!(self.sessions.has_changed(), Ok(false)) {
                            break;
                        }
                        ready = tickets.try_join_next_with_id();
                    }
                }
            }
        }
        self.receiver.close();
        self.reply_receiver.close();
        // Until join proves a host veto, every outstanding selection is a potential issue.
        self.retirement.lock().captured = owners.len() as u64;
        if let Some(result) = first_retiring {
            self.joined(result, &mut owners, &mut events, true);
        }
        while let Some(completed) = tickets.join_next_with_id().await {
            self.joined(completed, &mut owners, &mut events, true);
        }
        // Admission observes cancellation before enqueueing, so draining the
        // bounded receiver also retires its queue-depth observations.
        while self.receiver.recv().await.is_some() {}
        while self.reply_receiver.recv().await.is_some() {}
        match self.buffer.queue.lock() {
            Ok(mut queue) => {
                for _ in queue.drain(..) {
                    self.buffer_observer.dec();
                }
            }
            Err(_) => error!(
                app_id = self.app_id,
                "Event buffer poisoned during shutdown"
            ),
        }
        match self.buffer.ledger.lock() {
            Ok(mut ledger) => ledger.clear(),
            Err(_) => error!(
                app_id = self.app_id,
                "Delivery ledger poisoned during shutdown"
            ),
        }
        info!(
            app_id = self.app_id,
            "App delivery worker joined all attempts"
        );
    }

    fn joined(
        &self,
        completed: Result<(Id, Result<DeliveryReceipt, DeliveryFailure>), JoinError>,
        owners: &mut HashMap<Id, AttemptOwner>,
        events: &mut VecDeque<PendingEvent>,
        draining: bool,
    ) {
        let (task_id, result) = match completed {
            Ok((task_id, result)) => (task_id, result),
            Err(error) => {
                warn!(%error, "Delivery worker exited without a transport receipt");
                (error.id(), Err(DeliveryError::OutcomeUnknown.into()))
            }
        };
        if let Some(owner) = owners.remove(&task_id) {
            #[cfg(ng_measurement)]
            if fanout_trace::enabled() && matches!(owner.kind, AttemptKind::Latest) {
                let (limit, available) = self.data_tx.mailbox_slots();
                Activity {
                    active: owners.len(),
                    ordinary: events.len(),
                    mailbox: limit.saturating_sub(available),
                }
                .completed(self.app_id, owner.id, result.as_ref().ok());
            }
            if draining {
                let mut drain = self.retirement.lock();
                match &result {
                    Ok(receipt) if receipt.delivery_id != owner.id => drain.unconfirmed += 1,
                    Ok(receipt) => match receipt.confirmation {
                        DeliveryConfirmation::BrokerAcknowledged => drain.broker_acknowledged += 1,
                        DeliveryConfirmation::TransportFlushed => drain.transport_flushed += 1,
                        DeliveryConfirmation::AppliedLocally => drain.applied_locally += 1,
                        DeliveryConfirmation::NotApplicable => drain.not_applicable += 1,
                    },
                    Err(failure) if failure.withdrawn_before_issue => {
                        // A single removed owner can retract just its own provisional claim.
                        // No confirmation, rejection or delivery credit is manufactured.
                        drain.captured -= 1;
                        info!(app_id = self.app_id, delivery_id = %owner.id, fencing = ?owner.fencing,
                            "Host withdrew delivery before plugin submission");
                    }
                    Err(failure) if failure.error.is_rejected() => drain.rejected += 1,
                    Err(_) => drain.unconfirmed += 1,
                }
            }
            self.complete(owner, result, events);
        }
    }

    /// Every attempt observes shutdown at issue. Only snapshots and connect
    /// announcements also need a live route and the original source identity.
    fn submission(&self, event: Option<&Arc<NorthwardData>>) -> Submission {
        match (&self.manager, event) {
            (Some(manager), None) => Submission::Latest {
                app_id: self.app_id,
                manager: manager.clone(),
            },
            (Some(manager), Some(data))
                if matches!(data.as_ref(), NorthwardData::DeviceConnected(_)) =>
            {
                Submission::Connect {
                    app_id: self.app_id,
                    manager: manager.clone(),
                    image: Arc::clone(data),
                }
            }
            _ => Submission::Active(self.token.clone()),
        }
    }

    fn schedule_events(
        &self,
        events: &mut VecDeque<PendingEvent>,
        tickets: &mut JoinSet<Result<DeliveryReceipt, DeliveryFailure>>,
        owners: &mut HashMap<Id, AttemptOwner>,
        window: &mut SendWindow,
        seen_devices: &mut HashSet<i32>,
    ) {
        let Some(fencing) = (match self.buffer.ledger.lock() {
            Ok(mut ledger) => {
                // An already submitted ticket retains its own barrier until
                // completion. Disconnects remain deliverable after revocation.
                events.retain(|event| {
                    if matches!(event.state, EventState::Submitted(..))
                        || !matches!(event.data.as_ref(), NorthwardData::DeviceConnected(_))
                    {
                        return true;
                    }
                    if ledger.owns_connection(&event.data)
                        && self.manager.as_ref().is_none_or(|manager| {
                            manager.upgrade().is_some_and(|current| {
                                current.router.permits(self.app_id, event.data.device_id())
                            })
                        })
                    {
                        return true;
                    }
                    if let Err(error) = ledger.retire_connection(&event.data) {
                        error!(%error,"Retired connection reservation release failed");
                        return true;
                    }
                    false
                });
                ledger.current_fencing()
            }
            Err(_) => {
                error!(
                    app_id = self.app_id,
                    app_instance_id = self.app_instance_id.get(),
                    "Delivery ledger poisoned"
                );
                return;
            }
        }) else {
            return;
        };
        let now = Instant::now();
        // A blocked or submitted head still owns its device position. Only
        // an eligible head can contribute a timer, never an expired suffix.
        for event in events {
            let reply = event.data.is_reply();
            if reply {
                if window.replies == 0 {
                    continue;
                }
            } else if window.ordinary == 0
                || window.events == 0
                || !seen_devices.insert(event.data.device_id())
            {
                continue;
            }
            let EventState::Pending(due) = event.state else {
                continue;
            };
            if due > now {
                let at = if reply {
                    &mut window.reply_due
                } else {
                    &mut window.event_due
                };
                *at = Some(at.map_or(due, |previous| previous.min(due)));
                continue;
            }
            let request = DeliveryRequest {
                delivery_id: Uuid::new_v4(),
                data: Arc::clone(&event.data).into(),
                deadline: now + Duration::from_millis(self.policy.delivery_timeout_ms),
                max_payload_bytes: self.policy.delivery_max_payload_bytes as usize,
                fencing,
            };
            event.state = EventState::Submitted(request.delivery_id, fencing);
            let kind = if reply {
                AttemptKind::Reply(event.id)
            } else {
                AttemptKind::Event(event.id)
            };
            let submission = self.submission(Some(&event.data));
            spawn_attempt(
                tickets,
                owners,
                self.plugin.clone(),
                request,
                kind,
                submission,
            );
            window.take(kind);
        }
    }

    fn complete(
        &self,
        owner: AttemptOwner,
        result: Result<DeliveryReceipt, DeliveryFailure>,
        events: &mut VecDeque<PendingEvent>,
    ) {
        let completed_at = Instant::now();
        let outcome = match owner.kind {
            AttemptKind::Latest => match self.buffer.ledger.lock() {
                Ok(mut ledger) => ledger.complete(owner.id, owner.fencing, &result, completed_at),
                Err(_) => {
                    error!(
                        app_id = self.app_id,
                        app_instance_id = self.app_instance_id.get(),
                        "Delivery ledger poisoned"
                    );
                    return;
                }
            },
            AttemptKind::Event(event_id) | AttemptKind::Reply(event_id) => {
                let Some(index) = events.iter().position(|event| {
                    event.id == event_id
                        && event.state == EventState::Submitted(owner.id, owner.fencing)
                }) else {
                    return;
                };
                let stale_lifecycle = events.get(index).is_some_and(|event| {
                    is_lifecycle(&event.data)
                        && match self.buffer.ledger.lock() {
                            Ok(ledger) => ledger.current_fencing() != Some(owner.fencing),
                            Err(_) => true,
                        }
                });
                if stale_lifecycle {
                    if let Some(event) = events.get_mut(index) {
                        event.state = if matches!(&result,Err(failure) if failure.error==DeliveryError::OutcomeUnknown)
                        {
                            EventState::Unconfirmed
                        } else {
                            EventState::Pending(completed_at)
                        };
                    }
                    return;
                }
                let mismatch;
                let checked = match &result {
                    Ok(receipt) if receipt.delivery_id != owner.id => {
                        mismatch = Err(DeliveryError::ConfigurationRejected(
                            "event delivery receipt identity mismatch".into(),
                        )
                        .into());
                        &mismatch
                    }
                    other => other,
                };
                match checked {
                    Ok(receipt) => {
                        if let Some(event) = events.remove(index) {
                            match self.buffer.ledger.lock() {
                                Ok(mut ledger) => {
                                    if let Err(error) = ledger.release_event(&event.data, true) {
                                        error!(%error, "Event reservation release failed");
                                    }
                                    ledger.record_completion(receipt.confirmation, completed_at);
                                }
                                Err(_) => error!("Delivery ledger poisoned"),
                            }
                        }
                        if receipt.confirmation == DeliveryConfirmation::NotApplicable {
                            CompletionOutcome::NotApplicable
                        } else {
                            CompletionOutcome::Confirmed
                        }
                    }
                    Err(error) => {
                        if let Some(event) = events.get_mut(index) {
                            event.state = match &error.error {
                                DeliveryError::OutcomeUnknown => EventState::Unconfirmed,
                                failure if failure.is_rejected() => EventState::Rejected,
                                _ => EventState::Pending(
                                    completed_at
                                        + Duration::from_millis(self.policy.delivery_retry_ms),
                                ),
                            };
                        }
                        if error.error.blocks_retry() {
                            CompletionOutcome::Blocked
                        } else {
                            CompletionOutcome::Retry
                        }
                    }
                }
            }
        };
        match outcome {
            CompletionOutcome::Confirmed => {
                let elapsed = completed_at.saturating_duration_since(owner.started);
                debug!(
                    app_id = self.app_id,
                    app_instance_id = owner.fencing.app_instance_id,
                    sink_session_generation = owner.fencing.sink_session_generation.get(),
                    route_generation = owner.fencing.route_generation.get(),
                    repair_generation = owner.fencing.repair_generation.get(),
                    delivery_id = %owner.id,
                    "Northward delivery confirmed"
                );
                self.prom.record_uplink_success(
                    elapsed.as_nanos().min(u64::MAX as u128) as u64,
                    elapsed.as_secs_f64(),
                );
            }
            CompletionOutcome::Split => {
                debug!(app_id = self.app_id, delivery_id = %owner.id, "Rescheduled unsent points in smaller batches");
            }
            CompletionOutcome::Retry | CompletionOutcome::Blocked => {
                self.prom.record_uplink_fail(
                    completed_at
                        .saturating_duration_since(owner.started)
                        .as_secs_f64(),
                );
                warn!(
                    app_id = self.app_id,
                    app_instance_id = owner.fencing.app_instance_id,
                    delivery_id = %owner.id,
                    ?outcome,
                    ?result,
                    "Delivery remains unconfirmed"
                );
            }
            CompletionOutcome::NotApplicable | CompletionOutcome::Obsolete => {}
        }
    }
}

/// Final synchronous host decision. No route, directory or ledger lock
/// crosses encoding, the transport call or the wait for its receipt.
enum Submission {
    Active(CancellationToken),
    Latest {
        app_id: i32,
        manager: Weak<NGNorthwardManager>,
    },
    Connect {
        app_id: i32,
        manager: Weak<NGNorthwardManager>,
        image: Arc<NorthwardData>,
    },
}

impl Submission {
    /// None means a short-lived conflict, never admission. No borrowed guard
    /// survives this call or the wait before the next full validation.
    fn check(&self, id: Uuid, fencing: DeliveryFencing) -> Option<bool> {
        let (app_id, manager, connection) = match self {
            Self::Active(token) => return Some(!token.is_cancelled()),
            Self::Latest { app_id, manager } => (*app_id, manager, None),
            Self::Connect {
                app_id,
                manager,
                image,
            } => (*app_id, manager, Some(image)),
        };
        let Some(manager) = manager.upgrade() else {
            return Some(false);
        };
        let actor = match manager.app_actors.try_get(&app_id) {
            TryResult::Present(actor) => Arc::clone(actor.value()),
            TryResult::Locked => return None,
            TryResult::Absent => return Some(false),
        };
        if actor.app_instance_id.get() != fencing.app_instance_id
            || actor.shutdown_token.is_cancelled()
            || !actor.conn_state.is_active(fencing.sink_session_generation)
        {
            return Some(false);
        }
        let mut ledger = match actor.buffer_queue.ledger.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return None,
            Err(TryLockError::Poisoned(_)) => return Some(false),
        };
        if let Some(connection) = connection {
            if ledger.current_fencing() != Some(fencing) || !ledger.owns_connection(connection) {
                return Some(false);
            }
            let device_id = connection.device_id();
            if let Some(allowed) =
                manager
                    .router
                    .try_admit(app_id, device_id, fencing.route_generation, || {
                        !actor.shutdown_token.is_cancelled()
                            && actor.conn_state.is_active(fencing.sink_session_generation)
                    })
            {
                return Some(allowed);
            }
            let table = manager.router.load_table();
            return (table.app_route_generation(app_id) != fencing.route_generation
                || !table.permits(app_id, device_id))
            .then_some(false);
        }
        let Some(selected) = ledger.pending_selection(id, fencing) else {
            return Some(false);
        };
        let first = &selected.context;
        let device_id = first.device_id;
        let result = manager
            .router
            .try_admit(app_id, device_id, fencing.route_generation, || {
                manager
                    .southward_manager
                    .runtime
                    .slot_directory
                    .try_at_publication(|root| {
                        let Some(device) = root.resolve_device(first.device_key) else {
                            return Some(false);
                        };
                        let Some(store) = root.channel_store(device.channel_id) else {
                            return Some(false);
                        };
                        let active = store.connected_source.load();
                        Some(
                            device.device_id == device_id
                                && ledger.is_announced(
                                    device_id,
                                    device.key,
                                    active.as_deref().copied(),
                                )
                                && store.try_admit_points(root, &selected.entries)?
                                && !actor.shutdown_token.is_cancelled()
                                && actor.conn_state.is_active(fencing.sink_session_generation),
                        )
                    })
                    .flatten()
            });
        let Some(allowed) = result else {
            // The snapshot may distinguish a retired route from a busy
            // publication lock. Only try_admit itself may authorize the send.
            let table = manager.router.load_table();
            if table.app_route_generation(app_id) != fencing.route_generation
                || !table.permits(app_id, device_id)
            {
                return Some(false);
            }
            return None;
        };
        let allowed = allowed?;
        if !allowed && manager.router.permits(app_id, device_id) {
            ledger.mark_repair_device(device_id);
        }
        Some(allowed)
    }

    /// A contended final check retains the original selection, its byte credit,
    /// and the in-flight slot. It never schedules a second ledger selection.
    async fn permits(&self, id: Uuid, fencing: DeliveryFencing, deadline: Instant) -> bool {
        let mut wait = Duration::from_millis(1);
        loop {
            if Instant::now() >= deadline {
                return false;
            }
            if let Some(verdict) = self.check(id, fencing) {
                return verdict;
            }
            sleep_until(TimeInstant::from_std((Instant::now() + wait).min(deadline))).await;
            wait = (wait * 2).min(Duration::from_millis(8));
        }
    }
}

fn spawn_attempt(
    tickets: &mut JoinSet<Result<DeliveryReceipt, DeliveryFailure>>,
    owners: &mut HashMap<Id, AttemptOwner>,
    plugin: AppInstance,
    request: DeliveryRequest,
    kind: AttemptKind,
    submission: Submission,
) {
    let owner = AttemptOwner {
        id: request.delivery_id,
        fencing: request.fencing,
        kind,
        started: Instant::now(),
    };
    let task = tickets.spawn(await_delivery(plugin, request, submission));
    owners.insert(task.id(), owner);
}

async fn await_delivery(
    plugin: AppInstance,
    request: DeliveryRequest,
    submission: Submission,
) -> Result<DeliveryReceipt, DeliveryFailure> {
    // The destination owns the request deadline. An expired caller-side timer cannot
    // retire a submitted native operation or release its slot before its actual receipt.
    if Instant::now() >= request.deadline {
        return Err(DeliveryError::TimedOut.into());
    }
    let id = request.delivery_id;
    let fencing = request.fencing;
    let deadline = request.deadline;
    // Keep this decision on the same future as the encoded payload. A native status
    // alone cannot distinguish a veto from cancellation after the plugin took ownership.
    let mut vetoed = false;
    let permits = async {
        let allowed = submission.permits(id, fencing, deadline).await;
        vetoed = !allowed;
        allowed
    };
    match plugin.backend() {
        ComponentBackend::Native(instance) => {
            let result = instance.deliver(request, permits).await;
            result.map_err(|mut failure| {
                failure.withdrawn_before_issue =
                    vetoed && failure.error == DeliveryError::Cancelled;
                failure
            })
        }
        ComponentBackend::Fixture(instance) => {
            let allowed = permits.await;
            if Instant::now() >= deadline {
                return Err(DeliveryError::TimedOut.into());
            }
            if !allowed {
                let mut failure = DeliveryFailure::from(DeliveryError::Cancelled);
                failure.withdrawn_before_issue = true;
                return Err(failure);
            }
            let ticket = instance
                .submit_delivery(request)
                .await
                .map_err(classify_admission)?;
            if ticket.delivery_id != id {
                return Err(DeliveryError::ConfigurationRejected(
                    "admission returned a different delivery identity".into(),
                )
                .into());
            }
            let receipt = ticket.wait().await?;
            if receipt.delivery_id != id {
                return Err(DeliveryError::ConfigurationRejected(
                    "receipt returned a different delivery identity".into(),
                )
                .into());
            }
            Ok(receipt)
        }
    }
}

fn classify_admission(error: NorthwardError) -> DeliveryFailure {
    match error {
        NorthwardError::DeliveryOutcomeUnknown => DeliveryError::OutcomeUnknown.into(),
        NorthwardError::DeliveryCancelled => DeliveryError::Cancelled.into(),
        NorthwardError::UnsentPayloadTooLarge => DeliveryError::UnsentPayloadTooLarge.into(),
        NorthwardError::MemoryAdmission { kind } => {
            DeliveryError::ReceivingCapacity { kind }.into()
        }
        NorthwardError::ReceivedGatewayError(message) => {
            let receiving = message.retained().clone();
            let error = match receiving.format(format_args!("Gateway error: {message}")) {
                Ok(text) => DeliveryError::Transient(text),
                Err(error) => DeliveryError::ReceivingCapacity { kind: error.kind() },
            };
            DeliveryFailure::received_linked(error, receiving)
        }
        NorthwardError::NotConnected => DeliveryError::Disconnected.into(),
        NorthwardError::ConfigurationError { .. }
        | NorthwardError::OperationNotSupported { .. }
        | NorthwardError::AuthenticationFailed { .. } => {
            DeliveryError::ConfigurationRejected(error.to_string()).into()
        }
        NorthwardError::SerializationError { .. }
        | NorthwardError::InvalidMessageFormat { .. }
        | NorthwardError::ValidationFailed { .. } => {
            DeliveryError::PayloadRejected(error.to_string()).into()
        }
        _ => DeliveryError::Transient(error.to_string()).into(),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/northward/actor/tests/mod.rs"]
mod tests;
