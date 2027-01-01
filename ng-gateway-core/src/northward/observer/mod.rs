//! Northward supervision observers (core-owned).
//!
//! This mirrors `southward/observer.rs`: the SDK supervision loop owns lifecycle semantics,
//! while core attaches side effects (metrics updates, buffer flush, and a host-owned
//! connection-state snapshot) through `Observer`.
//!
//! # Performance & safety
//! - Called on **control-plane** transitions only (low frequency).
//! - Buffer flush uses bounded `try_send`.
//! - Hot-path state reads use the published `ArcSwap` snapshot.

use super::{
    super::observer::{CompositeObserver, CoreObserverFactory},
    actor::{AppActor, AppIo, BufferQueue},
    latest_delivery::QueuedEvent,
};
use arc_swap::ArcSwap;
use ng_gateway_common::metrics::{
    channel::{InstrumentedSender, QueueObserver},
    northward::NorthwardAppMetricHandles,
};
use ng_gateway_models::generation::SessionGeneration;
use ng_gateway_sdk::{
    northward::model::QueuePolicy,
    supervision::{
        observer::{NorthwardObserverLabels, Observer, ObserverFactory},
        state::{ConnectionState, FailureReport, Phase, RetryBudgetSnapshot},
    },
};
use std::{
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::watch;
use tracing::warn;
use watch::{Receiver, Sender};

#[cfg(test)]
#[path = "../../../tests/unit/northward/native_observer.rs"]
mod tests;

/// Authoritative transport session observation published alongside connection state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ObservedSession {
    /// Active connected transport session generation, or `None` when disconnected or exhausted.
    pub(crate) active: Option<SessionGeneration>,
    /// Last session generation issued to this actor across all reconnects.
    last_issued: Option<SessionGeneration>,
    /// Last connected supervision identity `(attempt, phase_entered_at_unix_ms)`.
    last_identity: Option<(u64, u64)>,
    /// Fail-closed latch set if the session generation counter reaches `u64::MAX`.
    exhausted: bool,
}

impl ObservedSession {
    /// Advance the authoritative session generation whenever a new connected session begins.
    fn observe(&mut self, state: &ConnectionState) {
        if self.exhausted {
            self.active = None;
            return;
        }
        if state.phase.is_connected() {
            let identity = (state.attempt, state.phase_entered_at_unix_ms);
            if self.active.is_some() && self.last_identity == Some(identity) {
                return;
            }
            let next = match self.last_issued {
                None => Some(SessionGeneration::initial()),
                Some(previous) => previous.checked_next(),
            };
            match next {
                Some(generation) => {
                    self.last_issued = Some(generation);
                    self.active = Some(generation);
                    self.last_identity = Some(identity);
                }
                None => {
                    self.active = None;
                    self.last_identity = None;
                    self.exhausted = true;
                }
            }
        } else {
            self.active = None;
            self.last_identity = None;
        }
    }
}

/// One app-scoped observation, available to synchronous readers and host waiters.
pub(crate) struct ConnectionStateCell {
    pub(crate) latest: ArcSwap<ConnectionState>,
    updates: Sender<Arc<ConnectionState>>,
    sessions: Sender<ObservedSession>,
}

impl Default for ConnectionStateCell {
    fn default() -> Self {
        let state = ConnectionState::arc_now(Phase::Disconnected, 0);
        let (updates, _) = watch::channel(Arc::clone(&state));
        let (sessions, _) = watch::channel(ObservedSession::default());
        Self {
            latest: ArcSwap::new(state),
            updates,
            sessions,
        }
    }
}

impl ConnectionStateCell {
    pub(crate) fn observe(&self, state: &ConnectionState) {
        let next = Arc::new(state.clone());
        self.updates.send_modify(|publication| {
            self.latest.store(Arc::clone(&next));
            *publication = Arc::clone(&next);
            self.sessions.send_modify(|session| session.observe(&next));
        });
    }

    pub(crate) fn subscribe(&self) -> Receiver<Arc<ConnectionState>> {
        self.updates.subscribe()
    }

    /// Check the observed session even before the worker processes its wake.
    pub(super) fn is_active(&self, generation: SessionGeneration) -> bool {
        self.sessions.borrow().active == Some(generation)
    }

    /// Subscribe to monotonic sink session generation transitions without coalescing reconnects.
    pub(crate) fn subscribe_session(&self) -> Receiver<ObservedSession> {
        self.sessions.subscribe()
    }
}

