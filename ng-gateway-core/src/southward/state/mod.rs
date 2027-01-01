//! Per-channel authoritative state store backed by structural-sharing CoW snapshots.
//!
//! Each active channel owns one [`ChannelStateStore`] publishing immutable
//! [`DefaultStateVersion`] snapshots via a single `ArcSwap::store`. Readers never
//! block writers and never acquire any group lock; writers serialize only against
//! other writers on the same channel and notify the global [`DirtyQueue`] in O(dirty).

pub(crate) mod directory;
pub(crate) mod dirty;
pub(crate) mod pages;
pub(crate) mod slots;
pub(crate) mod snapshot;

#[cfg(ng_measurement)]
use self::pages::SlotValue;
#[cfg(test)]
use self::snapshot::ChannelStateVersion;
use self::{
    directory::SlotMutation,
    dirty::DirtyQueue,
    pages::{SampleRejection, SlotState},
    slots::{ChannelTopologySnapshot, SlotDirectorySnapshot},
    snapshot::{DefaultStateVersion, PreparedEmptyVersion, SlotView},
};
#[cfg(all(ng_measurement, unix))]
use super::commissioning_observation::Start;
use super::{
    bus::SouthwardDataBus,
    ingress::capacity::{BatchReservation, ChannelRetainedBudget, RetainedStateQuotaOwner},
    observations::ObservationQueue,
};
#[cfg(ng_measurement)]
use crate::northward::mapped_delivery_observation::MappingDeliveryTrace;
use crate::{
    commissioning::verification::{capture::Recorder, output::Routes},
    control::feedback::tracking::{Watch, Watches},
    northward::canonical_batch::CanonicalPointEntry,
};
use arc_swap::{ArcSwap, ArcSwapOption, Guard};
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    domain::commissioning::verification::RunId, ports::observation::ObservationSlots,
};
use ng_gateway_models::{
    identity::OperationId,
    key::SnapshotScope,
    sample::{Freshness, PointSample},
};
use ng_gateway_runtime::{admission::ByteBudget, allocation::Buffer};
use ng_gateway_sdk::ingress::{IngressError, IngressGeneration};
use parking_lot::{Mutex, MutexGuard};
use std::{
    borrow::{Borrow, BorrowMut},
    fmt::{Debug, Formatter, Result as FmtResult},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    ops::Range,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, OnceLock, Weak,
    },
    time::Instant,
};

/// Staged validated slot update awaiting atomic publication into [`ChannelStateStore`].
#[derive(Debug)]
pub(crate) struct StagedSlotUpdate {
    /// The same update backing is consumed by the CoW page builder.
    pub(crate) mutation: SlotMutation,
    /// Database point identifier.
    #[cfg(ng_measurement)]
    pub(crate) point_id: i32,
    /// Previously charged logical bytes in the current version (`0` if newly populated).
    pub(crate) old_logical_bytes: usize,
    /// Newly charged logical bytes for `next_state`.
    pub(crate) new_logical_bytes: usize,
    /// True if semantic state changed compared to the previous version.
    pub(crate) semantic_changed: bool,
}

impl StagedSlotUpdate {
    /// Missing points without a predecessor reserve staging capacity but have
    /// no mutation. Use only those paid positions after producer-order capture.
    fn compact_cold_span(updates: &mut Vec<Self>) -> Result<(), IngressError> {
        if updates.len() == updates.capacity()
            || updates.is_sorted_by_key(|item| item.mutation.local_slot)
        {
            return Ok(());
        }
        let (first, last) = updates.iter().fold((u32::MAX, 0), |(lo, hi), update| {
            let local = update.mutation.local_slot;
            (lo.min(local), hi.max(local))
        });
        if last == u32::MAX {
            return Err(IngressError::ObsoleteCollection);
        }
        let width = (last - first) as usize + 1;
        if width <= updates.len() || width > updates.capacity() {
            return Ok(());
        }
        updates.resize_with(width, || Self {
            mutation: SlotMutation {
                local_slot: u32::MAX,
                state: SlotState::empty(),
            },
            #[cfg(ng_measurement)]
            point_id: 0,
            old_logical_bytes: 0,
            new_logical_bytes: 0,
            semantic_changed: false,
        });
        SlotMutation::place(updates, first).map_err(|_| IngressError::ObsoleteCollection)?;
        updates.retain(|item| item.mutation.local_slot != u32::MAX);
        Ok(())
    }
}

