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
};
use arc_swap::ArcSwap;
use ng_gateway_common::metrics::{
    channel::{InstrumentedSender, QueueObserver},
    northward::NorthwardAppMetricHandles,
};
use ng_gateway_sdk::{
    northward::{model::QueuePolicy, NorthwardData},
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

/// One app-scoped observation, available to synchronous readers and host waiters.
pub(crate) struct ConnectionStateCell {
    pub(crate) latest: ArcSwap<ConnectionState>,
    updates: Sender<Arc<ConnectionState>>,
}

impl Default for ConnectionStateCell {
    fn default() -> Self {
        let state = ConnectionState::arc_now(Phase::Disconnected, 0);
        let (updates, _) = watch::channel(Arc::clone(&state));
        Self {
            latest: ArcSwap::new(state),
            updates,
        }
    }
}

impl ConnectionStateCell {
    pub(crate) fn observe(&self, state: &ConnectionState) {
        let next = Arc::new(state.clone());
        self.updates.send_modify(|publication| {
            self.latest.store(Arc::clone(&next));
            *publication = next;
        });
    }

    pub(crate) fn subscribe(&self) -> Receiver<Arc<ConnectionState>> {
        self.updates.subscribe()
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
    data_tx: InstrumentedSender<Arc<NorthwardData>>,
    /// Dedicated reply mailbox remains independent during reconnect buffer flush.
    reply_tx: InstrumentedSender<Arc<NorthwardData>>,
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
    data_tx: InstrumentedSender<Arc<NorthwardData>>,
    /// Dedicated reply mailbox remains independent during reconnect buffer flush.
    reply_tx: InstrumentedSender<Arc<NorthwardData>>,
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
