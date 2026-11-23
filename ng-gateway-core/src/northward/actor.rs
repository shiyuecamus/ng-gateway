//! Per-app event ordering and latest-state delivery with independently polled receipts.

use super::{
    bus::{NorthwardEventSubmission, NorthwardEventsBus},
    latest_delivery::{
        is_lifecycle, CompletionOutcome, DeliveryFailure, EventQueueRefusal, LatestDelivery,
    },
    observer::ConnectionStateCell,
};
use crate::southward::snapshot_cache::{SnapshotDispatch, SnapshotScope};
use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use ng_gateway_common::metrics::{
    channel::{bounded, InstrumentedReceiver, InstrumentedSender, QueueObserver},
    northward::NorthwardAppMetricHandles,
    queue::DropReason,
    NGMetricsHub,
};
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::{
    core::metrics::{AppActorState, NorthwardAppMetricsSnapshot},
    domain::resource_quota::{
        northward_app_queue::{
            AppQueueDeliveryPolicy, AppQueueMailboxUsage, NorthwardAppQueueSnapshot,
        },
        QuotaAmount, QuotaPolicyWitness,
    },
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use ng_gateway_sdk::{
    delivery::{DeliveryConfirmation, DeliveryError, DeliveryReceipt, DeliveryRequest},
    error::NorthwardError,
    northward::{
        model::{
            ClientRpcResponse, QueuePolicy, WritePointError, WritePointResponse,
            WritePointResponseTarget,
        },
        types::DropPolicy,
        NorthwardData, NorthwardEvent, NorthwardIngress, Plugin, PluginConfig,
    },
    supervision::state::{ConnectionState, Phase},
};
use std::{
    alloc::Layout,
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{
        mpsc::{
            self,
            error::{SendTimeoutError, TrySendError},
        },
        watch, Mutex as AsyncMutex, Notify,
    },
    task::{Id, JoinSet},
    time::{interval, timeout, timeout_at, MissedTickBehavior},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn, Instrument, Span};
use uuid::Uuid;

pub(crate) type BufferQueue = Arc<BufferedEvents>;

/// The disconnected event queue shares its byte reservations with the delivery ledger.
pub(crate) struct BufferedEvents {
    queue: Mutex<VecDeque<(Arc<NorthwardData>, Instant)>>,
    ledger: Arc<Mutex<LatestDelivery>>,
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

/// Per-app transport queues and metrics shared with the supervision observer.
pub struct AppIo {
    pub prom: Arc<NorthwardAppMetricHandles>,
    pub data_tx: InstrumentedSender<Arc<NorthwardData>>,
    pub data_rx: InstrumentedReceiver<Arc<NorthwardData>>,
    /// Independent reply mailbox; ordinary backlog cannot consume it.
    pub reply_tx: InstrumentedSender<Arc<NorthwardData>>,
    /// Sole worker receiver for the dedicated reply mailbox.
    pub reply_rx: InstrumentedReceiver<Arc<NorthwardData>>,
    pub(crate) buffer_queue: BufferQueue,
    pub buffer_observer: QueueObserver,
    pub(crate) conn_state: ConnectionStateCell,
}

impl AppIo {
    pub(crate) fn new(
        metrics_hub: &NGMetricsHub,
        app_id: i32,
        plugin_id: i32,
        queue_policy: QueuePolicy,
    ) -> NGResult<Self> {
        queue_policy
            .validate()
            .map_err(|error| NGError::Error(error.to_string()))?;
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
            prom,
            data_tx,
            data_rx,
            reply_tx,
            reply_rx,
            buffer_observer,
            buffer_queue: Arc::new(BufferedEvents {
                queue: Mutex::new(VecDeque::new()),
                ledger: Arc::new(Mutex::new(LatestDelivery::new(queue_policy))),
                notify: Arc::new(Notify::new()),
            }),
            conn_state: Arc::new(ArcSwap::from_pointee(ConnectionState::now(
                Phase::Disconnected,
                0,
            ))),
        })
    }
}

/// A single app owns all submission and receipt tasks until shutdown joins them.
pub struct AppActor {
    /// Existing host allocation domain for real reply receiving and rejection ownership.
    original: ByteBudget,
    host_runtime: tokio::runtime::Handle,
    app_id: i32,
    app_name: String,
    plugin_id: i32,
    configuration_revision: u64,
    quota_owner_id: Uuid,
    capabilities: &'static [ng_gateway_sdk::capability::Definition],
    span: Span,
    plugin: ng_gateway_runtime::allocation::Shared<dyn Plugin>,
    conn_state: ConnectionStateCell,
    config: Arc<dyn PluginConfig>,
    queue_policy: QueuePolicy,
    data_tx: InstrumentedSender<Arc<NorthwardData>>,
    data_rx: Mutex<Option<InstrumentedReceiver<Arc<NorthwardData>>>>,
    /// Reply admission cannot queue behind ordinary work.
    reply_tx: InstrumentedSender<Arc<NorthwardData>>,
    /// Start transfers this exact receiver to the worker; shutdown drains it.
    reply_rx: Mutex<Option<InstrumentedReceiver<Arc<NorthwardData>>>>,
    events_rx: Mutex<Option<mpsc::Receiver<NorthwardIngress>>>,
    shutdown_token: CancellationToken,
    state: Arc<AtomicU8>,
    shutdown_failure: Mutex<Option<String>>,
    prom: Arc<NorthwardAppMetricHandles>,
    buffer_queue: BufferQueue,
    buffer_observer: QueueObserver,
    tasks: AsyncMutex<JoinSet<()>>,
    lifecycle: AsyncMutex<()>,
    created_at: DateTime<Utc>,
    created_at_monotonic: Instant,
}

