//! The original shared admission and execution domain, including draining senders.

use chrono::Utc;
use ng_gateway_domain::{
    domain::resource_quota::{
        northward_queue::NorthwardEventQueueQuotaSnapshot, NorthwardEventsQuotaSnapshot,
        QuotaAmount, QuotaPolicyWitness, QuotaUsage,
    },
    error::{NGError, NGResult},
    settings::NorthwardEventQuotaLimits,
};
use ng_gateway_sdk::{admission::DataLease, allocation::Shared};
use parking_lot::Mutex;
use std::sync::Arc;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use uuid::Uuid;

/// A queue swap retains this accounting and its accepted execution leases.
#[derive(Debug)]
pub(super) struct EventCapacity {
    state: Mutex<State>,
    execution_waiter: AsyncMutex<()>,
    execution_changed: Notify,
    queue_idle: Notify,
}

#[derive(Debug)]
struct State {
    limits: NorthwardEventQuotaLimits,
    owner_id: Uuid,
    revision: u64,
    queue_revision: u64,
    pending: Occupancy,
    bytes: Occupancy,
    execution: Occupancy,
    refused_pending: u64,
    refused_bytes: u64,
    refused_encoding: u64,
    refused_json_work: u64,
    refused_queue_drain: u64,
    queue_paused: bool,
}

/// Stage at which a single event exceeded its captured validation policy.
pub(super) enum ValidationRefusal {
    Encoding,
    JsonWork,
}

#[derive(Debug, Default)]
struct Occupancy {
    used: usize,
    peak: usize,
}

impl Occupancy {
    fn reserve(&mut self, amount: usize, limit: usize) -> bool {
        let Some(next) = self.used.checked_add(amount) else {
            return false;
        };
        if next > limit {
            return false;
        }
        self.used = next;
        self.peak = self.peak.max(next);
        true
    }

    fn sample(&self, limit: usize) -> QuotaUsage {
        QuotaUsage {
            limit: limit.into(),
            used: self.used.into(),
            peak: self.peak.into(),
            available: limit.saturating_sub(self.used).into(),
        }
    }
}

impl State {
    fn queue_idle(&self) -> bool {
        self.pending.used == 0 && self.execution.used == 0
    }
}

impl EventCapacity {
    /// Start with one owner for every active or draining sender and processor.
    pub(super) fn new(limits: NorthwardEventQuotaLimits) -> Self {
        Self {
            state: Mutex::new(State {
                limits,
                owner_id: Uuid::new_v4(),
                revision: 1,
                queue_revision: 1,
                pending: Occupancy::default(),
                bytes: Occupancy::default(),
                execution: Occupancy::default(),
                refused_pending: 0,
                refused_bytes: 0,
                refused_encoding: 0,
                refused_json_work: 0,
                refused_queue_drain: 0,
                queue_paused: false,
            }),
            execution_waiter: AsyncMutex::new(()),
            execution_changed: Notify::new(),
            queue_idle: Notify::new(),
        }
    }

    /// Publish the new bounds against the original admission and execution owner.
    pub(super) fn publish(
        &self,
        owner: Uuid,
        revision: u64,
        limits: NorthwardEventQuotaLimits,
    ) -> NGResult<u64> {
        let mut state = self.state.lock();
        if owner != state.owner_id || revision != state.revision {
            return Err(NGError::ConfigurationConflict(
                "Northward event resource owner or revision changed".into(),
            ));
        }
        if state.queue_paused {
            return Err(NGError::ConfigurationConflict(
                "Northward event queue replacement is in progress".into(),
            ));
        }
        if state.limits == limits {
            return Ok(state.revision);
        }
        let expanded = limits.max_in_flight > state.limits.max_in_flight;
        let next = state.revision.checked_add(1).ok_or_else(|| {
            NGError::InvalidStateError("Northward event resource revision exhausted".into())
        })?;
        state.revision = next;
        state.limits = limits;
        drop(state);
        if expanded {
            self.execution_changed.notify_waiters();
        }
        Ok(next)
    }

    /// Validation uses the policy captured when this operation started.
    pub(super) fn validation_budget(&self) -> (usize, usize) {
        let limits = self.state.lock().limits;
        (limits.max_event_bytes, limits.max_json_depth)
    }

    /// Count the exact rejecting stage before the producer surrenders its input.
    pub(super) fn record_validation_refusal(&self, reason: ValidationRefusal) {
        let mut state = self.state.lock();
        let counter = match reason {
            ValidationRefusal::Encoding => &mut state.refused_encoding,
            ValidationRefusal::JsonWork => &mut state.refused_json_work,
        };
        *counter = counter.saturating_add(1);
    }

    /// The actual accepted work, regardless of which queue or handler holds it.
    pub(super) fn snapshot(&self, accepting: bool) -> NorthwardEventsQuotaSnapshot {
        let state = self.state.lock();
        let limits = state.limits;
        NorthwardEventsQuotaSnapshot {
            owner_id: state.owner_id,
            sampled_at: Utc::now(),
            policy_revision: QuotaAmount(state.revision),
            accepting: accepting && !state.queue_paused,
            pending: state.pending.sample(limits.max_pending),
            bytes: state.bytes.sample(limits.max_bytes),
            execution: state.execution.sample(limits.max_in_flight),
            max_event_bytes: limits.max_event_bytes.into(),
            max_json_depth: limits.max_json_depth.into(),
            refused_pending: QuotaAmount(state.refused_pending),
            refused_bytes: QuotaAmount(state.refused_bytes),
            refused_encoding: QuotaAmount(state.refused_encoding),
            refused_json_work: QuotaAmount(state.refused_json_work),
            refused_queue_drain: QuotaAmount(state.refused_queue_drain),
            draining: state.pending.used > limits.max_pending
                || state.bytes.used > limits.max_bytes
                || state.execution.used > limits.max_in_flight,
        }
    }