/// Per-app observer factory for northward plugins.
#[derive(Clone)]
pub(crate) struct NorthwardAppObserverFactory {
    app_id: i32,
    prom: Arc<NorthwardAppMetricHandles>,
    queue_policy: QueuePolicy,
    buffer_queue: BufferQueue,
    buffer_observer: QueueObserver,
    data_tx: InstrumentedSender<QueuedEvent>,
    /// Dedicated reply mailbox remains independent during reconnect buffer flush.
    reply_tx: InstrumentedSender<QueuedEvent>,
    conn_state: Arc<ConnectionStateCell>,
}

impl NorthwardAppObserverFactory {
    pub(crate) fn new(app_id: i32, io: &AppIo, queue_policy: QueuePolicy) -> Self {
        Self {
            app_id,
            prom: Arc::clone(&io.prom),
            queue_policy,
            buffer_queue: Arc::clone(&io.buffer_queue),
            buffer_observer: io.buffer_observer.clone(),
            data_tx: io.data_tx.clone(),
            reply_tx: io.reply_tx.clone(),
            conn_state: Arc::clone(&io.conn_state),
        }
    }
}

impl ObserverFactory for NorthwardAppObserverFactory {
    fn create_northward(&self, labels: NorthwardObserverLabels) -> Arc<dyn Observer> {
        // Best-effort sanity check without panicking.
        if labels.app_id != self.app_id {
            warn!(
                expected_app_id = self.app_id,
                got_app_id = labels.app_id,
                "northward observer labels mismatch"
            );
        }

        let side_effects: Arc<dyn Observer> = Arc::new(NorthwardAppObserver {
            app_id: self.app_id,
            prom: Arc::clone(&self.prom),
            queue_policy: self.queue_policy,
            buffer_queue: Arc::clone(&self.buffer_queue),
            buffer_observer: self.buffer_observer.clone(),
            data_tx: self.data_tx.clone(),
            reply_tx: self.reply_tx.clone(),
            conn_state: Arc::clone(&self.conn_state),
            last_phase: AtomicU8::new(u8::from(Phase::Disconnected)),
        });

        let logging: Arc<dyn Observer> = CoreObserverFactory.create_northward(labels);
        Arc::new(CompositeObserver::new(vec![logging, side_effects]))
    }
}

struct NorthwardAppObserver {
    app_id: i32,
    prom: Arc<NorthwardAppMetricHandles>,
    queue_policy: QueuePolicy,
    buffer_queue: BufferQueue,
    buffer_observer: QueueObserver,
    data_tx: InstrumentedSender<QueuedEvent>,
    /// Dedicated reply mailbox remains independent during reconnect buffer flush.
    reply_tx: InstrumentedSender<QueuedEvent>,
    conn_state: Arc<ConnectionStateCell>,
    last_phase: AtomicU8,
}

impl Observer for NorthwardAppObserver {
    fn on_state(&self, state: &ConnectionState) {
        // Update cached state snapshot for REST/UI (always).
        self.conn_state.observe(state);

        let now = u8::from(state.phase);
        let prev = self.last_phase.swap(now, Ordering::AcqRel);
        if prev == now {
            return;
        }

        // Update connected gauge.
        self.prom.set_connected(state.phase.is_connected());

        // Count reconnect transitions.
        if state.phase.is_reconnecting() && prev != u8::from(Phase::Reconnecting) {
            self.prom.inc_reconnect();
        }

        // Record failures (non-message).
        if state.phase.is_failed() && prev != u8::from(Phase::Failed) {
            self.prom.record_error_event();
        }

        // Flush buffer on transition to Connected.
        if state.phase == Phase::Connected && self.queue_policy.buffer_enabled {
            if let Err(e) = AppActor::flush_buffer(
                &self.buffer_queue,
                &self.data_tx,
                &self.reply_tx,
                self.queue_policy,
                self.app_id,
                &self.prom,
                &self.buffer_observer,
            ) {
                warn!(app_id = self.app_id, error = %e, "Failed to flush buffer");
            }
        }
    }

    fn on_failure(&self, _report: &FailureReport) {
        self.prom.record_error_event();
    }

    fn on_backoff(&self, _delay: Duration, _budget: &RetryBudgetSnapshot) {}
}
