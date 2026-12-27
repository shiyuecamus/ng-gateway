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
    slots::ChannelTopologySnapshot,
    snapshot::{DefaultStateVersion, PreparedEmptyVersion, SlotView},
};
#[cfg(all(ng_measurement, unix))]
use super::commissioning_observation::Start;
use super::{
    ingress::capacity::{BatchReservation, ChannelRetainedBudget, RetainedStateQuotaOwner},
    observations::ObservationQueue,
};
#[cfg(ng_measurement)]
use crate::northward::mapped_delivery_observation::MappingDeliveryTrace;
use crate::{
    commissioning::verification::{capture::Recorder, output::Routes},
    control::feedback::tracking::{Watch, Watches},
};
use arc_swap::{ArcSwap, ArcSwapOption, Guard};
use chrono::{DateTime, Utc};
use ng_gateway_domain::domain::commissioning::verification::RunId;
use ng_gateway_models::{
    key::SnapshotScope,
    sample::{Freshness, PointSample},
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::ingress::{IngressError, IngressGeneration};
use parking_lot::Mutex;
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Weak,
    },
    time::Instant,
};
use uuid::Uuid;

/// Staged validated slot update awaiting atomic publication into [`ChannelStateStore`].
#[derive(Debug)]
pub(crate) struct StagedSlotUpdate {
    /// Channel-local dense slot offset.
    pub(crate) local_slot: u32,
    /// Channel-local dense device offset.
    pub(crate) local_device_idx: u32,
    /// Database point identifier.
    #[cfg(ng_measurement)]
    pub(crate) point_id: i32,
    /// Fully projected replacement slot state.
    pub(crate) next_state: SlotState,
    /// Previously charged logical bytes in the current version (`0` if newly populated).
    pub(crate) old_logical_bytes: usize,
    /// Newly charged logical bytes for `next_state`.
    pub(crate) new_logical_bytes: usize,
    /// True if semantic state changed compared to the previous version.
    pub(crate) semantic_changed: bool,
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
    pub(crate) changes: Vec<CommittedChangeRecord>,
}