impl Borrow<SlotMutation> for StagedSlotUpdate {
    fn borrow(&self) -> &SlotMutation {
        &self.mutation
    }
}

impl BorrowMut<SlotMutation> for StagedSlotUpdate {
    fn borrow_mut(&mut self) -> &mut SlotMutation {
        &mut self.mutation
    }
}

/// Per-point change summary returned by an atomic commit for observability traces.
#[derive(Clone, Copy, Debug)]
#[cfg(ng_measurement)]
pub(crate) struct CommittedChangeRecord {
    /// Database point identifier.
    pub(crate) point_id: i32,
    /// Optional `u16` scalar value (used by foundation/collection dirty observation proofs).
    pub(crate) uint16_value: Option<u16>,
}

/// Result summary of one atomic [`ChannelStateStore`] commit.
#[derive(Debug)]
pub(crate) struct StateCommitReceipt {
    /// Total admitted slot updates.
    pub(crate) accepted_samples: usize,
    /// Number of slots whose semantic state changed.
    pub(crate) changed_samples: usize,
    /// Semantic change records emitted during publication.
    #[cfg(ng_measurement)]
    pub(crate) changes: Buffer<CommittedChangeRecord>,
}

#[derive(Default)]
struct Consumers {
    lost_count: usize,
    external: Weak<ObservationQueue>,
    commissioning: Option<Recorder>,
    feedback: Watches,
}

/// One pre-admitted bit per Slot. A failed CoW commit leaves the exact
/// selection here, without borrowing more bytes from the exhausted domain.
#[derive(Default)]
struct LostSlots {
    words: Buffer<AtomicU64>,
}

impl LostSlots {
    fn new(memory: &ByteBudget, points: usize) -> StdResult<Self> {
        Ok(Self {
            words: Buffer::try_new(memory, points.div_ceil(64), |_| AtomicU64::new(0))?,
        })
    }

    fn contains(&self, local: u32) -> bool {
        self.words
            .get(local as usize / 64)
            .is_some_and(|word| word.load(Ordering::Acquire) & (1 << (local % 64)) != 0)
    }

    fn intersects(&self, range: Range<u32>) -> bool {
        if range.is_empty() {
            return false;
        }
        let first = range.start as usize / 64;
        let last = (range.end - 1) as usize / 64;
        (first..=last).any(|index| {
            let lo = if index == first {
                u64::MAX << (range.start % 64)
            } else {
                u64::MAX
            };
            let hi = if index == last {
                u64::MAX >> (63 - (range.end - 1) % 64)
            } else {
                u64::MAX
            };
            self.words
                .get(index)
                .is_none_or(|word| word.load(Ordering::Acquire) & lo & hi != 0)
        })
    }

    fn clear(&self) {
        for word in self.words.iter() {
            word.store(0, Ordering::Release);
        }
    }
}

/// Selection and repair share one exclusive writer. During a pending gap,
/// new loss bits may only narrow the visible selection until publication.
pub(super) struct FreshnessTargets<'a> {
    writer: MutexGuard<'a, Consumers>,
    lost: &'a LostSlots,
}

impl FreshnessTargets<'_> {
    /// Merge repeated loss reports without charging a second selection array.
    pub(super) fn insert(&mut self, slot: u32) -> Result<(), IngressError> {
        let word = self
            .lost
            .words
            .get(slot as usize / 64)
            .ok_or(IngressError::ObsoleteGeneration)?;
        let mask = 1u64 << (slot % 64);
        // The writer is exclusive. Readers only observe the published loss mask.
        let old = word.load(Ordering::Relaxed);
        if old & mask == 0 {
            self.writer.lost_count += 1;
            word.store(old | mask, Ordering::Release);
        }
        Ok(())
    }
}

/// Authoritative per-channel state store owning structural-sharing snapshots.
///
/// Dropping this store releases its remaining logical retained-state charge from
/// `global_logical_bytes` and `channel_retained_budget`, while any still-pinned
/// `Arc<DefaultStateVersion>` keeps its physical pages billed in `memory` until drop.
pub(crate) struct ChannelStateStore {
    channel_id: i32,
    memory: ByteBudget,
    current: ArcSwap<DefaultStateVersion>,
    pub(crate) connected_source: ArcSwapOption<IngressGeneration>,
    write_lock: Mutex<Consumers>,
    lost: LostSlots,
    pending_loss: AtomicBool,
    repair_bus: OnceLock<Weak<SouthwardDataBus>>,
    dirty_queue: Arc<DirtyQueue>,
    logical_bytes: AtomicUsize,
    global_logical_bytes: Arc<AtomicUsize>,
    channel_retained_budget: Arc<ChannelRetainedBudget>,
}

