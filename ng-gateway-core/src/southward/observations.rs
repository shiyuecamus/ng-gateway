//! Ordered, bounded handoff at the acquisition commit boundary.

use super::{
    state::{
        directory::SlotMutation,
        pages::SlotState,
        slots::{ChannelTopologySnapshot, PointStaticMeta},
    },
    NGSouthwardManager,
};
use ng_gateway_models::{generation::ActivationGeneration, key::PointKey, sample::PointSample};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{Buffer, Shared},
};
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Instant,
};
use tokio::sync::Notify;

/// One admitted, ordered batch. The index within the batch distinguishes repeated
/// observations of a point even if their semantic revision did not change.
pub struct AcceptedObservations {
    /// Incarnation of the channel which accepted these observations.
    pub activation: ActivationGeneration,
    /// Commit version within the activation.
    pub version: u64,
    /// Monotonic admission time under the channel writer.
    pub admitted_at: Instant,
    earlier_gaps: u64,
    samples: Buffer<(PointStaticMeta, SlotState)>,
    _credit: ObservationCredit,
}

impl AcceptedObservations {
    /// Read samples in producer order without retaining the entire channel version.
    pub fn samples(&self) -> impl ExactSizeIterator<Item = (PointKey, i32, PointSample)> + '_ {
        self.samples
            .iter()
            .map(|(meta, state)| (meta.key, meta.device_id, state.to_point_sample(meta)))
    }
}

pub(super) struct PreparedObservations {
    samples: Buffer<(PointStaticMeta, SlotState)>,
    credit: ObservationCredit,
}

struct Outstanding {
    batches: AtomicUsize,
    bytes: AtomicUsize,
}

struct ObservationCredit {
    outstanding: Shared<Outstanding>,
    bytes: usize,
}

impl Drop for ObservationCredit {
    fn drop(&mut self) {
        self.outstanding
            .bytes
            .fetch_sub(self.bytes, Ordering::AcqRel);
        self.outstanding.batches.fetch_sub(1, Ordering::AcqRel);
    }
}

struct QueueState {
    batches: VecDeque<AcceptedObservations>,
    closed: bool,
    gaps: u64,
}

pub(super) struct ObservationQueue {
    state: Mutex<QueueState>,
    notify: Notify,
    max_count: usize,
    max_bytes: usize,
    outstanding: Shared<Outstanding>,
    memory: ByteBudget,
    _ring: ByteLease,
}

