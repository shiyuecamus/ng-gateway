//! Post-commit evidence selection. No serialization, database access or waiting on consumers.

use super::{output::Routes, WindowState, BATCH};
use crate::{
    commissioning::mailbox::Sender,
    southward::state::{
        pages::{SlotState, SlotValue},
        slots::PointStaticMeta,
        snapshot::DefaultStateVersion,
        ChannelStateStore,
    },
};
use ng_gateway_domain::{
    domain::commissioning::verification::{Fact, RunId, Window},
    error::{engineering::EngineeringError, NGError, NGResult},
};
use ng_gateway_models::{
    commissioning::EvidenceKind,
    generation::ActivationGeneration,
    key::PointKey,
    sample::{Freshness, PointSample, QualityValidity, SampleUpdateKind},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::value::to_raw_value;
use std::{
    sync::{atomic::Ordering, Arc, Weak},
    time::Instant,
};
use tokio::sync::oneshot;

const NEVER: u8 = 0;
const WAITING: u8 = 1;
const SEEN: u8 = 2;

/// The slot projection is prepared before the first possible production callback in this store.
pub(crate) struct Registration {
    pub(super) window: Window,
    pub(super) routes: Option<Arc<Routes>>,
    pub(super) state: Arc<WindowState>,
    pub(super) attach: oneshot::Sender<Weak<ChannelStateStore>>,
    pub(super) queue: Sender<Page>,
}

impl Registration {
    pub(crate) fn install(self, store: &Arc<ChannelStateStore>) -> NGResult<()> {
        let Self {
            window,
            attach,
            state,
            queue,
            routes,
        } = self;
        let Window {
            id,
            points,
            mut credit,
            ..
        } = window;
        let current = store.load();
        let topology = &current.topology;
        if topology.channel_id != window.attempt.channel_id || !credit.grow(topology.point_count())
        {
            return Err(EngineeringError::Capacity("verification point index").into());
        }
        let mut flags = vec![NEVER; topology.point_count()];
        let page_rows = points.len().min(BATCH);
        for id in points {
            let slot = topology
                .local_slot_by_id(id)
                .ok_or(EngineeringError::Integrity("missing commissioned slot"))?;
            flags[slot as usize] = WAITING;
        }
        drop(current);
        let recorder = Recorder {
            id,
            flags,
            state,
            queue,
            tail: None,
            page_rows,
            credit,
        };
        if !store.arm(recorder, routes) {
            return Err(NGError::ConfigurationConflict(
                "another verification owns this activation".into(),
            ));
        }
        if attach.send(Arc::downgrade(store)).is_err() {
            store.disarm(id);
            return Err(EngineeringError::Deadline.into());
        }
        Ok(())
    }
}

/// Only the channel's existing commit lock mutates the dense admission mask.
pub(crate) struct Recorder {
    pub(crate) id: RunId,
    flags: Vec<u8>,
    state: Arc<WindowState>,
    queue: Sender<Page>,
    tail: Option<Page>,
    page_rows: usize,
    credit: ByteLease,
}

/// A permit publishes a nonempty page immediately. The channel writer can append
/// to that page only until the consumer detaches it, without ever waiting for it.
/// A detached tail retains no samples or backing storage.
#[derive(Clone)]
pub(super) struct Page(Shared<Mutex<Option<Frame>>>);

impl Page {
    pub(super) fn detach(self) -> NGResult<Frame> {
        self.0
            .lock()
            .take()
            .ok_or_else(|| EngineeringError::Integrity("verification page detached twice").into())
    }
}

pub(super) struct Frame {
    pub rows: Vec<Retained>,
    _credit: ByteLease,
}

#[derive(Serialize)]
pub(super) struct Retained {
    activation: ActivationGeneration,
    point_key: PointKey,
    device_id: i32,
    #[serde(serialize_with = "decimal")]
    version: u64,
    ordinal: u32,
    #[serde(serialize_with = "decimal")]
    observation: u64,
    #[serde(serialize_with = "decimal")]
    semantic: u64,
    committed_ms: i64,
    sample: PointSample,
    #[serde(skip)]
    first: bool,
    #[serde(skip)]
    qualified: bool,
}

fn decimal<S: serde::Serializer>(value: &u64, dst: S) -> Result<S::Ok, S::Error> {
    dst.collect_str(value)
}

/// Credit for a copied handle includes all pinned variable backing. Large originals
/// are reported as a gap without touching the collection admission decision.
impl Frame {
    fn new(budget: &ByteBudget, n: usize) -> Option<Self> {
        // The shared page owns the fixed header. Keep the vector lease until
        // serialization finishes even after the sender has retired.
        let credit = budget.reserve(n * size_of::<Retained>())?;
        Some(Self {
            rows: Vec::with_capacity(n),
            _credit: credit,
        })
    }

    fn retain(&mut self, row: Retained) -> bool {
        let Some(bytes) = row.sample.retained_heap_bytes() else {
            return false;
        };
        // Bound the worst-case JSON escape expansion independently of queue memory.
        if bytes > 40 * 1024 || !self._credit.grow(bytes + 64) {
            return false;
        }
        self.rows.push(row);
        true
    }
}

impl Retained {
    pub(super) fn original(&self) -> NGResult<Fact> {
        let sample_key = format!(
            "{}/{}/{}/{}/{}",
            self.activation,
            self.point_key.slot,
            self.point_key.generation,
            self.version,
            self.observation
        );
        let fact = to_raw_value(self)?;
        if fact.get().len() > 262144 {
            return Err(EngineeringError::Capacity("verification sample original").into());
        }
        Ok(Fact {
            point_id: self.sample.point_id,
            app_id: 0,
            field: String::new(),
            kind: if self.first {
                EvidenceKind::First
            } else {
                EvidenceKind::Qualified
            },
            qualified: self.qualified,
            sample_key,
            fact,
            observed_ms: self.committed_ms,
        })
    }
}

/// A value with no quality, a test flag, a stale value and non-finite scalars cannot
/// prove a usable production reading. They can still prove a real observation.
pub(crate) fn valid(state: &SlotState) -> bool {
    state.flags.update_kind() == SampleUpdateKind::Observation
        && state.flags.freshness() == Freshness::Current
        && state.flags.validity() == QualityValidity::Good
        && state.flags.source_test() != Some(true)
        && match state.value {
            SlotValue::None => false,
            SlotValue::Float32(bits) => f32::from_bits(bits).is_finite(),
            SlotValue::Float64(bits) => f64::from_bits(bits).is_finite(),
            _ => true,
        }
}

impl Recorder {
    fn wanted<'a>(
        &self,
        version: &'a DefaultStateVersion,
        (device, offset): (u32, u32),
    ) -> Option<(&'a PointStaticMeta, &'a SlotState, bool, bool)> {
        let local = version
            .topology
            .device(device)?
            .point_range
            .start
            .checked_add(offset)?;
        let flag = *self.flags.get(local as usize)?;
        if flag == NEVER {
            return None;
        }
        let value = version.tree.get(local)?;
        if value.last_channel_version != version.version
            || value.revisions.observation == 0
            || value.flags.update_kind() != SampleUpdateKind::Observation
        {
            return None;
        }
        let qualified = valid(value);
        if flag == SEEN && !qualified {
            return None;
        }
        Some((
            version.topology.point(local)?,
            value,
            flag == WAITING,
            qualified,
        ))
    }

    /// A page carries up to one batch of originals irrespective of the driver's
    /// notification granularity. No task, timer or empty wakeup per sample.
    fn enqueue(&mut self, row: Retained) -> bool {
        if let Some(page) = &self.tail {
            if let Some(mut guard) = page.0.try_lock() {
                if let Some(frame) = guard.as_mut() {
                    if frame.rows.len() < self.page_rows {
                        return frame.retain(row);
                    }
                }
            }
        }
        self.tail = None;
        let Ok(permit) = self.queue.channel.try_reserve() else {
            return false;
        };
        let budget = self.credit.budget();
        let Some(mut frame) = Frame::new(budget, self.page_rows) else {
            return false;
        };
        if !frame.retain(row) {
            return false;
        }
        let Ok(storage) = Shared::try_new(budget, || Mutex::new(Some(frame))) else {
            return false;
        };
        let page = Page(storage);
        if self.page_rows > 1 {
            self.tail = Some(page.clone());
        }
        permit.send(page);
        true
    }

    /// Only just-published slots, with ordinals relative to their own commit.
    /// A failed handoff never advances first/qualified selection or blocks acquisition.
    pub(crate) fn publish(
        &mut self,
        version: &DefaultStateVersion,
        pairs: &[(u32, u32)],
        committed_ms: i64,
    ) {
        if Instant::now() >= self.state.until || self.queue.channel.is_closed() {
            return;
        }
        let mut missed = 0;
        let mut retained = 0;
        for (ordinal, &pair) in pairs.iter().enumerate() {
            let Some((point, slot, first, qualified)) = self.wanted(version, pair) else {
                continue;
            };
            let row = Retained {
                activation: version.topology.activation_generation,
                point_key: point.key,
                device_id: point.device_id,
                version: version.version,
                ordinal: ordinal as u32,
                observation: slot.revisions.observation,
                semantic: slot.revisions.semantic,
                committed_ms,
                sample: slot.to_point_sample(point),
                first,
                qualified,
            };
            if self.enqueue(row) {
                self.flags[point.local_slot as usize] = if qualified { NEVER } else { SEEN };
                retained += 1;
            } else {
                missed += 1;
            }
        }
        if retained != 0 {
            self.state.retained.fetch_add(retained, Ordering::Relaxed);
        }
        if missed != 0 {
            self.state.miss(missed);
        }
    }
}