impl Debug for ChannelStateStore {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("ChannelStateStore")
            .field("channel_id", &self.channel_id)
            .field("logical_bytes", &self.logical_bytes.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl Drop for ChannelStateStore {
    fn drop(&mut self) {
        if let Some(route) = self.current.load().topology.output.swap(None) {
            route.close();
        }
        if let Some(queue) = self.write_lock.get_mut().external.upgrade() {
            queue.close();
        }
        let remaining = self.logical_bytes.swap(0, Ordering::AcqRel);
        if remaining != 0 {
            self.global_logical_bytes
                .fetch_sub(remaining, Ordering::AcqRel);
            self.channel_retained_budget.release_logical(remaining);
        }
    }
}

impl ChannelStateStore {
    pub(crate) fn retire_observations(&self) {
        let mut owner = self.write_lock.lock();
        if let Some(route) = self.current.load().topology.output.swap(None) {
            route.close();
        }
        owner.feedback = Watches::default();
        owner.commissioning = None;
        if let Some(queue) = mem::take(&mut owner.external).upgrade() {
            queue.close();
        }
    }

    /// Enroll all requested feedback paths just before the effective operation.
    pub(crate) fn begin_feedback(&self, watches: Vec<Watch>) -> bool {
        let mut owner = self.write_lock.lock();
        !self.has_pending_loss() && owner.feedback.arm(&self.current.load(), watches)
    }

    /// Disarm an interrupted worker without touching another observer or
    /// deciding the outcome of its separately journaled physical control.
    pub(crate) fn retire_feedback(&self, operation: OperationId) {
        self.write_lock.lock().feedback.retire(operation);
    }

    pub(crate) fn holds_feedback(&self, operation: OperationId, slot: u32) -> bool {
        self.write_lock.lock().feedback.has(operation, slot)
    }

    pub(crate) fn take_feedback(
        &self,
        operation: OperationId,
        slot: u32,
        forced: bool,
    ) -> Option<Watch> {
        self.write_lock
            .lock()
            .feedback
            .take(operation, slot, forced)
    }

    /// Installing a window and publishing a sample share the exact same boundary.
    pub(crate) fn arm(&self, recorder: Recorder, routes: Option<Arc<Routes>>) -> bool {
        let mut writer = self.write_lock.lock();
        if self.has_pending_loss() || writer.commissioning.is_some() {
            return false;
        }
        if let Some(routes) = routes {
            let current = self.current.load();
            routes.begin(current.version);
            current.topology.output.store(Some(routes));
        }
        writer.commissioning = Some(recorder);
        true
    }

    /// Wait for in-flight commit handoff before the last gap counter is read.
    pub(crate) fn disarm(&self, id: RunId) {
        let mut writer = self.write_lock.lock();
        if writer.commissioning.as_ref().is_some_and(|r| r.id == id) {
            if let Some(route) = self.current.load().topology.output.swap(None) {
                route.close();
            }
            writer.commissioning = None;
        }
    }

    pub(super) fn subscribe_observations(
        &self,
        count: usize,
        bytes: usize,
    ) -> StdResult<Arc<ObservationQueue>> {
        let mut writer = self.write_lock.lock();
        if writer.external.upgrade().is_some() {
            return Err(StdErrorKind::AlreadyExists.into());
        }
        let queue = ObservationQueue::new(&self.memory, count, bytes)?;
        writer.external = Arc::downgrade(&queue);
        Ok(queue)
    }

    /// Prepare a new slot domain with the same live association. The old root stays
    /// valid and owns the logical charge until directory publication commits.
    pub(super) fn extended(&self, topology: Arc<ChannelTopologySnapshot>) -> StdResult<Self> {
        self.repair_loss().map_err(|_| StdErrorKind::WouldBlock)?;
        let lost = LostSlots::new(&self.memory, topology.point_count())?;
        let version = self.current.load().extend(topology, &self.memory)?;
        Ok(Self {
            channel_id: self.channel_id,
            memory: self.memory.clone(),
            current: ArcSwap::from(version),
            connected_source: ArcSwapOption::new(self.connected_source.load_full()),
            write_lock: Mutex::new(Consumers::default()),
            lost,
            pending_loss: AtomicBool::new(false),
            repair_bus: OnceLock::new(),
            dirty_queue: Arc::clone(&self.dirty_queue),
            logical_bytes: AtomicUsize::new(0),
            global_logical_bytes: Arc::clone(&self.global_logical_bytes),
            channel_retained_budget: Arc::clone(&self.channel_retained_budget),
        })
    }

    /// Construct an initially empty authoritative state store from pre-reserved backing.
    pub(crate) fn from_prepared(
        prepared: PreparedEmptyVersion,
        topology: Arc<ChannelTopologySnapshot>,
        memory: ByteBudget,
        dirty_queue: Arc<DirtyQueue>,
        global_logical_bytes: Arc<AtomicUsize>,
        channel_retained_budget: Arc<ChannelRetainedBudget>,
    ) -> StdResult<Self> {
        let channel_id = topology.channel_id;
        let (initial, words) = prepared.into_version(topology)?;
        let lost = LostSlots { words };
        Ok(Self {
            channel_id,
            memory,
            current: ArcSwap::from(initial),
            connected_source: ArcSwapOption::empty(),
            write_lock: Mutex::new(Consumers::default()),
            lost,
            pending_loss: AtomicBool::new(false),
            repair_bus: OnceLock::new(),
            dirty_queue,
            logical_bytes: AtomicUsize::new(0),
            global_logical_bytes,
            channel_retained_budget,
        })
    }

    /// Construct an initially empty authoritative state store for one channel activation.
    #[cfg(test)]
    pub(crate) fn try_new(
        topology: Arc<ChannelTopologySnapshot>,
        memory: ByteBudget,
        dirty_queue: Arc<DirtyQueue>,
        global_logical_bytes: Arc<AtomicUsize>,
        channel_retained_budget: Arc<ChannelRetainedBudget>,
    ) -> StdResult<Self> {
        let channel_id = topology.channel_id;
        let lost = LostSlots::new(&memory, topology.point_count())?;
        let initial = ChannelStateVersion::try_empty(topology, &memory)?;
        Ok(Self {
            channel_id,
            memory,
            current: ArcSwap::from(initial),
            connected_source: ArcSwapOption::empty(),
            write_lock: Mutex::new(Consumers::default()),
            lost,
            pending_loss: AtomicBool::new(false),
            repair_bus: OnceLock::new(),
            dirty_queue,
            logical_bytes: AtomicUsize::new(0),
            global_logical_bytes,
            channel_retained_budget,
        })
    }

    /// Borrow the latest committed state version via a short wait-free guard.
    pub(crate) fn load(&self) -> Guard<Arc<DefaultStateVersion>> {
        self.current.load()
    }

    /// Acquire an owned reference to the latest committed state version.
    pub(crate) fn load_full(&self) -> Arc<DefaultStateVersion> {
        self.current.load_full()
    }

    /// Project one incoming sample against the currently committed slot without mutating state.
    pub(crate) fn project_against_version(
        &self,
        version: &DefaultStateVersion,
        local_slot: u32,
        scope: SnapshotScope,
        sample: &PointSample,
        logical_bytes: usize,
        now_ms: u64,
    ) -> Result<(SlotState, usize, bool), IngressError> {
        match version.tree.get(local_slot) {
            Some(current) => {
                let old_bytes = current.logical_bytes as usize;
                let (next, changed) = current
                    .project_sample(&self.memory, scope, sample, logical_bytes, now_ms)
                    .map_err(map_sample_rejection)?
                    .map_err(|_| IngressError::BudgetExceeded {
                        scope: "process",
                        limit: self.memory.limit(),
                    })?;
                Ok((next, old_bytes, changed))
            }
            None => {
                let next =
                    SlotState::try_initial(&self.memory, scope, sample, logical_bytes, now_ms)
                        .map_err(|_| IngressError::BudgetExceeded {
                            scope: "process",
                            limit: self.memory.limit(),
                        })?;
                Ok((next, 0, true))
            }
        }
    }

    /// Commit staged updates atomically with one `ArcSwap::store` and O(dirty) wake marking.
    ///
    /// `admit_check` executes immediately before publication (and on empty batches) so
    /// expired deadlines or cancelled collection attempts fail closed with zero visible
    /// side effects.
    pub(crate) fn commit_updates(
        &self,
        quota_owner: &RetainedStateQuotaOwner,
        mut updates: Vec<StagedSlotUpdate>,
        admit_check: impl FnOnce() -> Result<(), IngressError>,
        #[cfg(ng_measurement)] record_changes: bool,
    ) -> Result<StateCommitReceipt, IngressError> {
        #[cfg(all(ng_measurement, unix))]
        let observation = Start::capture(self.channel_id);
        let mut writer = self.write_lock.lock();
        if self.has_pending_loss() {
            return Err(IngressError::Unavailable);
        }
        if updates.is_empty() {
            admit_check()?;
            return Ok(StateCommitReceipt {
                accepted_samples: 0,
                changed_samples: 0,
                #[cfg(ng_measurement)]
                changes: Buffer::default(),
            });
        }

        let current = self.current.load_full();

        let mut old_bytes = 0usize;
        let mut new_bytes = 0usize;
        let mut changed_samples = 0usize;
        for item in &updates {
            old_bytes = old_bytes
                .checked_add(item.old_logical_bytes)
                .ok_or(IngressError::RevisionExhausted)?;
            new_bytes = new_bytes
                .checked_add(item.new_logical_bytes)
                .ok_or(IngressError::RevisionExhausted)?;
            changed_samples += usize::from(item.semantic_changed);
        }

        let reservation = BatchReservation::new_logical(
            quota_owner,
            Arc::clone(&self.global_logical_bytes),
            Arc::clone(&self.channel_retained_budget),
            old_bytes,
            new_bytes,
        )?;

        let commit_now = Utc::now();
        let accepted_samples = updates.len();
        let capacity = |_| IngressError::BudgetExceeded {
            scope: "process",
            limit: self.memory.limit(),
        };
        // Retain original ordinals only for consumers that need them after page construction.
        let needs_ordinals = writer.commissioning.is_some();
        #[cfg(ng_measurement)]
        let mapping = MappingDeliveryTrace::active();
        #[cfg(ng_measurement)]
        let needs_ordinals = needs_ordinals || mapping.is_some();
        #[cfg(all(ng_measurement, unix))]
        let needs_ordinals = needs_ordinals || observation.is_some();
        let mut ordinals = if needs_ordinals {
            Buffer::try_with_capacity(&self.memory, accepted_samples).map_err(capacity)?
        } else {
            Buffer::default()
        };
        #[cfg(ng_measurement)]
        let mut changes = if record_changes {
            Buffer::try_with_capacity(&self.memory, changed_samples).map_err(capacity)?
        } else {
            Buffer::default()
        };

        // Preserve original observation and commissioning ordinals. Only the
        // subsequent page builder may reorder the admitted mutation array.
        for item in &mut updates {
            if item.semantic_changed {
                item.mutation.state.state_changed_at = commit_now;
                #[cfg(ng_measurement)]
                if record_changes {
                    let uint16_value = match item.mutation.state.value {
                        SlotValue::UInt16(v) => Some(v),
                        _ => None,
                    };
                    changes
                        .try_push_with(|| CommittedChangeRecord {
                            point_id: item.point_id,
                            uint16_value,
                        })
                        .map_err(capacity)?;
                }
            }
            if needs_ordinals {
                let local = item.mutation.local_slot;
                let device = current
                    .topology
                    .point(local)
                    .ok_or(IngressError::ObsoleteGeneration)?
                    .local_device_idx;
                let relative = current
                    .topology
                    .device(device)
                    .and_then(|meta| meta.relative_offset(local))
                    .ok_or(IngressError::ObsoleteGeneration)?;
                ordinals
                    .try_push_with(|| (device, relative))
                    .map_err(capacity)?;
            }
        }

        let target = writer.external.upgrade();
        let frame = target.as_ref().map(|queue| {
            (
                queue,
                queue.prepare(
                    &current.topology,
                    updates.iter().map(|item| &item.mutation),
                    new_bytes,
                ),
            )
        });

        StagedSlotUpdate::compact_cold_span(&mut updates)?;
        // Perform all fallible CoW page allocations BEFORE final deadline/cancel admission.
        let next_version = current
            .try_next(&self.memory, &mut updates, commit_now)
            .map_err(|_| IngressError::BudgetExceeded {
                scope: "process",
                limit: self.memory.limit(),
            })?;

        // Final authority recheck right before visibility: expiry/cancellation drops
        // `next_version` and `reservation` with zero observable mutation.
        #[cfg(ng_measurement)]
        let trace = mapping.map(MappingDeliveryTrace::publication);
        admit_check()?;

        // Single atomic publication point: readers never observe a partial cross-device update.
        let handoff = frame.map(|(queue, frame)| (queue, frame, Instant::now()));
        self.current.store(Arc::clone(&next_version));
        #[cfg(all(ng_measurement, unix))]
        if let Some(capture) = observation {
            capture.committed(&next_version, &ordinals, accepted_samples);
        }
        #[cfg(ng_measurement)]
        if let Some(mut trace) = trace {
            trace.published(
                &current,
                &next_version,
                &ordinals,
                commit_now.timestamp_millis(),
            );
        }
        reservation.commit();
        if let Some((queue, frame, admitted_at)) = handoff {
            queue.publish(
                frame,
                current.topology.activation_generation,
                next_version.version,
                admitted_at,
            );
        }

        if new_bytes >= old_bytes {
            self.logical_bytes
                .fetch_add(new_bytes - old_bytes, Ordering::AcqRel);
        } else {
            self.logical_bytes
                .fetch_sub(old_bytes - new_bytes, Ordering::AcqRel);
        }
        writer.feedback.publish(
            &next_version,
            updates.iter().map(|item| item.mutation.local_slot),
        );
        if let Some(proof) = writer.commissioning.as_mut() {
            proof.publish(&next_version, &ordinals, commit_now.timestamp_millis());
        }
        drop(writer);

        self.notify_updates(&next_version.topology, &updates);

        Ok(StateCommitReceipt {
            accepted_samples,
            changed_samples,
            #[cfg(ng_measurement)]
            changes,
        })
    }

    /// Bind to the owning forwarder without keeping a retired gateway alive.
    pub(super) fn bind_repair_bus(&self, bus: &Arc<SouthwardDataBus>) {
        self.repair_bus.get_or_init(|| Arc::downgrade(bus));
    }

    /// The pre-admitted mask keeps unrelated selections readable under writer
    /// contention. An overlapping loss still denies the complete frozen view.
    fn visible_version<T>(
        &self,
        index: u32,
        slots: &ObservationSlots,
        read: impl FnOnce(&Arc<DefaultStateVersion>) -> T,
    ) -> Option<T> {
        if self.has_pending_loss() {
            let current = self.current.load();
            let range = &current.topology.device(index)?.point_range;
            let unavailable = match slots {
                ObservationSlots::All => self.lost.intersects(range.clone()),
                ObservationSlots::Selected(offsets) => offsets.iter().any(|offset| {
                    range
                        .start
                        .checked_add(*offset)
                        .is_none_or(|local| local >= range.end || self.lost.contains(local))
                }),
            };
            if unavailable {
                return None;
            }
        }
        // A repair publishes the replacement before clearing its bit. Load after
        // the acquire above so the old Current page cannot follow a cleared bit.
        let current = self.current.load();
        Some(read(&current))
    }

    /// Verify the frozen selection against the published point keys and state.
    /// Semantic revision distinguishes a restored equal value from its pre-gap copy.
    /// A normal observation of the same semantic value can still complete in order.
    /// A busy writer or a concurrent loss transition needs another full
    /// validation. Only a stable result may admit or reject the selection.
    pub(crate) fn try_admit_points(
        &self,
        root: &SlotDirectorySnapshot,
        entries: &[Arc<CanonicalPointEntry>],
    ) -> Option<bool> {
        let writer = if self.has_pending_loss() {
            Some(self.write_lock.try_lock()?)
        } else {
            None
        };
        let current = self.current.load();
        let connected = self.connected_source.load();
        let Some(first) = entries.first() else {
            return Some(false);
        };
        let Some(device) = root.resolve_device(first.device_key) else {
            return Some(false);
        };
        let summary = |version: &DefaultStateVersion| {
            version
                .device_summary(device.local_device_idx as usize)
                .map(|s| s.last_loss_version)
        };
        let Some(loss) = summary(&current) else {
            return Some(false);
        };
        let valid = entries.iter().all(|entry| {
            let Some(point) = root.resolve_point(entry.point_key) else {
                return false;
            };
            if entry.device_key != device.key
                || point.device_key != entry.device_key
                || point.device_id != entry.device_id
                || point.point_id != entry.sample.point_id
                || point.channel_id != self.channel_id
                || point.activation_generation != current.activation_generation
                || point.fixed_scope != entry.scope
                || (writer.is_some() && self.lost.contains(point.local_slot))
            {
                return false;
            }
            let Some(slot) = current.tree.get(point.local_slot) else {
                return false;
            };
            let origin = slot.origin_epochs;
            (entry.context.last_loss_version == loss
                || current.tree.last_loss(point.local_slot) <= entry.context.last_loss_version)
                && slot.flags.freshness() == entry.sample.freshness
                && origin == (&entry.token.origin).into()
                && (entry.sample.freshness != Freshness::Current
                    || connected.as_ref().is_some_and(|source| {
                        origin.config_epoch == Some(source.config_epoch)
                            && origin.session_epoch == Some(source.session_epoch)
                    }))
        });
        if !valid || connected.as_deref() != self.connected_source.load().as_deref() {
            return Some(false);
        }
        if (writer.is_none() && self.has_pending_loss())
            || summary(&self.current.load()) != Some(loss)
        {
            return None;
        }
        Some(true)
    }

    /// A quarantined version is still valid for an earlier pinned reader, but
    /// cannot authorize a new projection, feedback decision, or northward send.
    pub(crate) fn has_pending_loss(&self) -> bool {
        self.pending_loss.load(Ordering::Acquire)
    }

    /// Retry from the forwarder or a new read or ingress boundary. Never wait behind a producer
    /// while holding a directory or route guard and never spin under pressure.
    pub(crate) fn repair_loss(&self) -> Result<(), IngressError> {
        if !self.has_pending_loss() {
            return Ok(());
        }
        let writer = self
            .write_lock
            .try_lock()
            .ok_or(IngressError::Unavailable)?;
        if self.has_pending_loss() {
            self.commit_freshness(
                FreshnessTargets {
                    writer,
                    lost: &self.lost,
                },
                Freshness::Stale,
                Utc::now(),
            )?;
        }
        Ok(())
    }

    /// Serialize loss registration with the observations it supersedes.
    pub(super) fn freshness_targets(&self) -> FreshnessTargets<'_> {
        FreshnessTargets {
            writer: self.write_lock.lock(),
            lost: &self.lost,
        }
    }

    /// Apply a session-wide transition to populated slots in one immutable version.
    pub(crate) fn apply_freshness_where(
        &self,
        freshness: Freshness,
        now: DateTime<Utc>,
        mut predicate: impl FnMut(SlotView<'_>) -> bool,
    ) -> Result<usize, IngressError> {
        let mut targets = self.freshness_targets();
        let current = self.current.load();
        let mut result = Ok(());
        current.tree.for_each_in_range(
            0..current.topology.point_count() as u32,
            |local_slot, slot| {
                if result.is_err() {
                    return;
                }
                if let Some(meta) = current.topology.point(local_slot) {
                    if predicate(SlotView { meta, slot }) && slot.flags.freshness() != freshness {
                        result = targets.insert(local_slot);
                    }
                }
            },
        );
        result?;
        let disposition = if self.has_pending_loss() {
            Freshness::Stale
        } else {
            freshness
        };
        self.commit_freshness(targets, disposition, now)
    }

    /// Repeated identities are set members only in the rejection path.
    pub(super) fn mark_slots_stale(
        &self,
        targets: FreshnessTargets<'_>,
        now: DateTime<Utc>,
    ) -> Result<usize, IngressError> {
        self.commit_freshness(targets, Freshness::Stale, now)
    }

    fn commit_freshness(
        &self,
        targets: FreshnessTargets<'_>,
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<usize, IngressError> {
        let mut writer = targets.writer;
        if writer.lost_count == 0 {
            return Ok(0);
        }
        let current = self.current.load();
        let capacity = |_| IngressError::BudgetExceeded {
            scope: "process",
            limit: self.memory.limit(),
        };
        let build = || {
            let mut mutations =
                Buffer::try_with_capacity(&self.memory, writer.lost_count).map_err(capacity)?;
            for (index, word) in self.lost.words.iter().enumerate() {
                let mut bits = word.load(Ordering::Relaxed);
                while bits != 0 {
                    let local_slot = (index * 64 + bits.trailing_zeros() as usize) as u32;
                    bits &= bits - 1;
                    let Some(slot) = current.tree.get(local_slot) else {
                        continue;
                    };
                    let (state, changed) = slot
                        .project_freshness(freshness, now)
                        .map_err(map_sample_rejection)?;
                    if changed {
                        mutations
                            .try_push_with(|| SlotMutation { local_slot, state })
                            .map_err(capacity)?;
                    }
                }
            }
            let next = if mutations.is_empty() {
                None
            } else {
                Some(
                    current
                        .try_next(&self.memory, &mut mutations, now)
                        .map_err(capacity)?,
                )
            };
            Ok::<_, IngressError>((mutations, next))
        };
        let (mutations, next) = match build() {
            Ok(commit) => commit,
            Err(error) => {
                let first = !self.pending_loss.swap(true, Ordering::AcqRel);
                writer.feedback.lost(|local| self.lost.contains(local));
                if first {
                    if let Some(bus) = self.repair_bus.get().and_then(Weak::upgrade) {
                        bus.request_repair();
                    }
                    if let Some(queue) = writer.external.upgrade() {
                        queue.record_gap();
                    }
                }
                return Err(error);
            }
        };
        if let Some(next) = &next {
            self.current.store(Arc::clone(next));
            writer
                .feedback
                .publish(next, mutations.iter().map(|item| item.local_slot));
        }
        self.lost.clear();
        writer.lost_count = 0;
        let repaired = self.pending_loss.swap(false, Ordering::AcqRel);
        drop(writer);
        if let Some(next) = next {
            self.notify_updates(&next.topology, &mutations);
        }
        if repaired {
            if let Some(bus) = self.repair_bus.get().and_then(Weak::upgrade) {
                bus.notify();
            }
        }
        Ok(mutations.len())
    }

    /// The page builder has already checked and ordered these descriptors.
    /// Feed their device-relative offsets directly into the existing dirty bitmaps.
    fn notify_updates<T: Borrow<SlotMutation>>(
        &self,
        topology: &ChannelTopologySnapshot,
        mut updates: &[T],
    ) {
        while let Some(first) = updates.first() {
            let device = &topology.devices
                [topology.points[first.borrow().local_slot as usize].local_device_idx as usize];
            let end = SlotMutation::device_prefix(updates, device.point_range.end);
            self.dirty_queue.mark_dirty(
                device.key,
                updates[..end]
                    .iter()
                    .map(|item| item.borrow().local_slot - device.point_range.start),
            );
            updates = &updates[end..];
        }
    }

    /// Atomically reset this channel's state to an empty snapshot on the current topology
    /// and release its logical retained-state charge.
    #[cfg(test)]
    pub(crate) fn clear_state(&self) -> StdResult<()> {
        let _writer = self.write_lock.lock();
        let current = self.current.load_full();
        let empty = ChannelStateVersion::try_empty(Arc::clone(&current.topology), &self.memory)?;
        self.current.store(empty);
        let released = self.logical_bytes.swap(0, Ordering::AcqRel);
        if released != 0 {
            self.global_logical_bytes
                .fetch_sub(released, Ordering::AcqRel);
            self.channel_retained_budget.release_logical(released);
        }
        Ok(())
    }

    /// Test helper: override one populated slot's semantic revision via an immutable CoW version.
    #[cfg(test)]
    pub(crate) fn set_slot_revision(
        &self,
        point_id: i32,
        revision: u64,
    ) -> Result<(), &'static str> {
        let _writer = self.write_lock.lock();
        let current = self.current.load_full();
        let view = current.slot_by_point_id(point_id).ok_or("missing slot")?;
        let mut next_state = view.slot.clone();
        next_state.revisions.semantic = revision;
        let next = current
            .try_next(
                &self.memory,
                &mut [SlotMutation {
                    local_slot: view.meta.local_slot,
                    state: next_state,
                }],
                Utc::now(),
            )
            .map_err(|_| "failed to allocate test version")?;
        self.current.store(next);
        Ok(())
    }
}

pub(crate) fn map_sample_rejection(reason: SampleRejection) -> IngressError {
    match reason {
        SampleRejection::RevisionExhausted => IngressError::RevisionExhausted,
        SampleRejection::ObsoleteGeneration => IngressError::ObsoleteGeneration,
        SampleRejection::ConflictingSource | SampleRejection::FreshnessSourceMismatch => {
            IngressError::InvalidSample {
                point_id: 0,
                reason: "conflicting source generation or freshness evidence",
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/southward/state_and_dirty_profile.rs"]
mod performance_profile;