#[derive(Default)]
struct Consumers {
    external: Weak<ObservationQueue>,
    commissioning: Option<Recorder>,
    feedback: Watches,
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
        if let Some(queue) = mem::take(&mut *owner).external.upgrade() {
            queue.close();
        }
    }

    /// Enroll all requested feedback paths just before the effective operation.
    pub(crate) fn begin_feedback(&self, watches: Vec<Watch>) -> bool {
        let mut owner = self.write_lock.lock();
        owner.feedback.arm(&self.current.load(), watches)
    }

    pub(crate) fn holds_feedback(&self, operation: Uuid, slot: u32) -> bool {
        self.write_lock.lock().feedback.has(operation, slot)
    }

    pub(crate) fn take_feedback(&self, operation: Uuid, slot: u32, forced: bool) -> Option<Watch> {
        self.write_lock
            .lock()
            .feedback
            .take(operation, slot, forced)
    }

    /// Installing a window and publishing a sample share the exact same boundary.
    pub(crate) fn arm(&self, recorder: Recorder, routes: Option<Arc<Routes>>) -> bool {
        let mut writer = self.write_lock.lock();
        if writer.commissioning.is_some() {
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
        let version = self.current.load().extend(topology, &self.memory)?;
        Ok(Self {
            channel_id: self.channel_id,
            memory: self.memory.clone(),
            current: ArcSwap::from(version),
            connected_source: ArcSwapOption::new(self.connected_source.load_full()),
            write_lock: Mutex::new(Consumers::default()),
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
        let initial = prepared.into_version(topology)?;
        Ok(Self {
            channel_id,
            memory,
            current: ArcSwap::from(initial),
            connected_source: ArcSwapOption::empty(),
            write_lock: Mutex::new(Consumers::default()),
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
        let initial = ChannelStateVersion::try_empty(topology, &memory)?;
        Ok(Self {
            channel_id,
            memory,
            current: ArcSwap::from(initial),
            connected_source: ArcSwapOption::empty(),
            write_lock: Mutex::new(Consumers::default()),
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
        if updates.is_empty() {
            admit_check()?;
            return Ok(StateCommitReceipt {
                accepted_samples: 0,
                changed_samples: 0,
                #[cfg(ng_measurement)]
                changes: Vec::new(),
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
        let mut touched_devices: Vec<u32> = Vec::with_capacity(accepted_samples);
        let mut mutations = Vec::with_capacity(accepted_samples);
        #[cfg(ng_measurement)]
        let mut changes = if record_changes {
            Vec::with_capacity(changed_samples)
        } else {
            Vec::new()
        };

        // Group dirty relative offsets by local_device_idx for O(dirty) DirtyQueue updates.
        let mut dirty_pairs: Vec<(u32, u32)> = Vec::with_capacity(accepted_samples);

        for mut item in updates.drain(..) {
            if item.semantic_changed {
                item.next_state.state_changed_at = commit_now;
                #[cfg(ng_measurement)]
                if record_changes {
                    let uint16_value = match item.next_state.value {
                        SlotValue::UInt16(v) => Some(v),
                        _ => None,
                    };
                    changes.push(CommittedChangeRecord {
                        point_id: item.point_id,
                        uint16_value,
                    });
                }
            }
            touched_devices.push(item.local_device_idx);
            if let Some(dev_meta) = current.topology.device(item.local_device_idx) {
                if let Some(rel) = dev_meta.relative_offset(item.local_slot) {
                    dirty_pairs.push((item.local_device_idx, rel));
                }
            }
            mutations.push(SlotMutation {
                local_slot: item.local_slot,
                state: item.next_state,
            });
        }
        touched_devices.sort_unstable();
        touched_devices.dedup();

        let target = writer.external.upgrade();
        let frame = target.as_ref().map(|queue| {
            (
                queue,
                queue.prepare(&current.topology, &mutations, new_bytes),
            )
        });

        // Perform all fallible CoW page allocations BEFORE final deadline/cancel admission.
        let next_version = current
            .try_next(&self.memory, mutations, &touched_devices, commit_now)
            .map_err(|_| IngressError::BudgetExceeded {
                scope: "process",
                limit: self.memory.limit(),
            })?;

        // Final authority recheck right before visibility: expiry/cancellation drops
        // `next_version` and `reservation` with zero observable mutation.
        #[cfg(ng_measurement)]
        let trace = MappingDeliveryTrace::active().map(MappingDeliveryTrace::publication);
        admit_check()?;

        // Single atomic publication point: readers never observe a partial cross-device update.
        let handoff = frame.map(|(queue, frame)| (queue, frame, Instant::now()));
        self.current.store(Arc::clone(&next_version));
        #[cfg(all(ng_measurement, unix))]
        if let Some(capture) = observation {
            capture.committed(&next_version, &dirty_pairs, accepted_samples);
        }
        #[cfg(ng_measurement)]
        if let Some(mut trace) = trace {
            trace.published(
                &current,
                &next_version,
                &dirty_pairs,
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
        writer.feedback.publish(&next_version, &dirty_pairs);
        if let Some(proof) = writer.commissioning.as_mut() {
            proof.publish(&next_version, &dirty_pairs, commit_now.timestamp_millis());
        }
        drop(writer);

        self.notify_dirty_pairs(&next_version.topology, &mut dirty_pairs);

        Ok(StateCommitReceipt {
            accepted_samples,
            changed_samples,
            #[cfg(ng_measurement)]
            changes,
        })
    }

    /// Atomically apply a freshness transition across selected slots matching `predicate`.
    ///
    /// Fails closed if any matched slot would overflow its semantic revision counter or
    /// if physical memory cannot admit the replacement CoW pages.
    pub(crate) fn apply_freshness_where(
        &self,
        freshness: Freshness,
        now: DateTime<Utc>,
        mut predicate: impl FnMut(SlotView<'_>) -> bool,
    ) -> Result<usize, IngressError> {
        let mut writer = self.write_lock.lock();
        let current = self.current.load_full();
        let point_count = current.topology.point_count() as u32;
        let mut mutations = Vec::new();
        let mut touched_devices: Vec<u32> = Vec::new();
        let mut dirty_pairs: Vec<(u32, u32)> = Vec::new();
        let mut rejection = None;

        current
            .tree
            .for_each_in_range(0..point_count, |local_slot, slot| {
                if rejection.is_some() {
                    return;
                }
                let Some(meta) = current.topology.point(local_slot) else {
                    return;
                };
                let view = SlotView { meta, slot };
                if !predicate(view) {
                    return;
                }
                match slot.project_freshness(freshness, now) {
                    Ok((next_state, changed)) => {
                        if changed {
                            touched_devices.push(meta.local_device_idx);
                            if let Some(dev) = current.topology.device(meta.local_device_idx) {
                                if let Some(rel) = dev.relative_offset(local_slot) {
                                    dirty_pairs.push((meta.local_device_idx, rel));
                                }
                            }
                            mutations.push(SlotMutation {
                                local_slot,
                                state: next_state,
                            });
                        }
                    }
                    Err(err) => {
                        rejection = Some(err);
                    }
                }
            });

        if let Some(err) = rejection {
            return Err(map_sample_rejection(err));
        }
        if mutations.is_empty() {
            return Ok(0);
        }

        touched_devices.sort_unstable();
        touched_devices.dedup();
        let changed = mutations.len();
        let next_version = current
            .try_next(&self.memory, mutations, &touched_devices, now)
            .map_err(|_| IngressError::BudgetExceeded {
                scope: "process",
                limit: self.memory.limit(),
            })?;
        self.current.store(Arc::clone(&next_version));
        writer.feedback.publish(&next_version, &dirty_pairs);
        drop(writer);

        self.notify_dirty_pairs(&next_version.topology, &mut dirty_pairs);
        Ok(changed)
    }

    /// Atomically mark a specific list of `local_slot`s stale if their current state matches.
    pub(crate) fn mark_slots_stale(
        &self,
        local_slots: &[u32],
        now: DateTime<Utc>,
        mut filter: impl FnMut(SlotView<'_>) -> bool,
    ) -> Result<usize, IngressError> {
        if local_slots.is_empty() {
            return Ok(0);
        }
        let mut writer = self.write_lock.lock();
        let current = self.current.load_full();
        let mut mutations = Vec::new();
        let mut touched_devices: Vec<u32> = Vec::new();
        let mut dirty_pairs: Vec<(u32, u32)> = Vec::new();

        for &local_slot in local_slots {
            let Some(view) = current.slot_by_local(local_slot) else {
                continue;
            };
            if !filter(view) {
                continue;
            }
            let (next_state, changed) = view
                .slot
                .project_freshness(Freshness::Stale, now)
                .map_err(map_sample_rejection)?;
            if changed {
                let dev_idx = view.meta.local_device_idx;
                touched_devices.push(dev_idx);
                if let Some(dev) = current.topology.device(dev_idx) {
                    if let Some(rel) = dev.relative_offset(local_slot) {
                        dirty_pairs.push((dev_idx, rel));
                    }
                }
                mutations.push(SlotMutation {
                    local_slot,
                    state: next_state,
                });
            }
        }

        if mutations.is_empty() {
            return Ok(0);
        }

        touched_devices.sort_unstable();
        touched_devices.dedup();
        let changed = mutations.len();
        let next_version = current
            .try_next(&self.memory, mutations, &touched_devices, now)
            .map_err(|_| IngressError::BudgetExceeded {
                scope: "process",
                limit: self.memory.limit(),
            })?;
        self.current.store(Arc::clone(&next_version));
        writer.feedback.publish(&next_version, &dirty_pairs);
        drop(writer);

        self.notify_dirty_pairs(&next_version.topology, &mut dirty_pairs);
        Ok(changed)
    }

    /// Notify [`DirtyQueue`] per touched device with sorted, deduplicated relative point offsets.
    fn notify_dirty_pairs(
        &self,
        topology: &ChannelTopologySnapshot,
        dirty_pairs: &mut Vec<(u32, u32)>,
    ) {
        if dirty_pairs.is_empty() {
            return;
        }
        dirty_pairs.sort_unstable();
        dirty_pairs.dedup();
        let mut cursor = 0usize;
        let mut offsets_buf = Vec::new();
        while cursor < dirty_pairs.len() {
            let dev_idx = dirty_pairs[cursor].0;
            offsets_buf.clear();
            while cursor < dirty_pairs.len() && dirty_pairs[cursor].0 == dev_idx {
                offsets_buf.push(dirty_pairs[cursor].1);
                cursor += 1;
            }
            if let Some(dev_meta) = topology.device(dev_idx) {
                self.dirty_queue.mark_dirty(dev_meta.key, &offsets_buf);
            }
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
                vec![SlotMutation {
                    local_slot: view.meta.local_slot,
                    state: next_state,
                }],
                &[view.meta.local_device_idx],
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