impl ObservationQueue {
    pub(super) fn new(memory: &ByteBudget, count: usize, bytes: usize) -> StdResult<Arc<Self>> {
        if count == 0 || bytes == 0 {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let ring_bytes = count
            .checked_mul(size_of::<AcceptedObservations>())
            .and_then(|n| n.checked_add(size_of::<Self>() + 2 * size_of::<usize>()))
            .ok_or(StdErrorKind::OutOfMemory)?;
        let ring = memory
            .reserve(ring_bytes)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut batches = VecDeque::new();
        batches
            .try_reserve_exact(count)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if batches.capacity() != count {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        Ok(Arc::new(Self {
            state: Mutex::new(QueueState {
                batches,
                closed: false,
                gaps: 0,
            }),
            notify: Notify::new(),
            max_count: count,
            max_bytes: bytes,
            outstanding: Shared::try_new(memory, || Outstanding {
                batches: AtomicUsize::new(0),
                bytes: AtomicUsize::new(0),
            })?,
            memory: memory.clone(),
            _ring: ring,
        }))
    }

    /// Sole producer holds the channel writer. Consumer releases may only increase headroom.
    pub(super) fn prepare<'a>(
        &self,
        topology: &ChannelTopologySnapshot,
        mutations: impl ExactSizeIterator<Item = &'a SlotMutation>,
        payload: usize,
    ) -> StdResult<PreparedObservations> {
        let bytes = mutations
            .len()
            .checked_mul(size_of::<(PointStaticMeta, SlotState)>())
            .and_then(|bytes| bytes.checked_add(payload))
            .ok_or(StdErrorKind::OutOfMemory)?;
        if self.outstanding.batches.load(Ordering::Acquire) >= self.max_count
            || bytes
                > self
                    .max_bytes
                    .saturating_sub(self.outstanding.bytes.load(Ordering::Acquire))
        {
            return Err(StdErrorKind::WouldBlock.into());
        }
        let mut samples = Buffer::try_with_capacity(&self.memory, mutations.len())?;
        for mutation in mutations {
            let meta = topology
                .point(mutation.local_slot)
                .ok_or(StdErrorKind::InvalidData)?;
            samples.try_push_with(|| (meta.clone(), mutation.state.clone()))?;
        }
        self.outstanding.batches.fetch_add(1, Ordering::AcqRel);
        self.outstanding.bytes.fetch_add(bytes, Ordering::AcqRel);
        Ok(PreparedObservations {
            samples,
            credit: ObservationCredit {
                outstanding: self.outstanding.clone(),
                bytes,
            },
        })
    }

    pub(super) fn publish(
        &self,
        prepared: StdResult<PreparedObservations>,
        activation: ActivationGeneration,
        version: u64,
        admitted_at: Instant,
    ) {
        let mut state = self.state.lock();
        match prepared {
            Ok(batch) => {
                let earlier_gaps = state.gaps;
                state.batches.push_back(AcceptedObservations {
                    activation,
                    version,
                    admitted_at,
                    earlier_gaps,
                    samples: batch.samples,
                    _credit: batch.credit,
                });
            }
            Err(_) => {
                state.gaps = state.gaps.saturating_add(1);
            }
        }
        drop(state);
        self.notify.notify_one();
    }

    /// Signal a loss of authoritative freshness even when no new frame can be admitted.
    pub(super) fn record_gap(&self) {
        let mut state = self.state.lock();
        state.gaps = state.gaps.saturating_add(1);
        drop(state);
        self.notify.notify_one();
    }

    pub(super) fn close(&self) {
        self.state.lock().closed = true;
        self.notify.notify_one();
    }
}

/// One consumer for an activation. Dropping it retires queued frames and their byte credit.
pub struct ChannelObservations {
    pub(super) queue: Arc<ObservationQueue>,
    seen_gaps: u64,
}

/// Outcome of reading the acquisition handoff.
pub enum ObservationEvent {
    /// A complete accepted acquisition batch.
    Batch(AcceptedObservations),
    /// Cumulative number of lost handoffs or interrupted freshness publications.
    CoverageGap(u64),
}

impl ChannelObservations {
    /// Drain available batches, report coverage loss and terminate on channel retirement.
    pub async fn recv(&mut self) -> Option<ObservationEvent> {
        loop {
            {
                let mut state = self.queue.state.lock();
                let before_next = state
                    .batches
                    .front()
                    .map_or(state.gaps, |batch| batch.earlier_gaps);
                if self.seen_gaps != before_next {
                    self.seen_gaps = before_next;
                    return Some(ObservationEvent::CoverageGap(before_next));
                }
                if let Some(batch) = state.batches.pop_front() {
                    return Some(ObservationEvent::Batch(batch));
                }
                if state.closed {
                    return None;
                }
            }
            self.queue.notify.notified().await;
        }
    }
}

impl NGSouthwardManager {
    /// Attach one bounded consumer to the published channel incarnation. Both limits
    /// include frames held by the consumer after dequeue.
    pub fn subscribe_observations(
        &self,
        channel_id: i32,
        max_batches: usize,
        max_bytes: usize,
    ) -> StdResult<ChannelObservations> {
        self.runtime.slot_directory.at_publication(|root| {
            let store = root
                .channel_store(channel_id)
                .ok_or(StdErrorKind::NotFound)?;
            let queue = store.subscribe_observations(max_batches, max_bytes)?;
            Ok(ChannelObservations {
                queue,
                seen_gaps: 0,
            })
        })
    }
}