    /// Sample the current sender under the same guard that publishes its revision.
    pub(super) fn queue_snapshot(
        &self,
        sample_slots: impl FnOnce() -> (usize, usize, bool),
    ) -> NorthwardEventQueueQuotaSnapshot {
        let state = self.state.lock();
        let (limit, available, connected) = sample_slots();
        NorthwardEventQueueQuotaSnapshot {
            owner_id: state.owner_id,
            policy_revision: QuotaAmount(state.queue_revision),
            sampled_at: Utc::now(),
            limit: limit.into(),
            used: limit.saturating_sub(available).into(),
            available: available.into(),
            accepting: connected && !state.queue_paused,
            replacing: state.queue_paused,
            accepted_events: state.pending.used.into(),
            executing_events: state.execution.used.into(),
            refused_drain: QuotaAmount(state.refused_queue_drain),
        }
    }

    /// Reserve the count and bytes together before the producer relinquishes its payload.
    pub(super) fn admit(owner: &Arc<Self>, bytes: usize) -> NGResult<EventAdmission> {
        let mut state = owner.state.lock();
        if state.queue_paused {
            state.refused_queue_drain = state.refused_queue_drain.saturating_add(1);
            return Err(NGError::ResourceExhausted(
                "Northward event queue is draining for replacement".into(),
            ));
        }
        let limits = state.limits;
        if state.pending.used >= limits.max_pending {
            state.refused_pending = state.refused_pending.saturating_add(1);
            return Err(NGError::ResourceExhausted(
                "Northward pending event capacity exhausted".into(),
            ));
        }
        if !state.bytes.reserve(bytes, limits.max_bytes) {
            state.refused_bytes = state.refused_bytes.saturating_add(1);
            return Err(NGError::ResourceExhausted(
                "Northward event byte capacity exhausted".into(),
            ));
        }
        state.pending.used += 1;
        state.pending.peak = state.pending.peak.max(state.pending.used);
        Ok(EventAdmission {
            owner: Arc::clone(owner),
            bytes,
            transport: None,
        })
    }

    /// Both sender generations share the same observable execution slots.
    pub(super) async fn execute(owner: &Arc<Self>) -> EventExecutionPermit {
        // The oldest live waiter across sender generations gets the next slot.
        let _turn = owner.execution_waiter.lock().await;
        loop {
            // Register before checking, so a release or increase cannot be lost.
            let wake = owner.execution_changed.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            {
                let mut state = owner.state.lock();
                let limit = state.limits.max_in_flight;
                if state.execution.reserve(1, limit) {
                    return EventExecutionPermit {
                        owner: Arc::clone(owner),
                    };
                }
            }
            wake.await;
        }
    }

    /// Pause only new event reservations while every accepted lease keeps its original owner.
    pub(super) fn pause_queue(
        owner: &Arc<Self>,
        expected: QuotaPolicyWitness,
    ) -> NGResult<EventQueuePause> {
        let mut state = owner.state.lock();
        if expected.owner_id != state.owner_id || expected.policy_revision.0 != state.queue_revision
        {
            return Err(NGError::ConfigurationConflict(
                "Northward physical queue owner or revision changed".into(),
            ));
        }
        if state.queue_paused {
            return Err(NGError::ConfigurationConflict(
                "Northward event queue replacement is in progress".into(),
            ));
        }
        let next_revision = state.queue_revision.checked_add(1).ok_or_else(|| {
            NGError::InvalidStateError("Northward physical queue revision exhausted".into())
        })?;
        state.queue_paused = true;
        Ok(EventQueuePause {
            owner: Arc::clone(owner),
            next_revision,
        })
    }
}

/// The short-lived queue transition owns the pause until actual publication or retirement.
#[derive(Debug)]
pub(super) struct EventQueuePause {
    owner: Arc<EventCapacity>,
    next_revision: u64,
}

impl EventQueuePause {
    /// Commit the actual publisher's new sender and revision together.
    pub(super) fn publish(&self, install_sender: impl FnOnce()) -> u64 {
        let mut state = self.owner.state.lock();
        install_sender();
        state.queue_revision = self.next_revision;
        self.next_revision
    }

    pub(super) async fn drain(&self) {
        loop {
            let ready = self.owner.queue_idle.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if self.owner.state.lock().queue_idle() {
                return;
            }
            ready.await;
        }
    }
}

impl Drop for EventQueuePause {
    fn drop(&mut self) {
        self.owner.state.lock().queue_paused = false;
    }
}

/// An accepted event retains its original charges through queueing and reply work.
#[derive(Debug)]
pub(crate) struct EventAdmission {
    owner: Arc<EventCapacity>,
    bytes: usize,
    pub(super) transport: Option<Shared<DataLease>>,
}

impl Drop for EventAdmission {
    fn drop(&mut self) {
        let mut state = self.owner.state.lock();
        state.pending.used -= 1;
        state.bytes.used -= self.bytes;
        let drained = state.queue_paused && state.queue_idle();
        drop(state);
        if drained {
            self.owner.queue_idle.notify_one();
        }
    }
}

/// A real handler retains its execution slot until it has actually exited.
pub(crate) struct EventExecutionPermit {
    owner: Arc<EventCapacity>,
}

impl Drop for EventExecutionPermit {
    fn drop(&mut self) {
        let drained = {
            let mut state = self.owner.state.lock();
            state.execution.used -= 1;
            state.queue_paused && state.queue_idle()
        };
        if drained {
            self.owner.queue_idle.notify_one();
        }
        self.owner.execution_changed.notify_one();
    }
}