/// Construction inputs supplied by the northward topology owner.
pub struct AppActorParams {
    /// The topology owner supplies its existing process domain, never a fresh quota.
    pub original: ByteBudget,
    pub host_runtime: tokio::runtime::Handle,
    pub app_id: i32,
    pub app_name: String,
    pub plugin_id: i32,
    /// Exact validated configuration used to construct this installed instance.
    pub configuration_revision: u64,
    /// Immutable registry from the factory that created this exact plugin.
    pub capabilities: &'static [ng_gateway_sdk::capability::Definition],
    pub plugin: ng_gateway_runtime::allocation::Shared<dyn Plugin>,
    pub events_rx: mpsc::Receiver<NorthwardIngress>,
    pub config: Arc<dyn PluginConfig>,
    pub queue_policy: QueuePolicy,
    pub shutdown_token: CancellationToken,
    pub io: AppIo,
}

impl AppActor {
    pub fn new(params: AppActorParams) -> NGResult<Self> {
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
        Ok(Self {
            original: params.original,
            host_runtime: params.host_runtime,
            app_id: params.app_id,
            app_name: params.app_name,
            plugin_id: params.plugin_id,
            configuration_revision: params.configuration_revision,
            quota_owner_id: Uuid::new_v4(),
            capabilities: params.capabilities,
            span: tracing::info_span!(
                "northward-app",
                app_id = params.app_id,
                plugin_id = params.plugin_id
            ),
            plugin: params.plugin,
            conn_state: params.io.conn_state,
            config: params.config,
            queue_policy: params.queue_policy,
            data_tx: params.io.data_tx,
            data_rx: Mutex::new(Some(params.io.data_rx)),
            reply_tx: params.io.reply_tx,
            reply_rx: Mutex::new(Some(params.io.reply_rx)),
            events_rx: Mutex::new(Some(params.events_rx)),
            shutdown_token: params.shutdown_token,
            state: Arc::new(AtomicU8::new(AppActorState::Uninitialized as u8)),
            shutdown_failure: Mutex::new(None),
            prom: params.io.prom,
            buffer_queue: params.io.buffer_queue,
            buffer_observer: params.io.buffer_observer,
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
        let mailbox = |sender: &InstrumentedSender<Arc<NorthwardData>>| {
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
            connected: self.conn_state.load().phase == Phase::Connected,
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
            progress: ledger.quota_progress(now),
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
    pub fn get_config(&self) -> Arc<dyn PluginConfig> {
        Arc::clone(&self.config)
    }
    pub fn update_config(&mut self, new_config: Arc<dyn PluginConfig>) {
        self.config = new_config;
        // Topology configuration changes normally replace the actor. An explicit
        // local repair also permits blocked latest values to be attempted again.
        match self.buffer_queue.ledger.lock() {
            Ok(mut ledger) => {
                if let Err(error) = ledger.repair_configuration(Instant::now()) {
                    error!(app_id = self.app_id, %error, "Delivery configuration repair failed");
                }
            }
            Err(_) => error!(
                app_id = self.app_id,
                "Cannot repair poisoned delivery ledger"
            ),
        }
        self.buffer_queue.notify.notify_one();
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
                            let event = match NorthwardEvent::try_from(submission) {
                                Ok(event) => event,
                                Err(error) => {
                                    error!(app_id, %error, "Northward rejected event ownership was lost");
                                    break;
                                }
                            };
                            let Some(actor) = source.upgrade() else { break; };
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

    /// Atomic latest replacement; successful admission is not destination confirmation.
    pub(crate) async fn send_snapshot(&self, dispatch: SnapshotDispatch) -> NGResult<bool> {
        self.ensure_running()?;
        let accepted = {
            let mut ledger = self.buffer_queue.ledger.lock().map_err(|_| poisoned())?;
            self.ensure_running()?;
            ledger.admit(dispatch, Instant::now())?
        };
        if accepted {
            self.buffer_queue.notify.notify_one();
        }
        Ok(accepted)
    }

    pub(crate) fn retain_snapshot_devices(&self, devices: &HashSet<i32>) -> NGResult<()> {
        self.buffer_queue
            .ledger
            .lock()
            .map_err(|_| poisoned())?
            .retain_devices(devices);
        self.buffer_queue.notify.notify_one();
        Ok(())
    }

    pub(crate) fn retain_snapshot_points(
        &self,
        device_id: i32,
        points: &HashSet<(SnapshotScope, i32)>,
    ) -> NGResult<()> {
        self.buffer_queue
            .ledger
            .lock()
            .map_err(|_| poisoned())?
            .retain_points(device_id, points);
        self.buffer_queue.notify.notify_one();
        Ok(())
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

    /// Admit an independent RPC/lifecycle/alarm event without coalescing its meaning.
    pub async fn send_data(&self, data: Arc<NorthwardData>) -> NGResult<bool> {
        let receiving = match data.as_ref() {
            NorthwardData::WritePointResponse(response) => {
                if !response.is_admitted_by(&self.original) {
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
            let connected = self.conn_state.load().is_connected();
            if !connected && !self.queue_policy.buffer_enabled {
                self.prom.record_uplink_dropped();
                return Ok(false);
            }
            if !self
                .buffer_queue
                .ledger
                .lock()
                .map_err(|_| poisoned())?
                .reserve_event(&data)?
            {
                self.prom.record_uplink_dropped();
                return Ok(false);
            }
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
                } else if queue.iter().filter(|(queued, _)| queued.is_reply() == reply).count() >= capacity {
                    self.buffer_observer.dropped(DropReason::BufferFull);
                    reservation.refusal = Some(EventQueueRefusal::DisconnectedBufferFull);
                    Ok(false)
                } else {
                    queue.push_back((Arc::clone(&data), Instant::now()));
                    self.buffer_observer.inc();
                    Ok(true)
                }
            } else {
                let sender = if reply { &self.reply_tx } else { &self.data_tx };
                match self.queue_policy.drop_policy {
                    DropPolicy::Discard => match sender.try_send(Arc::clone(&data)) {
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
                        result = sender.send_timeout(Arc::clone(&data), Duration::from_millis(self.queue_policy.block_duration)) => match result {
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
        data_tx: &InstrumentedSender<Arc<NorthwardData>>,
        reply_tx: &InstrumentedSender<Arc<NorthwardData>>,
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
            let Some((data, received)) = queue.pop_front() else {
                break;
            };
            observer.dec();
            if !is_lifecycle(&data)
                && policy.buffer_expire_ms > 0
                && received.elapsed() > Duration::from_millis(policy.buffer_expire_ms)
            {
                buffer_queue
                    .ledger
                    .lock()
                    .map_err(|_| poisoned())?
                    .release_event(&data, false)?;
                observer.dropped(DropReason::Expired);
                prom.record_uplink_dropped();
                continue;
            }
            let reply = data.is_reply();
            let blocked = if reply {
                &mut reply_blocked
            } else {
                &mut ordinary_blocked
            };
            if *blocked {
                queue.push_back((data, received));
                observer.inc();
                continue;
            }
            let sender = if reply { reply_tx } else { data_tx };
            match sender.try_send(data) {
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

    /// Static definitions from the installed plugin's factory.
    pub(crate) fn capabilities(&self) -> &'static [ng_gateway_sdk::capability::Definition] {
        self.capabilities
    }

    /// Forward only the host-admitted observation; no raw JSON object crosses this boundary.
    pub(crate) async fn invoke_capability(
        &self,
        capability_id: &str,
        request: bytes::Bytes,
        context: ng_gateway_sdk::capability::Context,
    ) -> ng_gateway_sdk::error::NorthwardResult<ng_gateway_sdk::capability::Reply> {
        self.plugin
            .invoke_capability(capability_id, request, context)
            .await
    }

    pub async fn wait_for_connected(&self, timeout_ms: u64) -> NGResult<()> {
        let mut receiver = self.plugin.subscribe_connection_state();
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
            plugin: self.plugin.clone(),
            prom: Arc::clone(&self.prom),
            policy: self.queue_policy,
            receiver,
            reply_receiver,
            data_tx: self.data_tx.clone(),
            reply_tx: self.reply_tx.clone(),
            buffer: Arc::clone(&self.buffer_queue),
            buffer_observer: self.buffer_observer.clone(),
            connection: self.plugin.subscribe_connection_state(),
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

    /// Cancel admission/receipt tasks, stop the native session, and join owned work.
    pub async fn stop(&self) -> NGResult<()> {
        let lifecycle_guard = self.lifecycle.lock().await;
        if self.state() == AppActorState::Stopped {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(self.queue_policy.delivery_timeout_ms);
        self.shutdown_token.cancel();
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
        match timeout_at(deadline, self.plugin.stop()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => failures.push(format!("plugin stop failed: {error}")),
            Err(error) => failures.push(format!("plugin stop timed out: {error}")),
        }
        let mut tasks = self.tasks.lock().await;
        if timeout_at(deadline, async {
            while let Some(result) = tasks.join_next().await {
                if let Err(error) = result {
                    failures.push(format!("app task failed during stop: {error}"));
                }
            }
        })
        .await
        .is_err()
        {
            failures.push("app task shutdown deadline expired".into());
            tasks.abort_all();
            // Keep any not-yet-joined handle in the quarantined owner; extending
            // a second timeout here would violate the absolute shutdown budget.
            while let Some(result) = tasks.try_join_next() {
                if let Err(error) = result {
                    debug!(app_id = self.app_id, %error, "App task aborted during stop");
                }
            }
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

    pub fn get_connection_state(&self) -> Arc<ConnectionState> {
        self.conn_state.load_full()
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
                let receiving = Shared::try_new(&self.original, || {
                    DataLease::from(ByteLease::new(self.original.clone()))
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

struct PendingEvent {
    id: Uuid,
    data: Arc<NorthwardData>,
    in_flight: Option<Uuid>,
    retry_at: Instant,
    blocked: bool,
}

impl PendingEvent {
    fn new(data: Arc<NorthwardData>) -> Self {
        Self {
            id: Uuid::new_v4(),
            data,
            in_flight: None,
            retry_at: Instant::now(),
            blocked: false,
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
    kind: AttemptKind,
    started: Instant,
}

struct Worker {
    app_id: i32,
    plugin: ng_gateway_runtime::allocation::Shared<dyn Plugin>,
    prom: Arc<NorthwardAppMetricHandles>,
    policy: QueuePolicy,
    receiver: InstrumentedReceiver<Arc<NorthwardData>>,
    /// Independent bounded receiver for already admitted replies.
    reply_receiver: InstrumentedReceiver<Arc<NorthwardData>>,
    data_tx: InstrumentedSender<Arc<NorthwardData>>,
    reply_tx: InstrumentedSender<Arc<NorthwardData>>,
    buffer: BufferQueue,
    buffer_observer: QueueObserver,
    connection: watch::Receiver<Arc<ConnectionState>>,
    token: CancellationToken,
}

impl Worker {
    async fn run(mut self) {
        let mut tickets = JoinSet::new();
        let mut owners: HashMap<Id, AttemptOwner> = HashMap::new();
        let mut events: VecDeque<PendingEvent> = VecDeque::new();
        let mut session: Option<(u64, u64)> = None;
        let mut tick = interval(Duration::from_millis(self.policy.delivery_retry_ms));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            let state = Arc::clone(&self.connection.borrow_and_update());
            let current_session = state
                .is_connected()
                .then_some((state.attempt, state.phase_entered_at_unix_ms));
            if current_session != session {
                tickets.abort_all();
                while tickets.join_next().await.is_some() {}
                owners.clear();
                for event in &mut events {
                    event.in_flight = None;
                    event.blocked = false;
                    event.retry_at = Instant::now();
                }
                match self.buffer.ledger.lock() {
                    Ok(mut ledger) => ledger.reset_session(Instant::now()),
                    Err(_) => {
                        error!(app_id = self.app_id, "Delivery ledger poisoned");
                        break;
                    }
                }
                session = current_session;
            }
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
                self.schedule_events(&mut events, &mut tickets, &mut owners);
                // Always reserve one completion slot for independent events.
                let latest_limit = self.policy.delivery_max_in_flight.saturating_sub(1) as usize;
                let mut latest_count = owners
                    .values()
                    .filter(|owner| matches!(owner.kind, AttemptKind::Latest))
                    .count();
                let mut ordinary_count = owners
                    .values()
                    .filter(|owner| !matches!(owner.kind, AttemptKind::Reply(_)))
                    .count();
                while ordinary_count < self.policy.delivery_max_in_flight as usize
                    && latest_count < latest_limit
                {
                    let request = match self.buffer.ledger.lock() {
                        Ok(mut ledger) => ledger.next_attempt(Instant::now()),
                        Err(_) => {
                            error!(app_id = self.app_id, "Delivery ledger poisoned");
                            None
                        }
                    };
                    let Some(request) = request else { break };
                    spawn_attempt(
                        &mut tickets,
                        &mut owners,
                        self.plugin.clone(),
                        request,
                        AttemptKind::Latest,
                        self.token.clone(),
                    );
                    latest_count += 1;
                    ordinary_count += 1;
                }
            }
            tokio::select! {
                _ = self.token.cancelled() => break,
                result = self.connection.changed() => if result.is_err() { break; },
                _ = self.buffer.notify.notified() => {},
                _ = tick.tick() => {},
                incoming = self.receiver.recv() => match incoming {
                    Some(data) => {
                        let result = self.buffer.ledger.lock().map_err(|_| poisoned()).and_then(|mut ledger| ledger.received_event(&data));
                        if let Err(error) = result { error!(app_id = self.app_id, %error, "Event reservation transfer failed"); break; }
                        events.push_back(PendingEvent::new(data));
                    },
                    None => break,
                },
                incoming = self.reply_receiver.recv() => match incoming {
                    Some(data) => {
                        let result = self.buffer.ledger.lock().map_err(|_| poisoned()).and_then(|mut ledger| ledger.received_event(&data));
                        if let Err(error) = result { error!(app_id = self.app_id, %error, "Event reservation transfer failed"); break; }
                        events.push_back(PendingEvent::new(data));
                    },
                    None => break,
                },
                completed = tickets.join_next_with_id(), if !tickets.is_empty() => {
                    if let Some(completed) = completed {
                        let (task_id, result) = match completed {
                            Ok((task_id, result)) => (task_id, result),
                            Err(error) => (error.id(), Err(DeliveryError::Transient(format!("delivery task failed: {error}")).into())),
                        };
                        if let Some(owner) = owners.remove(&task_id) { self.complete(owner, result, &mut events); }
                    }
                }
            }
        }
        tickets.abort_all();
        while tickets.join_next().await.is_some() {}
        // Admission observes cancellation before enqueueing, so draining the
        // bounded receiver also retires its queue-depth observations.
        while let Ok(Some(_)) = timeout(Duration::from_millis(1), self.receiver.recv()).await {}
        while let Ok(Some(_)) = timeout(Duration::from_millis(1), self.reply_receiver.recv()).await
        {
        }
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

    fn schedule_events(
        &self,
        events: &mut VecDeque<PendingEvent>,
        tickets: &mut JoinSet<Result<DeliveryReceipt, DeliveryFailure>>,
        owners: &mut HashMap<Id, AttemptOwner>,
    ) {
        let now = Instant::now();
        let mut replies = owners
            .values()
            .filter(|owner| matches!(owner.kind, AttemptKind::Reply(_)))
            .count();
        let mut ordinary = owners.len().saturating_sub(replies);
        let mut ordinary_events = owners
            .values()
            .filter(|owner| matches!(owner.kind, AttemptKind::Event(_)))
            .count();
        let mut seen_devices = HashSet::new();
        // Replies bypass only the ordinary device barrier. Their own deadline,
        // retry, identity and bounded retained/in-flight counts stay unchanged.
        for reply in [true, false] {
            for event in events
                .iter_mut()
                .filter(|event| event.data.is_reply() == reply)
            {
                if !reply && !seen_devices.insert(event.data.device_id()) {
                    continue;
                }
                if event.in_flight.is_some() || event.blocked || event.retry_at > now {
                    continue;
                }
                if reply {
                    if replies >= self.policy.reply_max_in_flight as usize {
                        break;
                    }
                } else if ordinary >= self.policy.delivery_max_in_flight as usize
                    || ordinary_events
                        >= self.policy.delivery_max_in_flight.saturating_sub(1) as usize
                {
                    break;
                }
                let request = DeliveryRequest {
                    delivery_id: Uuid::new_v4(),
                    data: Arc::clone(&event.data),
                    deadline: now + Duration::from_millis(self.policy.delivery_timeout_ms),
                    max_payload_bytes: self.policy.delivery_max_payload_bytes as usize,
                };
                event.in_flight = Some(request.delivery_id);
                let kind = if reply {
                    AttemptKind::Reply(event.id)
                } else {
                    AttemptKind::Event(event.id)
                };
                spawn_attempt(
                    tickets,
                    owners,
                    self.plugin.clone(),
                    request,
                    kind,
                    self.token.clone(),
                );
                if reply {
                    replies += 1;
                } else {
                    ordinary += 1;
                    ordinary_events += 1;
                }
            }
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
                Ok(mut ledger) => ledger.complete(owner.id, &result, completed_at),
                Err(_) => {
                    error!(app_id = self.app_id, "Delivery ledger poisoned");
                    return;
                }
            },
            AttemptKind::Event(event_id) | AttemptKind::Reply(event_id) => {
                let Some(index) = events
                    .iter()
                    .position(|event| event.id == event_id && event.in_flight == Some(owner.id))
                else {
                    return;
                };
                match &result {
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
                            event.in_flight = None;
                            event.blocked = error.error.is_rejected();
                            event.retry_at =
                                completed_at + Duration::from_millis(self.policy.delivery_retry_ms);
                        }
                        if error.error.is_rejected() {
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
                self.prom.record_uplink_success(
                    elapsed.as_nanos().min(u64::MAX as u128) as u64,
                    elapsed.as_secs_f64(),
                );
            }
            CompletionOutcome::Retry | CompletionOutcome::Blocked => {
                self.prom.record_uplink_fail(
                    completed_at
                        .saturating_duration_since(owner.started)
                        .as_secs_f64(),
                );
                warn!(app_id = self.app_id, delivery_id = %owner.id, ?outcome, ?result, "Delivery remains unconfirmed");
            }
            CompletionOutcome::NotApplicable | CompletionOutcome::Obsolete => {}
        }
    }
}

fn spawn_attempt(
    tickets: &mut JoinSet<Result<DeliveryReceipt, DeliveryFailure>>,
    owners: &mut HashMap<Id, AttemptOwner>,
    plugin: ng_gateway_runtime::allocation::Shared<dyn Plugin>,
    request: DeliveryRequest,
    kind: AttemptKind,
    token: CancellationToken,
) {
    let owner = AttemptOwner {
        id: request.delivery_id,
        kind,
        started: Instant::now(),
    };
    let task = tickets.spawn(await_delivery(plugin, request, token));
    owners.insert(task.id(), owner);
}

async fn await_delivery(
    plugin: ng_gateway_runtime::allocation::Shared<dyn Plugin>,
    request: DeliveryRequest,
    token: CancellationToken,
) -> Result<DeliveryReceipt, DeliveryFailure> {
    let id = request.delivery_id;
    let deadline = tokio::time::Instant::from_std(request.deadline);
    tokio::select! {
        _ = token.cancelled() => Err(DeliveryError::Cancelled.into()),
        result = timeout_at(deadline, async {
            let ticket = plugin.submit_delivery(request).await.map_err(classify_admission)?;
            if ticket.delivery_id != id { return Err(DeliveryError::ConfigurationRejected("admission returned a different delivery identity".into()).into()); }
            let receipt = ticket.wait().await?;
            if receipt.delivery_id != id { return Err(DeliveryError::ConfigurationRejected("receipt returned a different delivery identity".into()).into()); }
            Ok(receipt)
        }) => result.map_err(|_| DeliveryFailure::from(DeliveryError::TimedOut))?,
    }
}

fn classify_admission(error: NorthwardError) -> DeliveryFailure {
    match error {
        NorthwardError::MemoryAdmission { kind } => {
            DeliveryError::ReceivingCapacity { kind }.into()
        }
        NorthwardError::ReceivedGatewayError(message) => {
            let receiving = message.retained().clone();
            let error = match receiving.format(format_args!("Gateway error: {message}")) {
                Ok(text) => DeliveryError::Transient(text),
                Err(error) => DeliveryError::ReceivingCapacity { kind: error.kind() },
            };
            DeliveryFailure::received(error, receiving)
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
mod tests {
    use super::*;

    #[path = "../../../../tests/unit/northward/actor/tests/reply_capacity.rs"]
    mod reply_capacity_tests;
    #[path = "../../../../tests/unit/northward/actor/tests/reply_receiving.rs"]
    mod reply_receiving_tests;
    use crate::southward::snapshot_cache::SnapshotRevision;
    use async_trait::async_trait;
    use ng_gateway_sdk::{
        delivery::{DeliveryCompletion, DeliveryTicket},
        error::NorthwardResult,
        northward::{
            model::{AlarmData, DeviceConnectedData, TelemetryData},
            types::{AlarmSeverity, TargetType},
        },
        sample::PointSample,
        value::NGValue,
    };
    use std::sync::atomic::AtomicUsize;

    #[derive(Debug)]
    struct TestConfig;
    impl PluginConfig for TestConfig {}

    struct Submitted {
        request: DeliveryRequest,
        completion: DeliveryCompletion,
    }

    struct TicketPlugin {
        state: watch::Sender<Arc<ConnectionState>>,
        submitted: mpsc::Sender<Submitted>,
    }

    struct UnconfirmedStopPlugin {
        state: watch::Sender<Arc<ConnectionState>>,
        stops: Arc<AtomicUsize>,
    }

    struct SlowStopPlugin {
        state: watch::Sender<Arc<ConnectionState>>,
        delay: Duration,
    }

    #[async_trait]
    impl Plugin for SlowStopPlugin {
        async fn start(&self) -> NorthwardResult<()> {
            Ok(())
        }
        fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>> {
            self.state.subscribe()
        }
        async fn submit_delivery(&self, _: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
            Err(NorthwardError::NotConnected)
        }
        async fn stop(&self) -> NorthwardResult<()> {
            tokio::time::sleep(self.delay).await;
            Ok(())
        }
    }

    #[async_trait]
    impl Plugin for UnconfirmedStopPlugin {
        async fn start(&self) -> NorthwardResult<()> {
            Ok(())
        }
        fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>> {
            self.state.subscribe()
        }
        async fn submit_delivery(&self, _: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
            Err(NorthwardError::NotConnected)
        }
        async fn stop(&self) -> NorthwardResult<()> {
            if self.stops.fetch_add(1, Ordering::AcqRel) == 0 {
                Err(NorthwardError::ShutdownIncomplete {
                    reason: "native worker did not join".into(),
                })
            } else {
                // A later no-op response is not evidence that the first shutdown completed.
                Ok(())
            }
        }
    }

    #[async_trait]
    impl Plugin for TicketPlugin {
        async fn start(&self) -> NorthwardResult<()> {
            Ok(())
        }
        fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>> {
            self.state.subscribe()
        }
        async fn submit_delivery(
            &self,
            request: DeliveryRequest,
        ) -> NorthwardResult<DeliveryTicket> {
            let (ticket, completion) = DeliveryTicket::pair(request.delivery_id);
            self.submitted
                .send(Submitted {
                    request,
                    completion,
                })
                .await
                .map_err(|_| NorthwardError::NotConnected)?;
            Ok(ticket)
        }
        async fn stop(&self) -> NorthwardResult<()> {
            Ok(())
        }
    }

    fn snapshot(revision: u64, value: i64) -> SnapshotDispatch {
        SnapshotDispatch {
            data: Arc::new(NorthwardData::Telemetry(TelemetryData::new(
                7,
                "test-device",
                vec![PointSample::observed(
                    1,
                    Arc::from("p1"),
                    NGValue::Int64(value),
                    Utc::now(),
                )],
            ))),
            revisions: vec![SnapshotRevision {
                scope: SnapshotScope::Telemetry,
                point_id: 1,
                revision,
                observation_revision: 0,
            }],
        }
    }

    fn fixture(
        original: ng_gateway_runtime::admission::ByteBudget,
    ) -> NGResult<(
        AppActor,
        mpsc::Receiver<Submitted>,
        watch::Sender<Arc<ConnectionState>>,
    )> {
        let policy = QueuePolicy {
            latest_capacity: 64,
            latest_max_bytes: 256 * 1024,
            delivery_max_in_flight: 2,
            reply_max_in_flight: 1,
            delivery_max_payload_bytes: 16 * 1024,
            delivery_timeout_ms: 2000,
            delivery_retry_ms: 20,
            ..QueuePolicy::default()
        };
        fixture_with_policy(original, policy)
    }

    fn fixture_with_policy(
        original: ng_gateway_runtime::admission::ByteBudget,
        policy: QueuePolicy,
    ) -> NGResult<(
        AppActor,
        mpsc::Receiver<Submitted>,
        watch::Sender<Arc<ConnectionState>>,
    )> {
        let connected = Arc::new(ConnectionState::now(Phase::Connected, 1));
        let (state, _) = watch::channel(Arc::clone(&connected));
        let (submitted, receiver) = mpsc::channel(16);
        let metrics = NGMetricsHub::new()?;
        let io = AppIo::new(&metrics, 701, 71, policy)?;
        io.conn_state.store(connected);
        let (_, events_rx) = mpsc::channel(8);
        let actor = AppActor::new(AppActorParams {
            original: original.clone(),
            host_runtime: tokio::runtime::Handle::current(),
            app_id: 701,
            app_name: "ticket-test".into(),
            plugin_id: 71,
            configuration_revision: 1,
            capabilities: &[],
            plugin: ng_gateway_runtime::allocation::Shared::try_new(&original, || TicketPlugin {
                state: state.clone(),
                submitted,
            })?
            .map(|value| value as &dyn Plugin),
            events_rx,
            config: Arc::new(TestConfig),
            queue_policy: policy,
            shutdown_token: CancellationToken::new(),
            io,
        })?;
        Ok((actor, receiver, state))
    }

    async fn next(receiver: &mut mpsc::Receiver<Submitted>) -> Submitted {
        timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("delivery was scheduled")
            .expect("submission channel remains open")
    }

    #[test]
    fn delivery_workers_outlive_the_requests_runtime() -> Result<(), Box<dyn std::error::Error>> {
        let host = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let request_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (actor, mut submitted, _) = host.block_on(async {
            fixture({
                let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout");
                ng_gateway_runtime::admission::ByteBudget::try_new(
                    root.checked_add(256 * 1024 * 1024)
                        .expect("test quota total"),
                )
                .expect("test budget admission")
            })
        })?;
        request_runtime.block_on(actor.start())?;
        drop(request_runtime);
        host.block_on(async {
            assert!(
                actor
                    .send_data(Arc::new(NorthwardData::DeviceConnected(
                        DeviceConnectedData {
                            device_id: 1,
                            device_name: "fixture".into(),
                            device_type: "fixture".into(),
                        }
                    )))
                    .await?
            );
            let delivery = next(&mut submitted).await;
            delivery
                .completion
                .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
            actor.stop().await
        })?;
        Ok(())
    }

    #[tokio::test]
    async fn snapshots_notifications_lifecycle_and_rpc_do_not_block_each_other() -> NGResult<()> {
        let (actor, mut submitted, _) = fixture({
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(256 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })?;
        actor.start().await?;
        actor
            .send_data(Arc::new(NorthwardData::DeviceConnected(
                DeviceConnectedData {
                    device_id: 7,
                    device_name: "test-device".into(),
                    device_type: "test".into(),
                },
            )))
            .await?;
        assert!(actor.send_snapshot(snapshot(1, 1)).await?);
        let connected = next(&mut submitted).await;
        assert!(matches!(
            connected.request.data.as_ref(),
            NorthwardData::DeviceConnected(_)
        ));
        assert!(
            timeout(Duration::from_millis(40), submitted.recv())
                .await
                .is_err(),
            "snapshot crossed an unconfirmed lifecycle barrier"
        );
        connected
            .completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        let first = next(&mut submitted).await;
        assert!(matches!(
            first.request.data.as_ref(),
            NorthwardData::Telemetry(_)
        ));

        for revision in 2..=30 {
            assert!(
                actor
                    .send_snapshot(snapshot(revision, revision as i64))
                    .await?
            );
        }
        assert!(
            actor
                .send_data(Arc::new(NorthwardData::RpcResponse(
                    ClientRpcResponse::success(
                        "rpc-1".into(),
                        TargetType::SubDevice,
                        7,
                        Some("test-device".into()),
                        serde_json::json!({"ok": true}),
                    )
                )))
                .await?
        );
        let rpc = next(&mut submitted).await;
        assert!(
            matches!(rpc.request.data.as_ref(), NorthwardData::RpcResponse(_)),
            "RPC was held behind a snapshot ACK"
        );
        rpc.completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        assert!(
            timeout(Duration::from_millis(40), submitted.recv())
                .await
                .is_err(),
            "same point acquired a second in-flight attempt"
        );
        first
            .completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        let latest = next(&mut submitted).await;
        assert!(
            matches!(latest.request.data.as_ref(), NorthwardData::Telemetry(data) if data.values[0].value == Some(NGValue::Int64(30)))
        );
        latest
            .completion
            .complete(Err(DeliveryError::Transient("native transport".into())));
        let retry = next(&mut submitted).await;
        assert!(
            matches!(retry.request.data.as_ref(), NorthwardData::Telemetry(data) if data.values[0].value == Some(NGValue::Int64(30)))
        );
        retry
            .completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        assert!(timeout(Duration::from_millis(50), submitted.recv())
            .await
            .is_err());
        actor.stop().await?;
        assert!(actor.tasks.lock().await.is_empty());
        assert_eq!(actor.state(), AppActorState::Stopped);
        Ok(())
    }

    #[tokio::test]
    async fn session_repair_replays_latest_and_stop_joins_pending_receipts() -> NGResult<()> {
        let (actor, mut submitted, state) = fixture({
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(256 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })?;
        actor.start().await?;
        actor.send_snapshot(snapshot(1, 1)).await?;
        let first = next(&mut submitted).await;
        first
            .completion
            .complete(Err(DeliveryError::ConfigurationRejected(
                "schema needs repair".into(),
            )));
        actor.send_snapshot(snapshot(2, 2)).await?;
        assert!(timeout(Duration::from_millis(80), submitted.recv())
            .await
            .is_err());
        state.send_replace(Arc::new(ConnectionState::now(Phase::Connected, 2)));
        let replay = next(&mut submitted).await;
        assert!(
            matches!(replay.request.data.as_ref(), NorthwardData::Telemetry(data) if data.values[0].value == Some(NGValue::Int64(2)))
        );
        timeout(Duration::from_millis(500), actor.stop())
            .await
            .expect("stop must not await broker ACK")?;
        assert!(actor.tasks.lock().await.is_empty());
        replay
            .completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        assert!(actor.send_snapshot(snapshot(3, 3)).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn northward_reconnect_reannounces_device_before_full_snapshot() -> NGResult<()> {
        let (actor, mut submitted, state) = fixture({
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(256 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })?;
        actor.start().await?;
        actor
            .send_data(Arc::new(NorthwardData::DeviceConnected(
                DeviceConnectedData {
                    device_id: 7,
                    device_name: "test-device".into(),
                    device_type: "test".into(),
                },
            )))
            .await?;
        actor.send_snapshot(snapshot(1, 1)).await?;
        next(&mut submitted)
            .await
            .completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        next(&mut submitted)
            .await
            .completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        assert!(timeout(Duration::from_millis(40), submitted.recv())
            .await
            .is_err());
        state.send_replace(Arc::new(ConnectionState::now(Phase::Connected, 2)));
        let reconnect = next(&mut submitted).await;
        assert!(matches!(
            reconnect.request.data.as_ref(),
            NorthwardData::DeviceConnected(_)
        ));
        assert!(timeout(Duration::from_millis(40), submitted.recv())
            .await
            .is_err());
        reconnect
            .completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        let replay = next(&mut submitted).await;
        assert!(
            matches!(replay.request.data.as_ref(), NorthwardData::Telemetry(data) if data.values[0].value == Some(NGValue::Int64(1)))
        );
        replay
            .completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        actor.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_blocked_event_admission_releases_its_lifecycle_barrier() -> NGResult<()> {
        let original = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(256 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let (mut actor, _, _) = fixture_with_policy(
            original,
            QueuePolicy {
                capacity: 2,
                ..QueuePolicy::default()
            },
        )?;
        // Fill the ordinary event channel without touching the independent reply queue.
        actor
            .state
            .store(AppActorState::Running as u8, Ordering::Release);
        let event = Arc::new(NorthwardData::Alarm(AlarmData::new(
            8,
            "test-device".into(),
            "fixture".into(),
            AlarmSeverity::Info,
            "queued event".into(),
        )));
        for _ in 0..actor.queue_policy.capacity {
            assert!(actor.send_data(Arc::clone(&event)).await?);
        }
        assert_eq!(actor.data_tx.len(), actor.data_tx.capacity());
        actor.queue_policy.drop_policy = DropPolicy::Block;
        actor.queue_policy.block_duration = 10_000;
        let connected = Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
            device_id: 7,
            device_name: "test-device".into(),
            device_type: "test".into(),
        }));
        assert!(
            timeout(Duration::from_millis(10), actor.send_data(connected))
                .await
                .is_err()
        );
        assert!(actor.send_snapshot(snapshot(1, 1)).await?);
        assert!(
            actor
                .buffer_queue
                .ledger
                .lock()
                .map_err(|_| poisoned())?
                .next_attempt(Instant::now())
                .is_some(),
            "cancelled lifecycle admission left a permanent barrier"
        );
        actor.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_stop_quarantines_actor_and_joins_its_exact_source_event_bridge() -> NGResult<()>
    {
        let original = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(256 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let (mut actor, _, state) = fixture(original.clone())?;
        let stops = Arc::new(AtomicUsize::new(0));
        actor.plugin =
            ng_gateway_runtime::allocation::Shared::try_new(&original, || UnconfirmedStopPlugin {
                state,
                stops: Arc::clone(&stops),
            })
            .map_err(|error| {
                NGError::Error(format!(
                    "fixture replacement plugin admission refused: {error}"
                ))
            })?
            .map(|value| value as &dyn Plugin);
        let (events, receiver) = mpsc::channel(4);
        *actor.events_rx.lock().map_err(|_| poisoned())? = Some(receiver);
        let actor = Arc::new(actor);
        let metrics = Arc::new(NGMetricsHub::new()?);
        let (sender, mut bus_receiver) = bounded(&metrics, "bridge-stop-test", 4)?;
        let bus = Arc::new(NorthwardEventsBus::new(
            sender,
            &ng_gateway_models::settings::Northward::default(),
        )?);
        actor.attach_event_bridge(metrics, bus).await?;
        actor.start().await?;
        let request = ng_gateway_sdk::northward::model::WritePoint {
            received_at: std::time::Instant::now(),
            request_id: "before-stop".into(),
            idempotency_key: "before-stop-intent".into(),
            point_id: 1,
            value: NGValue::Boolean(true),
            timestamp: Utc::now(),
            timeout_ms: Some(100),
        };
        events
            .send(NorthwardEvent::WritePoint(request.clone()).into())
            .await
            .map_err(|error| NGError::Error(error.to_string()))?;
        let envelope = timeout(Duration::from_secs(1), bus_receiver.recv())
            .await
            .map_err(|_| NGError::Error("bridge did not forward".into()))?
            .ok_or_else(|| NGError::Error("bridge bus closed".into()))?;
        let source = envelope
            .source
            .upgrade()
            .ok_or_else(|| NGError::Error("bridge lost source".into()))?;
        assert!(Arc::ptr_eq(&actor, &source));
        assert_eq!(envelope.app_id, actor.app_id());
        let error = actor
            .stop()
            .await
            .expect_err("unconfirmed native stop must propagate");
        assert!(
            matches!(error, NGError::StdError(ref source) if matches!(source.downcast_ref::<NorthwardError>(), Some(NorthwardError::ShutdownIncomplete { .. })))
        );
        assert_eq!(actor.state(), AppActorState::Error);
        assert!(actor.tasks.lock().await.is_empty());
        assert!(
            events
                .send(NorthwardEvent::WritePoint(request).into())
                .await
                .is_err(),
            "quarantined bridge retained its source receiver"
        );
        assert!(
            actor.stop().await.is_err(),
            "repeated stop silently removed quarantine"
        );
        assert_eq!(stops.load(Ordering::Acquire), 1);
        assert!(actor.start().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn unstarted_actor_still_requires_confirmed_native_cleanup() -> NGResult<()> {
        let original = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(256 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let (mut actor, _, state) = fixture(original.clone())?;
        let stops = Arc::new(AtomicUsize::new(0));
        actor.plugin =
            ng_gateway_runtime::allocation::Shared::try_new(&original, || UnconfirmedStopPlugin {
                state,
                stops: Arc::clone(&stops),
            })
            .map_err(|error| {
                NGError::Error(format!(
                    "fixture replacement plugin admission refused: {error}"
                ))
            })?
            .map(|value| value as &dyn Plugin);
        assert_eq!(actor.state(), AppActorState::Uninitialized);
        assert!(actor.stop().await.is_err());
        assert_eq!(stops.load(Ordering::Acquire), 1);
        assert_eq!(actor.state(), AppActorState::Error);
        Ok(())
    }

    #[tokio::test]
    async fn saturated_gateway_returns_rejections_to_the_exact_source_without_execution(
    ) -> NGResult<()> {
        let (actor, mut submitted, _) = fixture({
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(256 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })?;
        let (events, receiver) = mpsc::channel(4);
        *actor.events_rx.lock().map_err(|_| poisoned())? = Some(receiver);
        let actor = Arc::new(actor);
        let metrics = Arc::new(NGMetricsHub::new()?);
        let (sender, mut bus_receiver) = bounded(&metrics, "bridge-rejection-test", 4)?;
        let settings = serde_json::from_value(serde_json::json!({
            "events_max_pending": 1,
            "events_max_in_flight": 1,
        }))?;
        let bus = Arc::new(NorthwardEventsBus::new(sender, &settings)?);
        actor.attach_event_bridge(metrics, bus).await?;
        actor.start().await?;
        let request = ng_gateway_sdk::northward::model::WritePoint {
            received_at: std::time::Instant::now(),
            request_id: "retained-admission".into(),
            idempotency_key: "retained-admission-intent".into(),
            point_id: 7,
            value: NGValue::Boolean(true),
            timestamp: Utc::now(),
            timeout_ms: Some(100),
        };
        events
            .send(NorthwardEvent::WritePoint(request.clone()).into())
            .await
            .map_err(|error| NGError::Error(error.to_string()))?;
        let retained = timeout(Duration::from_secs(1), bus_receiver.recv())
            .await
            .map_err(|_| NGError::Error("first event was not admitted".into()))?
            .ok_or_else(|| NGError::Error("event bus closed".into()))?;
        let mut rejected_request = request;
        rejected_request.request_id = "rejected-write".into();
        events
            .send(NorthwardEvent::WritePoint(rejected_request).into())
            .await
            .map_err(|error| NGError::Error(error.to_string()))?;
        let reply = next(&mut submitted).await;
        match reply.request.data.as_ref() {
            NorthwardData::WritePointResponse(response) => {
                assert_eq!(response.request_id, "rejected-write");
                assert!(matches!(&response.result,
                    ng_gateway_sdk::northward::model::WritePointResult::Rejected { error } if error.kind == ng_gateway_sdk::northward::model::WritePointErrorKind::ResourceExhausted));
            }
            other => panic!("unexpected rejection response: {other:?}"),
        }
        reply
            .completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        events
            .send(
                NorthwardEvent::CommandReceived(ng_gateway_sdk::northward::model::Command::new(
                    "rejected-command".into(),
                    Some("rejected-command-intent".into()),
                    "operate".into(),
                    TargetType::SubDevice,
                    7,
                    "device".into(),
                    serde_json::Value::Null,
                ))
                .into(),
            )
            .await
            .map_err(|error| NGError::Error(error.to_string()))?;
        let reply = next(&mut submitted).await;
        assert!(
            matches!(reply.request.data.as_ref(), NorthwardData::RpcResponse(response)
            if response.request_id == "rejected-command" && response.result.is_none() && response.error.is_some())
        );
        reply
            .completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        assert!(
            timeout(Duration::from_millis(20), bus_receiver.recv())
                .await
                .is_err(),
            "rejected requests reached the gateway execution queue"
        );
        drop(retained);
        actor.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn native_stop_and_owned_task_join_share_one_configured_deadline() -> NGResult<()> {
        let original = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(256 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let (mut actor, _, state) = fixture(original.clone())?;
        actor.queue_policy.delivery_timeout_ms = 200;
        actor.plugin =
            ng_gateway_runtime::allocation::Shared::try_new(&original, || SlowStopPlugin {
                state,
                delay: Duration::from_millis(120),
            })
            .map_err(|error| {
                NGError::Error(format!(
                    "fixture replacement plugin admission refused: {error}"
                ))
            })?
            .map(|value| value as &dyn Plugin);
        actor.start().await?;
        actor.tasks.lock().await.spawn(async {
            tokio::time::sleep(Duration::from_millis(350)).await;
        });
        let started = Instant::now();
        assert!(
            actor.stop().await.is_err(),
            "a second full join budget hid the incomplete shutdown"
        );
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "shutdown exceeded its shared deadline"
        );
        assert_eq!(actor.state(), AppActorState::Error);
        let mut tasks = actor.tasks.lock().await;
        while tasks.join_next().await.is_some() {}
        drop(tasks);
        assert!(
            actor.stop().await.is_err(),
            "draining later must not silently reset quarantine"
        );
        Ok(())
    }
}
