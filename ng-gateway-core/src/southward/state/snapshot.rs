//! Immutable per-channel state versions and zero-copy borrowed slot views.
//!
//! Readers obtain wait-free snapshots via `ArcSwap::load()` (short synchronous
//! projections) or `ArcSwap::load_full()` (owned handles crossing async or task
//! boundaries). Physical memory for every version, device summary array, branch
//! node, and leaf page stays charged to `ByteBudget` until the final reader drops.

use super::{
    directory::{SlotMutation, StateTree, DEFAULT_BRANCH_FANOUT},
    pages::{SlotState, DEFAULT_PAGE_SIZE},
    slots::{ChannelTopologySnapshot, DeviceSlotMeta, PointStaticMeta},
};
#[cfg(ng_measurement)]
use crate::dirty_observation;
use crate::{northward::canonical_batch::CanonicalSampleBatch, southward::NGSouthwardManager};
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    error::{NGError, NGResult},
    ports::observation::{
        DeviceObservation, DeviceProjection, ObservationBinding, ObservationCursor,
        ObservationFilter, ObservationSlots, ObservedDeviceState, ObservedSampleVisitor,
        RuntimeObservationPort,
    },
};
use ng_gateway_models::{
    generation::ActivationGeneration,
    key::SnapshotScope,
    sample::{Freshness, PointSample},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::southward::types::{DeviceState, ReportType};
#[cfg(test)]
use std::collections::HashMap;
use std::{
    alloc::Layout,
    array,
    borrow::BorrowMut,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    ops::ControlFlow,
    sync::{atomic::AtomicU64, Arc},
};

/// Default concrete channel state version (`32`-way branch fanout, `64`-point leaf pages).
pub(crate) type DefaultStateVersion = ChannelStateVersion<DEFAULT_BRANCH_FANOUT, DEFAULT_PAGE_SIZE>;

/// Bounded repair projection. Empty positions still advance the cursor.
pub(crate) struct SnapshotFragment {
    pub(crate) batch: Option<Arc<CanonicalSampleBatch>>,
    pub(crate) next: Option<u32>,
}

/// Revision token captured atomically with its corresponding sample projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SnapshotRevision {
    /// Active namespace scope of the point sample.
    pub(crate) scope: SnapshotScope,
    /// Database point identifier.
    pub(crate) point_id: i32,
    /// Semantic revision counter.
    pub(crate) revision: u64,
    /// Observation revision counter (`0` for `ReportType::Change`, cadence for `ReportType::Always`).
    pub(crate) observation_revision: u64,
}

/// Per-device version and timestamp summary stored inside one [`ChannelStateVersion`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DeviceVersionSummary {
    /// Last published loss boundary. Ordinary updates keep the prior cut.
    pub(crate) last_loss_version: u64,
    /// Channel state version at which this device was last updated (`0` = never updated).
    pub(crate) version: u64,
    /// Wall clock of the most recent update touching this device.
    pub(crate) last_update: DateTime<Utc>,
    /// True once at least one slot of this device has been populated.
    pub(crate) has_data: bool,
}

impl Default for DeviceVersionSummary {
    fn default() -> Self {
        Self {
            version: 0,
            last_loss_version: 0,
            last_update: DateTime::<Utc>::UNIX_EPOCH,
            has_data: false,
        }
    }
}

/// Zero-copy borrowed view pairing static activation metadata with live slot state.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SlotView<'a> {
    /// Immutable point metadata from the channel activation snapshot.
    pub(crate) meta: &'a PointStaticMeta,
    /// Immutable slot state inside the leaf page of a pinned [`ChannelStateVersion`].
    pub(crate) slot: &'a SlotState,
}

impl<'a> SlotView<'a> {
    /// Materialize a complete `PointSample` without copying `String`/`Binary` buffers.
    pub(crate) fn to_point_sample(self) -> PointSample {
        self.slot.to_point_sample(self.meta)
    }

    /// Charge the consumer's receiving lease before handing out an owned `PointSample`.
    pub(crate) fn receive_point(&self, receiving: &DataLease) -> NGResult<PointSample> {
        let sample = self.to_point_sample();
        let retained = sample.retained_heap_bytes().ok_or(NGError::DataAdmission)?;
        receiving
            .grow(retained)
            .map_err(|_| NGError::DataAdmission)?;
        Ok(sample)
    }

    /// Build a `SnapshotRevision` using the channel's reporting policy.
    pub(crate) fn revision_for(&self, report_type: ReportType) -> SnapshotRevision {
        SnapshotRevision {
            scope: self.slot.flags.scope(),
            point_id: self.meta.point_id,
            revision: self.slot.revisions.semantic,
            observation_revision: if matches!(report_type, ReportType::Always) {
                self.slot.revisions.observation
            } else {
                0
            },
        }
    }
}

struct DeviceTouch {
    index: u32,
    lost: bool,
}

const SUMMARY_PAGE_SIZE: usize = 64;
const SUMMARY_BRANCH_FANOUT: usize = 64;
const DEVICES_PER_SUMMARY_BRANCH: usize = SUMMARY_PAGE_SIZE * SUMMARY_BRANCH_FANOUT;

/// Fixed-size leaf page of per-device version summaries (64 devices, budgeted via `Shared`).
#[derive(Clone, Debug)]
struct SummaryLeaf {
    entries: [DeviceVersionSummary; SUMMARY_PAGE_SIZE],
}

impl Default for SummaryLeaf {
    fn default() -> Self {
        Self {
            entries: [DeviceVersionSummary::default(); SUMMARY_PAGE_SIZE],
        }
    }
}

/// Branch node indexing up to 64 [`SummaryLeaf`] pages (4,096 devices per branch).
#[derive(Clone, Debug)]
struct SummaryBranch {
    leaves: [Option<Shared<SummaryLeaf>>; SUMMARY_BRANCH_FANOUT],
}

impl Default for SummaryBranch {
    fn default() -> Self {
        Self {
            leaves: array::from_fn(|_| None),
        }
    }
}

/// 2-level sparse copy-on-write device summary tree.
///
/// Unpopulated branches/leaves remain `None` (zero memory at activation), and updating
/// 1 device in a 100,000-device channel copies only 1 leaf (64 entries) + 1 branch + root,
/// achieving O(1) sparse update cost instead of copying the full `channel_devices` array.
#[derive(Clone, Debug)]
pub(crate) struct DeviceSummaryTree {
    device_count: usize,
    branches: Option<Shared<[Option<Shared<SummaryBranch>>]>>,
}

impl DeviceSummaryTree {
    /// Construct an empty summary tree covering `device_count` devices with zero page allocations.
    fn empty(device_count: usize) -> Self {
        Self {
            device_count,
            branches: None,
        }
    }

    /// Look up the version summary for `local_device_idx` in O(1).
    pub(crate) fn get(&self, local_device_idx: usize) -> Option<DeviceVersionSummary> {
        if local_device_idx >= self.device_count {
            return None;
        }
        let Some(root) = &self.branches else {
            return Some(DeviceVersionSummary::default());
        };
        let branch_idx = local_device_idx / DEVICES_PER_SUMMARY_BRANCH;
        let leaf_idx = (local_device_idx / SUMMARY_PAGE_SIZE) % SUMMARY_BRANCH_FANOUT;
        let offset = local_device_idx % SUMMARY_PAGE_SIZE;
        let summary = root
            .get(branch_idx)
            .and_then(Option::as_ref)
            .and_then(|branch| branch.leaves[leaf_idx].as_ref())
            .map_or_else(DeviceVersionSummary::default, |leaf| leaf.entries[offset]);
        Some(summary)
    }

    /// Apply CoW updates only to branches and 64-device leaves touched by `touched_local_devices`.
    fn try_update(
        &self,
        budget: &ByteBudget,
        touched_local_devices: &[DeviceTouch],
        version: u64,
        now: DateTime<Utc>,
    ) -> StdResult<Self> {
        if self.device_count == 0 || touched_local_devices.is_empty() {
            return Ok(self.clone());
        }
        // All publishers supply ordered, distinct device ordinals. Reject an
        // inconsistent projection before allocating a replacement summary.
        let indices = touched_local_devices;
        if indices
            .last()
            .is_some_and(|end| end.index as usize >= self.device_count)
            || indices.windows(2).any(|w| w[0].index >= w[1].index)
        {
            return Err(StdErrorKind::InvalidInput.into());
        }

        let branch_count = self.device_count.div_ceil(DEVICES_PER_SUMMARY_BRANCH);
        let mut next_root = Buffer::try_new(budget, branch_count, |idx| {
            self.branches
                .as_ref()
                .and_then(|root| root.get(idx))
                .and_then(Option::as_ref)
                .cloned()
        })?;

        let mut cursor = 0usize;
        while cursor < indices.len() {
            let branch_idx = indices[cursor].index as usize / DEVICES_PER_SUMMARY_BRANCH;
            let mut next_branch = next_root[branch_idx]
                .as_ref()
                .map(|branch| (**branch).clone())
                .unwrap_or_default();
            while cursor < indices.len()
                && indices[cursor].index as usize / DEVICES_PER_SUMMARY_BRANCH == branch_idx
            {
                let leaf_idx =
                    (indices[cursor].index as usize / SUMMARY_PAGE_SIZE) % SUMMARY_BRANCH_FANOUT;
                let mut next_leaf = next_branch.leaves[leaf_idx]
                    .as_ref()
                    .map(|leaf| (**leaf).clone())
                    .unwrap_or_default();
                while cursor < indices.len()
                    && indices[cursor].index as usize / DEVICES_PER_SUMMARY_BRANCH == branch_idx
                    && (indices[cursor].index as usize / SUMMARY_PAGE_SIZE) % SUMMARY_BRANCH_FANOUT
                        == leaf_idx
                {
                    let offset = indices[cursor].index as usize % SUMMARY_PAGE_SIZE;
                    let entry = &mut next_leaf.entries[offset];
                    entry.version = version;
                    entry.last_update = now;
                    entry.has_data = true;
                    if indices[cursor].lost {
                        entry.last_loss_version = version;
                    }
                    cursor += 1;
                }
                next_branch.leaves[leaf_idx] = Some(Shared::try_new(budget, || next_leaf)?);
            }
            next_root[branch_idx] = Some(Shared::try_new(budget, || next_branch)?);
        }

        let shared_root = Shared::try_new(budget, || next_root)?.map(|buf| &buf[..]);
        Ok(Self {
            device_count: self.device_count,
            branches: Some(shared_root),
        })
    }
}

/// Immutable point-in-time snapshot of one channel's entire authoritative state.
///
/// Field drop order ensures `tree` and `device_summaries` drop before `_version_lease`.
#[derive(Debug)]
pub(crate) struct ChannelStateVersion<
    const F: usize = DEFAULT_BRANCH_FANOUT,
    const P: usize = DEFAULT_PAGE_SIZE,
> {
    /// Owning channel identifier.
    pub(crate) channel_id: i32,
    /// Strictly monotonic configuration activation generation.
    pub(crate) activation_generation: ActivationGeneration,
    /// Strictly monotonic commit version within this activation (`0` = empty initial state).
    pub(crate) version: u64,
    /// Wall clock of the commit that produced this version.
    pub(crate) last_update: DateTime<Utc>,
    /// Immutable topology metadata for this channel activation.
    pub(crate) topology: Arc<ChannelTopologySnapshot>,
    /// Structural-sharing state tree covering all configured points in this channel.
    pub(crate) tree: StateTree<F, P>,
    /// Sparse CoW per-device version summary tree indexed by `local_device_idx`.
    pub(crate) device_summaries: DeviceSummaryTree,
    /// Last field: covers `Arc<Self>` control block and struct footprint in `ByteBudget`.
    _version_lease: ByteLease,
}

impl<const F: usize, const P: usize> ChannelStateVersion<F, P> {
    /// Construct the initial empty version (`version = 0`) for a newly activated channel.
    #[cfg(test)]
    pub(crate) fn try_empty(
        topology: Arc<ChannelTopologySnapshot>,
        budget: &ByteBudget,
    ) -> StdResult<Arc<Self>> {
        let count = topology.device_count();
        let lease = reserve_version_lease::<F, P>(budget)?;
        let capacity = u32::try_from(topology.point_count()).unwrap_or(u32::MAX);
        Ok(Arc::new(Self {
            channel_id: topology.channel_id,
            activation_generation: topology.activation_generation,
            version: 0,
            last_update: Utc::now(),
            topology,
            tree: StateTree::empty(capacity),
            device_summaries: DeviceSummaryTree::empty(count),
            _version_lease: lease,
        }))
    }

    /// Retained values keep their actual timestamps, sample revisions and origin.
    /// A new activation is a new cursor domain; adding slots is not an observation.
    pub(super) fn extend(
        &self,
        topology: Arc<ChannelTopologySnapshot>,
        budget: &ByteBudget,
    ) -> StdResult<Arc<Self>> {
        if self.channel_id != topology.channel_id
            || self.topology.device_count() != topology.device_count()
            || self
                .topology
                .devices
                .iter()
                .zip(topology.devices.iter())
                .any(|(old, new)| {
                    old.device_id != new.device_id
                        || old.device_name != new.device_name
                        || old.local_device_idx != new.local_device_idx
                })
        {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let mut suffix = true;
        for old in &self.topology.points {
            let new = topology
                .point_by_id(old.point_id)
                .ok_or(StdErrorKind::InvalidInput)?;
            if old.point_key != new.point_key
                || old.device_id != new.device_id
                || old.point_type != new.point_type
                || old.logical_data_type != new.logical_data_type
                || old.fixed_scope != new.fixed_scope
                || old.feedback_basis != new.feedback_basis
            {
                return Err(StdErrorKind::InvalidInput.into());
            }
            suffix &= old.local_slot == new.local_slot;
        }
        let capacity =
            u32::try_from(topology.point_count()).map_err(|_| StdErrorKind::InvalidInput)?;
        let lease = reserve_version_lease::<F, P>(budget)?;
        let tree = if let Some(shared) = self.tree.extend_capacity(capacity).filter(|_| suffix) {
            shared
        } else {
            // Device offsets may move when telemetry is appended before attributes.
            let count = self.topology.point_count();
            let mut retained = Buffer::try_with_capacity(budget, count)?;
            for old in &self.topology.points {
                if let Some(state) = self.tree.get(old.local_slot) {
                    let local_slot = topology
                        .local_slot_by_id(old.point_id)
                        .ok_or(StdErrorKind::InvalidInput)?;
                    retained.try_push_with(|| SlotMutation {
                        local_slot,
                        state: state.clone(),
                    })?;
                }
            }
            StateTree::empty(capacity).apply_batch(
                budget,
                &mut retained,
                self.last_update.timestamp_nanos_opt().unwrap_or(0),
            )?
        };
        Ok(Arc::new(Self {
            channel_id: self.channel_id,
            activation_generation: topology.activation_generation,
            version: self.version,
            last_update: self.last_update,
            topology,
            tree,
            device_summaries: self.device_summaries.clone(),
            _version_lease: lease,
        }))
    }

    /// Build a successor immutable version by applying `mutations` atomically under `budget`.
    ///
    /// Fails closed with zero mutation to `self` if `budget` cannot admit all new pages,
    /// branch nodes, touched summary pages, and version control metadata.
    pub(crate) fn try_next<T: BorrowMut<SlotMutation>>(
        &self,
        budget: &ByteBudget,
        mutations: &mut [T],
        now: DateTime<Utc>,
    ) -> StdResult<Arc<Self>> {
        let next_version = self
            .version
            .checked_add(1)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut any_loss = false;
        for mutation in mutations.iter_mut() {
            let state = &mut mutation.borrow_mut().state;
            state.last_channel_version = next_version;
            any_loss |= state.flags.freshness() != Freshness::Current;
        }
        let accepted_ns = now.timestamp_nanos_opt().unwrap_or(0);
        let version_lease = reserve_version_lease::<F, P>(budget)?;
        let next_tree = self.tree.apply_batch(budget, mutations, accepted_ns)?;
        // The page builder leaves the descriptors in ascending Slot order. Read each
        // contiguous device range once instead of sorting a second per-point list.
        let mut touched =
            Buffer::try_with_capacity(budget, mutations.len().min(self.topology.device_count()))?;
        let mut rest = &mutations[..];
        while let Some(first) = rest.first() {
            let index = self
                .topology
                .point(first.borrow().local_slot)
                .ok_or(StdErrorKind::InvalidInput)?
                .local_device_idx;
            let device = self
                .topology
                .device(index)
                .ok_or(StdErrorKind::InvalidInput)?;
            if !device.point_range.contains(&first.borrow().local_slot) {
                return Err(StdErrorKind::InvalidInput.into());
            }
            let count = SlotMutation::device_prefix(rest, device.point_range.end);
            // The normal Current-only path needs no per-point history scan.
            let lost = any_loss
                && rest[..count].iter().any(|update| {
                    let local = update.borrow().local_slot;
                    next_tree.get(local).is_some_and(|next| {
                        next.flags.freshness() != Freshness::Current
                            && self.tree.get(local).is_some_and(|previous| {
                                previous.flags.freshness() == Freshness::Current
                            })
                    })
                });
            touched.try_push_with(|| DeviceTouch { index, lost })?;
            rest = &rest[count..];
        }
        let device_summaries =
            self.device_summaries
                .try_update(budget, &touched, next_version, now)?;
        Ok(Arc::new(Self {
            channel_id: self.channel_id,
            activation_generation: self.activation_generation,
            version: next_version,
            last_update: now,
            topology: Arc::clone(&self.topology),
            tree: next_tree,
            device_summaries,
            _version_lease: version_lease,
        }))
    }

    /// Look up one populated slot by channel-local dense offset.
    pub(crate) fn slot_by_local(&self, local_slot: u32) -> Option<SlotView<'_>> {
        let meta = self.topology.point(local_slot)?;
        let slot = self.tree.get(local_slot)?;
        Some(SlotView { meta, slot })
    }

    /// Look up one populated slot by database `point_id`.
    pub(crate) fn slot_by_point_id(&self, point_id: i32) -> Option<SlotView<'_>> {
        let local = self.topology.local_slot_by_id(point_id)?;
        self.slot_by_local(local)
    }

    /// Visit every populated slot of `device_id` in ascending `local_slot` order.
    pub(crate) fn for_each_device_slot(&self, device_id: i32, mut visit: impl FnMut(SlotView<'_>)) {
        let Some(dev) = self.topology.device_by_id(device_id) else {
            return;
        };
        self.tree
            .for_each_in_range(dev.point_range.clone(), |local_slot, slot| {
                if let Some(meta) = self.topology.point(local_slot) {
                    visit(SlotView { meta, slot });
                }
            });
    }

    /// Borrow the summary record for one channel-local device index.
    pub(crate) fn device_summary(&self, local_device_idx: usize) -> Option<DeviceVersionSummary> {
        self.device_summaries.get(local_device_idx)
    }
}

/// Pre-reserved physical backing for an empty initial [`DefaultStateVersion`].
///
/// Acquired during activation preparation so final topology installation is
/// infallible with respect to memory admission.
pub(crate) struct PreparedEmptyVersion {
    version_lease: ByteLease,
    lost: Buffer<AtomicU64>,
}

impl PreparedEmptyVersion {
    /// Reserve exact physical backing for one initial empty channel version header.
    pub(crate) fn try_new(budget: &ByteBudget, points: usize) -> StdResult<Self> {
        let version_lease =
            reserve_version_lease::<DEFAULT_BRANCH_FANOUT, DEFAULT_PAGE_SIZE>(budget)?;
        Ok(Self {
            version_lease,
            lost: Buffer::try_new(budget, points.div_ceil(64), |_| AtomicU64::new(0))?,
        })
    }

    /// Finalize into an immutable empty [`DefaultStateVersion`] without further allocation.
    pub(crate) fn into_version(
        self,
        topology: Arc<ChannelTopologySnapshot>,
    ) -> StdResult<(Arc<DefaultStateVersion>, Buffer<AtomicU64>)> {
        if self.lost.len() != topology.point_count().div_ceil(64) {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let device_count = topology.device_count();
        let capacity = u32::try_from(topology.point_count()).unwrap_or(u32::MAX);
        Ok((
            Arc::new(ChannelStateVersion {
                channel_id: topology.channel_id,
                activation_generation: topology.activation_generation,
                version: 0,
                last_update: Utc::now(),
                topology,
                tree: StateTree::empty(capacity),
                device_summaries: DeviceSummaryTree::empty(device_count),
                _version_lease: self.version_lease,
            }),
            self.lost,
        ))
    }
}

fn reserve_version_lease<const F: usize, const P: usize>(
    budget: &ByteBudget,
) -> StdResult<ByteLease> {
    let bytes = Layout::new::<[usize; 2]>()
        .extend(Layout::new::<ChannelStateVersion<F, P>>())
        .map(|(layout, _)| layout.pad_to_align().size())
        .map_err(|_| StdErrorKind::OutOfMemory)?;
    budget
        .reserve(bytes)
        .ok_or_else(|| StdErrorKind::OutOfMemory.into())
}

/// Owned, zero-copy device state view pinned to one immutable [`DefaultStateVersion`].
///
/// Cloning this handle increments only one `Arc` reference count without copying any
/// point data; dropping it releases physical CoW page credit if no other reader holds
/// that version.
#[derive(Clone, Debug)]
pub struct DeviceStateSnapshot {
    version: Arc<DefaultStateVersion>,
    local_device_idx: u32,
}

impl DeviceStateSnapshot {
    /// Construct a device view if `device_id` exists in `version` and has at least one sample.
    pub(crate) fn from_version(version: Arc<DefaultStateVersion>, device_id: i32) -> Option<Self> {
        let local_device_idx = version.topology.local_device_by_id(device_id)?;
        let summary = version.device_summaries.get(local_device_idx as usize)?;
        if !summary.has_data {
            return None;
        }
        Some(Self {
            version,
            local_device_idx,
        })
    }

    fn device_meta(&self) -> Option<&DeviceSlotMeta> {
        self.version.topology.device(self.local_device_idx)
    }

    /// Database device identifier.
    pub fn device_id(&self) -> i32 {
        self.device_meta().map_or(0, |meta| meta.device_id)
    }

    /// Immutable device name.
    pub fn device_name(&self) -> &str {
        self.device_meta()
            .map_or("", |meta| meta.device_name.as_ref())
    }

    /// Monotonic configuration activation generation owning this snapshot.
    pub fn activation_generation(&self) -> ActivationGeneration {
        self.version.activation_generation
    }

    /// Monotonic commit version of the channel snapshot.
    pub fn version(&self) -> u64 {
        self.version
            .device_summaries
            .get(self.local_device_idx as usize)
            .map_or(self.version.version, |summary| summary.version)
    }

    /// Timestamp of the last committed update touching this device.
    pub fn last_update(&self) -> DateTime<Utc> {
        self.version
            .device_summaries
            .get(self.local_device_idx as usize)
            .map_or(self.version.last_update, |summary| summary.last_update)
    }

    /// Borrow one populated point slot belonging to this device.
    pub(crate) fn point(&self, point_id: i32) -> Option<SlotView<'_>> {
        let dev = self.device_meta()?;
        let local = self.version.topology.local_slot_by_id(point_id)?;
        if local < dev.point_range.start || local >= dev.point_range.end {
            return None;
        }
        self.version.slot_by_local(local)
    }

    /// Materialize one complete `PointSample` for `point_id`.
    pub fn sample(&self, point_id: i32) -> Option<PointSample> {
        self.point(point_id).map(|view| view.to_point_sample())
    }

    /// Count populated points currently stored in `scope`.
    pub fn scope_count(&self, scope: SnapshotScope) -> usize {
        let mut count = 0usize;
        self.for_each_in_scope(scope, |_| count += 1);
        count
    }

    /// Count populated telemetry points.
    pub fn telemetry_count(&self) -> usize {
        self.scope_count(SnapshotScope::Telemetry)
    }

    /// Visit every populated point in `scope`.
    pub(crate) fn for_each_in_scope(
        &self,
        scope: SnapshotScope,
        mut visit: impl FnMut(SlotView<'_>),
    ) {
        let Some(dev) = self.device_meta() else {
            return;
        };
        let range = if scope == SnapshotScope::Telemetry {
            dev.telemetry_range.clone()
        } else {
            dev.attribute_range.clone()
        };
        self.version
            .tree
            .for_each_in_range(range, |local_slot, slot| {
                if slot.flags.scope() == scope {
                    if let Some(meta) = self.version.topology.point(local_slot) {
                        visit(SlotView { meta, slot });
                    }
                }
            });
    }
}

/// Materialized point entry for unit-test assertions against immutable state versions.
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct TestPointEntry {
    pub(crate) sample: PointSample,
    pub(crate) revision: u64,
    pub(crate) observation_revision: u64,
    pub(crate) last_observed_ms: u64,
}

#[cfg(test)]
impl DeviceStateSnapshot {
    /// Materialize all populated telemetry entries keyed by `point_id`.
    pub(crate) fn telemetry_entries(&self) -> HashMap<i32, TestPointEntry> {
        self.scope_entries(SnapshotScope::Telemetry)
    }

    /// Materialize all populated entries for one `scope` keyed by `point_id`.
    pub(crate) fn scope_entries(&self, scope: SnapshotScope) -> HashMap<i32, TestPointEntry> {
        let mut entries = HashMap::new();
        self.for_each_in_scope(scope, |view| {
            entries.insert(
                view.meta.point_id,
                TestPointEntry {
                    sample: view.to_point_sample(),
                    revision: view.slot.revisions.semantic,
                    observation_revision: view.slot.revisions.observation,
                    last_observed_ms: view.slot.last_observed_ms,
                },
            );
        });
        entries
    }
}

/// Detached immutable snapshot or delta view backed directly by `Arc<DefaultStateVersion>`.
///
/// When `since_version` is `None`, all populated slots in each scope are visited (full snapshot).
/// When `since_version` is `Some(base)`, only slots with `last_channel_version > base` are visited,
/// yielding an exact multi-version delta (`v10 -> v11(A) -> v12(B)` emits both `A` and `B`) without
/// pinning any historical `ChannelStateVersion`.
pub(crate) struct VersionedDeviceState {
    version: Arc<DefaultStateVersion>,
    local_device_idx: u32,
    device_id: i32,
    channel_id: i32,
    device_version: u64,
    last_update: Option<DateTime<Utc>>,
    since_version: Option<u64>,
    scope_counts: [usize; 4],
    slots: ObservationSlots,
}

impl VersionedDeviceState {
    /// Observe `device_id` inside `version` relative to an optional client-acknowledged cursor.
    ///
    /// Falls back to a full snapshot when `since` is absent, `activation_generation` differs,
    /// `since.version` exceeds the device's current version, or changed slots exceed 30% of
    /// populated slots.
    pub(crate) fn observe(
        version: Arc<DefaultStateVersion>,
        device_id: i32,
        slots: ObservationSlots,
        since: Option<ObservationCursor>,
    ) -> Option<DeviceObservation> {
        let channel_id = version.channel_id;
        let local_device_idx = version.topology.local_device_by_id(device_id)?;
        let dev_meta = version.topology.device(local_device_idx)?;
        let summary = version
            .device_summaries
            .get(local_device_idx as usize)
            .unwrap_or_default();
        let activation_generation = version.activation_generation.get();
        let device_version = summary.version;
        let last_update = summary.has_data.then_some(summary.last_update);

        // O(1) unchanged check when activation generation and per-device version match.
        if let Some(cursor) = since {
            if cursor.activation_generation == activation_generation
                && cursor.version == device_version
            {
                return Some(DeviceObservation::Unchanged);
            }
        }

        let can_delta = since.filter(|cursor| {
            cursor.activation_generation == activation_generation && cursor.version < device_version
        });

        let count = |since: Option<u64>| match &slots {
            ObservationSlots::All => version.tree.counts(dev_meta.point_range.clone(), since),
            ObservationSlots::Selected(relative) => {
                let mut totals = [0; 4];
                for &offset in relative.iter() {
                    if let Some(slot) = dev_meta
                        .point_range
                        .start
                        .checked_add(offset)
                        .filter(|index| *index < dev_meta.point_range.end)
                        .and_then(|index| version.tree.get(index))
                        .filter(|slot| since.is_none_or(|base| slot.last_channel_version > base))
                    {
                        totals[slot.flags.scope().index()] += 1;
                    }
                }
                totals
            }
        };
        let total_counts = count(None);
        if let Some(cursor) = can_delta {
            let delta_counts = count(Some(cursor.version));
            let populated_total = total_counts.iter().sum::<usize>();
            let changed_total = delta_counts.iter().sum::<usize>();
            if changed_total == 0 {
                return Some(DeviceObservation::Unchanged);
            }
            // Emit a delta when <= 30% of populated slots changed; otherwise promote to full snapshot.
            if populated_total > 0
                && changed_total.saturating_mul(10) <= populated_total.saturating_mul(3)
            {
                let state = Arc::new(Self {
                    version,
                    local_device_idx,
                    device_id,
                    channel_id,
                    device_version,
                    last_update,
                    since_version: Some(cursor.version),
                    scope_counts: delta_counts,
                    slots,
                });
                return Some(DeviceObservation::Delta {
                    base_version: cursor.version,
                    state,
                });
            }
        }

        let state = Arc::new(Self {
            version,
            local_device_idx,
            device_id,
            channel_id,
            device_version,
            last_update,
            since_version: None,
            scope_counts: total_counts,
            slots,
        });
        Some(DeviceObservation::Snapshot(state))
    }
}

impl ObservedDeviceState for VersionedDeviceState {
    fn device_id(&self) -> i32 {
        self.device_id
    }

    fn channel_id(&self) -> i32 {
        self.channel_id
    }

    fn device_name(&self) -> &str {
        self.version
            .topology
            .device(self.local_device_idx)
            .map_or("", |dev| dev.device_name.as_ref())
    }

    fn activation_generation(&self) -> u64 {
        self.version.activation_generation.get()
    }

    fn version(&self) -> u64 {
        self.device_version
    }

    fn last_update(&self) -> Option<DateTime<Utc>> {
        self.last_update
    }

    fn version_header_bytes(&self) -> Option<usize> {
        Some(self.version._version_lease.bytes())
    }

    fn scope_count(&self, scope: SnapshotScope) -> usize {
        self.scope_counts[scope.index()]
    }

    fn visit_from(&self, start: u32, visit: &mut ObservedSampleVisitor<'_>) -> usize {
        let Some(device) = self.version.topology.device(self.local_device_idx) else {
            return 0;
        };
        let first = device.point_range.start;
        let end = device.point_range.end;
        let mut emit = |local: u32, state: &SlotState| {
            let Some(meta) = self.version.topology.point(local) else {
                return ControlFlow::Break(());
            };
            visit(
                local - first,
                state.flags.scope(),
                &state.to_point_sample(meta),
            )
        };
        match &self.slots {
            ObservationSlots::All => self.version.tree.visit_since(
                first.saturating_add(start)..end,
                self.since_version,
                emit,
            ),
            ObservationSlots::Selected(relative) => {
                let mut inspected = 0;
                for &offset in &relative[relative.partition_point(|offset| *offset < start)..] {
                    inspected += 1;
                    let Some(local) = first.checked_add(offset).filter(|slot| *slot < end) else {
                        break;
                    };
                    if let Some(state) = self.version.tree.get(local) {
                        if self
                            .since_version
                            .is_none_or(|base| state.last_channel_version > base)
                            && emit(local, state).is_break()
                        {
                            break;
                        }
                    }
                }
                inspected
            }
        }
    }
}

impl DefaultStateVersion {
    /// Resolve the model once. Changes to values do not move a point to
    /// another page. Full selections retain no per-point vector.
    fn projection(
        &self,
        device_id: i32,
        filter: ObservationFilter<'_>,
    ) -> Option<DeviceProjection> {
        let device = self.topology.device_by_id(device_id)?;
        let points = device.point_range.clone();
        let count = points.end - points.start;
        let (matched, selected, slots) = match filter {
            ObservationFilter::All => (count, count, ObservationSlots::All),
            ObservationFilter::Points(ids) => {
                if ids.is_empty() || ids.len() > 500 {
                    return None;
                }
                let mut relative = Vec::with_capacity(ids.len());
                for &id in ids {
                    let local = self.topology.local_slot_by_id(id)?;
                    if !points.contains(&local) {
                        return None;
                    }
                    relative.push(local - points.start);
                }
                relative.sort_unstable();
                if relative.windows(2).any(|pair| pair[0] == pair[1]) {
                    return None;
                }
                (
                    relative.len() as u32,
                    relative.len() as u32,
                    ObservationSlots::Selected(relative.into()),
                )
            }
            ObservationFilter::Page {
                offset,
                limit,
                query,
                scope,
            } => {
                if !(1..=500).contains(&limit) || query.len() > 128 {
                    return None;
                }
                let mut selected = Vec::with_capacity(usize::from(limit));
                let mut matched = 0u32;
                let query = query.trim().to_lowercase();
                if query.is_empty() && scope.is_none() {
                    matched = count;
                    selected.extend(offset..offset.saturating_add(u32::from(limit)).min(count));
                } else {
                    for local in points.clone() {
                        let meta = self.topology.point(local)?;
                        if scope.is_some_and(|s| s != meta.fixed_scope)
                            || (!query.is_empty()
                                && !meta.point_key.to_lowercase().contains(&query))
                        {
                            continue;
                        }
                        if matched >= offset && selected.len() < usize::from(limit) {
                            selected.push(local - points.start);
                        }
                        matched += 1;
                    }
                }
                (
                    matched,
                    selected.len() as u32,
                    ObservationSlots::Selected(selected.into()),
                )
            }
        };
        Some(DeviceProjection {
            device_id,
            channel_id: self.channel_id,
            activation_generation: self.activation_generation.get(),
            matched,
            selected,
            slots,
        })
    }
}

impl RuntimeObservationPort for NGSouthwardManager {
    fn channel_generation(&self, channel_id: i32) -> Option<u64> {
        Some(
            self.runtime
                .slot_directory
                .load()
                .channel_store(channel_id)?
                .load()
                .activation_generation
                .get(),
        )
    }

    fn admit_current(&self, bindings: &[ObservationBinding], commit: &mut dyn FnMut()) -> bool {
        self.runtime.slot_directory.at_publication(|root| {
            let current = bindings.iter().all(|binding| match *binding {
                ObservationBinding::DeviceTopology { id, generation }
                | ObservationBinding::Device { id, generation }
                | ObservationBinding::FrozenDevice { id, generation, .. } => root
                    .device_key(id)
                    .and_then(|key| root.resolve_device(key))
                    .is_some_and(|device| {
                        if device.activation_generation.get() != generation {
                            return false;
                        }
                        let Some(store) = root.channel_store(device.channel_id) else {
                            return false;
                        };
                        let index = device.local_device_idx;
                        match binding {
                            ObservationBinding::DeviceTopology { .. } => true,
                            ObservationBinding::FrozenDevice { version, slots, .. } => store
                                .visible_version(index, slots, |current| {
                                    let Some(summary) = current.device_summary(index as usize)
                                    else {
                                        return false;
                                    };
                                    if *version > summary.version {
                                        return false;
                                    }
                                    if *version >= summary.last_loss_version {
                                        return true;
                                    }
                                    let ObservationSlots::Selected(offsets) = slots else {
                                        return false;
                                    };
                                    let Some(meta) = current.topology.device(index) else {
                                        return false;
                                    };
                                    offsets.iter().all(|relative| {
                                        meta.point_range.start.checked_add(*relative).is_some_and(
                                            |local| {
                                                local < meta.point_range.end
                                                    && current.tree.last_loss(local) <= *version
                                            },
                                        )
                                    })
                                })
                                .unwrap_or(false),
                            _ => store
                                .visible_version(index, &ObservationSlots::All, |_| true)
                                .unwrap_or(false),
                        }
                    }),
                ObservationBinding::Channel { id, generation } => {
                    root.channel_store(id).is_some_and(|store| {
                        !store.has_pending_loss()
                            && store.load().activation_generation.get() == generation
                    })
                }
            });
            if current {
                commit();
            }
            current
        })
    }

    fn select_device(
        &self,
        device_id: i32,
        filter: ObservationFilter<'_>,
    ) -> Option<DeviceProjection> {
        let root = self.runtime.slot_directory.load();
        let device = root.resolve_device(root.device_key(device_id)?)?;
        let store = root.channel_store(device.channel_id)?;
        // A grant describes topology only. While samples are quarantined,
        // observe_device and the final admission still withhold their values.
        store.load().projection(device_id, filter)
    }

    fn observe_device(
        &self,
        projection: &DeviceProjection,
        since: Option<ObservationCursor>,
    ) -> Option<DeviceObservation> {
        let root = self.runtime.slot_directory.load();
        let device = root.resolve_device(root.device_key(projection.device_id)?)?;
        let store = root.channel_store(device.channel_id)?;
        let version =
            store.visible_version(device.local_device_idx, &projection.slots, Arc::clone)?;
        if version.channel_id != projection.channel_id
            || version.activation_generation.get() != projection.activation_generation
        {
            return None;
        }
        VersionedDeviceState::observe(
            version,
            projection.device_id,
            projection.slots.clone(),
            since,
        )
    }
}

const DIRTY_DRAIN_BATCH_LIMIT: usize = 256;

impl NGSouthwardManager {
    /// Load the latest immutable state version owning `device_id` via `SlotDirectory`.
    pub(crate) fn load_device_state(&self, device_id: i32) -> Option<Arc<DefaultStateVersion>> {
        let dir = self.runtime.slot_directory.load();
        let dev_key = dir.device_key(device_id)?;
        let entry = dir.resolve_device(dev_key)?;
        let store = dir.channel_store(entry.channel_id)?;
        let capture =
            || store.visible_version(entry.local_device_idx, &ObservationSlots::All, Arc::clone);
        capture().or_else(|| {
            store.repair_loss().ok()?;
            capture()
        })
    }

    /// Drain up to one bounded batch of dirty devices from `DirtyQueue` in O(dirty),
    /// building one shared [`CanonicalSampleBatch`] per device for fan-out across all sinks.
    pub(crate) fn take_pending_canonical_batches(&self) -> Vec<Arc<CanonicalSampleBatch>> {
        // Pin the correct slot domain while claiming each token. Payload construction and
        // downstream work occur after releasing the publication guard.
        let (root, batch) = self.runtime.slot_directory.at_publication(|_| {
            (
                self.runtime.slot_directory.load(),
                self.runtime
                    .dirty_queue
                    .dequeue_batch(DIRTY_DRAIN_BATCH_LIMIT),
            )
        });
        let mut dispatches = Vec::with_capacity(batch.len());
        for drained in batch {
            let Some(store) = root.channel_store(drained.channel_id) else {
                continue;
            };
            let mut version = store.load_full();
            let Some(device) = version.topology.device(drained.local_device_idx) else {
                continue;
            };
            if device.key != drained.device_key {
                continue;
            }
            let range = device.point_range.clone();
            let mut project = |version: &DefaultStateVersion, offsets: Option<&[u32]>| {
                if let Some(canonical) = CanonicalSampleBatch::from_state_version(
                    version,
                    drained.device_id,
                    version.topology.report_type,
                    offsets,
                ) {
                    #[cfg(ng_measurement)]
                    dirty_observation::built(
                        drained.device_id,
                        || canonical.entries.len(),
                        canonical.envelope_count,
                    );
                    dispatches.push(canonical);
                }
            };
            if !store.has_pending_loss() {
                project(
                    &version,
                    (!drained.full_device).then_some(drained.dirty_offsets.as_slice()),
                );
                continue;
            }
            // No directory publication lock is held here. Bound both the writer
            // critical section and the scratch used for a full-device replay.
            let mut offsets = [0u32; DEFAULT_PAGE_SIZE];
            let mut count = 0;
            let mut flush = |offsets: &[u32]| {
                let mut visible = [0u32; DEFAULT_PAGE_SIZE];
                let mut used = 0;
                {
                    let _writer = store.write_lock.lock();
                    version = store.load_full();
                    for &rel in offsets {
                        if !store.lost.contains(range.start + rel) {
                            visible[used] = rel;
                            used += 1;
                        }
                    }
                }
                if used > 0 {
                    project(&version, Some(&visible[..used]));
                }
            };
            if drained.full_device {
                for rel in 0..range.end - range.start {
                    offsets[count] = rel;
                    count += 1;
                    if count == offsets.len() {
                        flush(&offsets);
                        count = 0;
                    }
                }
                if count > 0 {
                    flush(&offsets[..count]);
                }
            } else {
                for chunk in drained.dirty_offsets.chunks(DEFAULT_PAGE_SIZE) {
                    flush(chunk);
                }
            }
        }
        dispatches
    }

    /// Check whether additional dirty devices remain pending after a bounded drain pass.
    pub(crate) fn has_pending_canonical_batches(&self) -> bool {
        self.runtime.dirty_queue.has_pending()
    }

    /// Read a bounded part of a device from one immutable version, including
    /// empty positions in the cursor so sparse devices always make progress.
    pub(crate) fn snapshot_fragment(
        &self,
        device_id: i32,
        offset: u32,
        limit: u32,
    ) -> NGResult<Option<SnapshotFragment>> {
        let root = self.runtime.slot_directory.load();
        let Some(entry) = root
            .device_key(device_id)
            .and_then(|key| root.resolve_device(key))
        else {
            return Ok(None);
        };
        let Some(store) = root.channel_store(entry.channel_id) else {
            return Ok(None);
        };
        let mut visible = [0u32; DEFAULT_PAGE_SIZE];
        let (version, used, next) = {
            let writer = if store.has_pending_loss() {
                Some(
                    store
                        .write_lock
                        .try_lock()
                        .ok_or(NGError::ServiceUnavailable)?,
                )
            } else {
                None
            };
            let version = store.load_full();
            let Some(device) = version.topology.device(entry.local_device_idx) else {
                return Ok(None);
            };
            if device.key != entry.key {
                return Ok(None);
            }
            let count = device.point_range.end - device.point_range.start;
            let end = offset
                .saturating_add(limit.min(DEFAULT_PAGE_SIZE as u32))
                .min(count);
            let mut used = 0;
            for rel in offset..end {
                if writer.is_none() || !store.lost.contains(device.point_range.start + rel) {
                    visible[used] = rel;
                    used += 1;
                }
            }
            // A confirmed lost range is skipped. The later stale publication
            // dirties it independently. Only contention retains this cursor.
            (version, used, (end < count).then_some(end))
        };
        let batch = CanonicalSampleBatch::from_state_version(
            &version,
            device_id,
            version.topology.report_type,
            Some(&visible[..used]),
        );
        Ok(Some(SnapshotFragment { batch, next }))
    }

    /// Obtain a zero-copy owned view of the latest authoritative state for `device_id`.
    pub fn get_device_snapshot(&self, device_id: i32) -> Option<DeviceStateSnapshot> {
        let version = self.load_device_state(device_id)?;
        DeviceStateSnapshot::from_version(version, device_id)
    }

    /// Receive one complete point sample charged against `receiving`, without locking.
    pub(crate) fn receive_point(
        &self,
        device_id: i32,
        point_id: i32,
        receiving: &DataLease,
    ) -> NGResult<Option<PointSample>> {
        let dir = self.runtime.slot_directory.load();
        let Some(point_key) = dir.point_key(point_id) else {
            return Ok(None);
        };
        let Some(entry) = dir.resolve_point(point_key) else {
            return Ok(None);
        };
        if entry.device_id != device_id {
            return Ok(None);
        }
        let Some(store) = dir.channel_store(entry.channel_id) else {
            return Ok(None);
        };
        store
            .repair_loss()
            .map_err(|_| NGError::ServiceUnavailable)?;
        let version = store.load();
        if store.has_pending_loss() {
            return Err(NGError::ServiceUnavailable);
        }
        let Some(view) = version.slot_by_local(entry.local_slot) else {
            return Ok(None);
        };
        view.receive_point(receiving).map(Some)
    }

    /// Return the configured device's current lifecycle state.
    pub fn get_device_state(&self, device_id: i32) -> Option<DeviceState> {
        self.runtime
            .index
            .devices
            .get(&device_id)
            .map(|entry| entry.state)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ChannelStateVersion, DeviceSummaryTree, DeviceTouch, SlotMutation, VersionedDeviceState,
    };
    use crate::southward::state::{
        pages::SlotState,
        slots::{ChannelTopologySnapshot, DeviceSlotMeta, PointStaticMeta},
    };
    use chrono::Utc;
    use ng_gateway_domain::ports::observation::{
        DeviceObservation, ObservationCursor, ObservationFilter, ObservationSlots,
    };
    use ng_gateway_models::{
        generation::ActivationGeneration,
        key::{DeviceKey, PointKey, SnapshotScope},
        sample::PointSample,
        value::{data_type::DataType, NGValue},
    };
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::southward::types::{DataPointType, ReportType};
    use std::{num::NonZeroU32, ops::ControlFlow, sync::Arc};

    #[test]
    fn sparse_device_summary_tree_single_update_stays_o1_up_to_100k_devices() {
        let root = ByteBudget::control_bytes().expect("root control bytes");
        let budget = ByteBudget::try_new(root + 256 * 1024).expect("budget");
        let baseline = budget.used_bytes();
        let now = Utc::now();

        let mut single_update_deltas = Vec::new();
        for total_devices in [100usize, 1_000, 10_000, 100_000] {
            let empty = DeviceSummaryTree::empty(total_devices);
            assert_eq!(
                budget.used_bytes(),
                baseline,
                "empty summary tree for {total_devices} devices must allocate zero bytes"
            );
            let updated = empty
                .try_update(
                    &budget,
                    &[DeviceTouch {
                        index: total_devices as u32 - 1,
                        lost: false,
                    }],
                    1,
                    now,
                )
                .expect("update single device");
            let delta = budget.used_bytes() - baseline;
            single_update_deltas.push((total_devices, delta));

            let target = updated
                .get(total_devices - 1)
                .expect("updated device summary");
            assert!(target.has_data);
            assert_eq!(target.version, 1);
            let untouched = updated.get(0).expect("untouched device summary");
            assert!(!untouched.has_data);
            assert_eq!(untouched.version, 0);

            drop(updated);
            drop(empty);
            assert_eq!(
                budget.used_bytes(),
                baseline,
                "dropping summary tree must return exact physical bytes"
            );
        }

        // At 100,000 devices, 1 leaf (64 entries) + 1 branch + 25-entry root stays < 8 KiB
        // (and 1,000x device scale adds < 1 KiB, compared to 3.2+ MiB for a flat array!).
        let min_delta = single_update_deltas
            .first()
            .map(|&(_, bytes)| bytes)
            .unwrap_or(0);
        let max_delta = single_update_deltas
            .iter()
            .map(|&(_, bytes)| bytes)
            .max()
            .unwrap_or(0);
        assert!(
            max_delta < 8192 && max_delta.saturating_sub(min_delta) < 1024,
            "sparse summary tree delta grew unexpectedly: {single_update_deltas:?}"
        );
    }

    /// Client acknowledges `v10`, point A mutates at `v11`, point B mutates at `v12`:
    /// `VersionedDeviceState::observe` emits an exact multi-version `Delta(base=10, version=12)`
    /// containing BOTH A and B (omitting untouched C..J), falls back to full `Snapshot` when
    /// more than 30% of points mutate or `activation_generation` changes, and returns `Unchanged`
    /// in O(1) when another device mutates.
    #[test]
    fn multi_version_delta_v10_v11a_v12b_and_snapshot_fallback() {
        let budget = ByteBudget::try_new(8 * 1024 * 1024).expect("budget");
        let now = Utc::now();

        // Build a 10-point device (dev 101, local slots 0..10) + second device (dev 102, local slot 10).
        let mut points = Vec::new();
        for idx in 0..10u32 {
            let pid = 1000 + idx as i32;
            points.push(PointStaticMeta {
                key: PointKey::new(idx, NonZeroU32::MIN),
                local_slot: idx,
                local_device_idx: 0,
                point_id: pid,
                device_id: 101,
                channel_id: 1,
                point_key: Arc::from(format!("p{idx}")),
                point_type: DataPointType::Telemetry,
                fixed_scope: SnapshotScope::Telemetry,
                logical_data_type: DataType::Int64,
                feedback_basis: None,
            });
        }
        points.push(PointStaticMeta {
            key: PointKey::new(10, NonZeroU32::MIN),
            local_slot: 10,
            local_device_idx: 1,
            point_id: 2000,
            device_id: 102,
            channel_id: 1,
            point_key: Arc::from("other_dev_p0"),
            point_type: DataPointType::Telemetry,
            fixed_scope: SnapshotScope::Telemetry,
            logical_data_type: DataType::Int64,
            feedback_basis: None,
        });

        let make_topology = |act_gen: u64| {
            let dev_gen = NonZeroU32::new(act_gen as u32).expect("non-zero gen");
            Arc::new(ChannelTopologySnapshot::from_test_parts(
                1,
                ActivationGeneration::from_raw(act_gen).expect("act gen"),
                ReportType::Change,
                vec![
                    DeviceSlotMeta {
                        key: DeviceKey::new(0, dev_gen),
                        local_device_idx: 0,
                        device_id: 101,
                        channel_id: 1,
                        device_name: Arc::from("dev-101"),
                        device_type: Arc::from("meter"),
                        channel_name: Arc::from("test"),
                        telemetry_range: 0..10,
                        attribute_range: 10..10,
                        point_range: 0..10,
                    },
                    DeviceSlotMeta {
                        key: DeviceKey::new(1, dev_gen),
                        local_device_idx: 1,
                        device_id: 102,
                        channel_id: 1,
                        device_name: Arc::from("dev-102"),
                        device_type: Arc::from("meter"),
                        channel_name: Arc::from("test"),
                        telemetry_range: 10..11,
                        attribute_range: 11..11,
                        point_range: 10..11,
                    },
                ],
                points.clone(),
            ))
        };

        // Advance channel to version 10 (initializing all 10 points of dev 101 + 1 point of dev 102).
        let mut version =
            ChannelStateVersion::try_empty(make_topology(1), &budget).expect("empty version");
        let mut initial_muts: Vec<SlotMutation> = (0..11u32)
            .map(|slot| {
                let pid = if slot < 10 { 1000 + slot as i32 } else { 2000 };
                let pkey = if slot < 10 {
                    format!("p{slot}")
                } else {
                    "other_dev_p0".to_string()
                };
                let sample = PointSample::observed(pid, Arc::from(pkey), NGValue::Int64(0), now);
                SlotMutation {
                    local_slot: slot,
                    state: SlotState::try_initial(
                        &budget,
                        SnapshotScope::Telemetry,
                        &sample,
                        64,
                        1,
                    )
                    .expect("initial slot"),
                }
            })
            .collect();
        version = version
            .try_next(&budget, &mut initial_muts, now)
            .expect("v1");
        for step in 2..=10u64 {
            let sample =
                PointSample::observed(1000, Arc::from("p0"), NGValue::Int64(step as i64), now);
            let slot = SlotState::try_initial(&budget, SnapshotScope::Telemetry, &sample, 64, step)
                .expect("slot");
            version = version
                .try_next(
                    &budget,
                    &mut [SlotMutation {
                        local_slot: 0,
                        state: slot,
                    }],
                    now,
                )
                .expect("advance to v10");
        }
        assert_eq!(version.version, 10);
        let projection = version
            .projection(
                101,
                ObservationFilter::Page {
                    offset: 2,
                    limit: 3,
                    query: "P",
                    scope: Some(SnapshotScope::Telemetry),
                },
            )
            .expect("page");
        assert_eq!((projection.matched, projection.selected), (10, 3));
        let DeviceObservation::Snapshot(page) =
            VersionedDeviceState::observe(Arc::clone(&version), 101, projection.slots, None)
                .expect("page view")
        else {
            panic!("missing page")
        };
        let mut rows = Vec::new();
        let visits = page.visit_from(0, &mut |slot, scope, sample| {
            rows.push((slot, scope, sample.point_id));
            ControlFlow::Continue(())
        });
        assert_eq!(visits, 3);
        assert_eq!(
            rows,
            [
                (2, SnapshotScope::Telemetry, 1002),
                (3, SnapshotScope::Telemetry, 1003),
                (4, SnapshotScope::Telemetry, 1004)
            ]
        );
        let selection = |ids: &[i32]| version.projection(101, ObservationFilter::Points(ids));
        assert!(selection(&[1001, 1001]).is_none());
        assert!(selection(&[2000]).is_none());
        assert!(selection(&[1009, 1001]).is_some());
        // Initial observe (since = None) returns full Snapshot with all 10 points at (gen=1, v=10).
        let snap =
            VersionedDeviceState::observe(Arc::clone(&version), 101, ObservationSlots::All, None)
                .expect("device exists");
        let DeviceObservation::Snapshot(snap_state) = snap else {
            panic!("expected initial Snapshot");
        };
        assert_eq!(snap_state.activation_generation(), 1);
        assert_eq!(snap_state.version(), 10);
        assert_eq!(snap_state.scope_count(SnapshotScope::Telemetry), 10);

        let acked_v10 = ObservationCursor {
            activation_generation: 1,
            version: 10,
        };
        assert!(matches!(
            VersionedDeviceState::observe(
                Arc::clone(&version),
                101,
                ObservationSlots::All,
                Some(acked_v10)
            ),
            Some(DeviceObservation::Unchanged)
        ));

        // v11: mutate ONLY point A (`p1`, slot 1); v12: mutate ONLY point B (`p2`, slot 2).
        let sample_a = PointSample::observed(1001, Arc::from("p1"), NGValue::Int64(111), now);
        version = version
            .try_next(
                &budget,
                &mut [SlotMutation {
                    local_slot: 1,
                    state: SlotState::try_initial(
                        &budget,
                        SnapshotScope::Telemetry,
                        &sample_a,
                        64,
                        11,
                    )
                    .expect("slot a"),
                }],
                now,
            )
            .expect("v11");
        let sample_b = PointSample::observed(1002, Arc::from("p2"), NGValue::Int64(222), now);
        version = version
            .try_next(
                &budget,
                &mut [SlotMutation {
                    local_slot: 2,
                    state: SlotState::try_initial(
                        &budget,
                        SnapshotScope::Telemetry,
                        &sample_b,
                        64,
                        12,
                    )
                    .expect("slot b"),
                }],
                now,
            )
            .expect("v12");
        assert_eq!(version.version, 12);

        // Observe from v10 MUST yield Delta(base=10, version=12) containing EXACTLY p1=111 & p2=222!
        let observed = VersionedDeviceState::observe(
            Arc::clone(&version),
            101,
            ObservationSlots::All,
            Some(acked_v10),
        )
        .expect("device exists");
        let DeviceObservation::Delta {
            base_version,
            state: delta_state,
        } = observed
        else {
            panic!("expected Delta for 2/10 (20%) changed points");
        };
        assert_eq!(base_version, 10);
        assert_eq!(delta_state.version(), 12);
        assert_eq!(delta_state.scope_count(SnapshotScope::Telemetry), 2);
        let mut collected = Vec::new();
        delta_state.visit_from(0, &mut |_, scope, sample| {
            assert_eq!(scope, SnapshotScope::Telemetry);
            collected.push((sample.point_key.to_string(), sample.value.clone()));
            ControlFlow::Continue(())
        });
        assert_eq!(
            collected,
            vec![
                ("p1".to_string(), Some(NGValue::Int64(111))),
                ("p2".to_string(), Some(NGValue::Int64(222))),
            ]
        );

        // Mutating ONLY dev 102 at v13 leaves dev 101 at version 12 -> O(1) Unchanged for dev 101!
        let acked_v12 = ObservationCursor {
            activation_generation: 1,
            version: 12,
        };
        let other_sample =
            PointSample::observed(2000, Arc::from("other_dev_p0"), NGValue::Int64(999), now);
        version = version
            .try_next(
                &budget,
                &mut [SlotMutation {
                    local_slot: 10,
                    state: SlotState::try_initial(
                        &budget,
                        SnapshotScope::Telemetry,
                        &other_sample,
                        64,
                        13,
                    )
                    .expect("other"),
                }],
                now,
            )
            .expect("v13");
        assert!(matches!(
            VersionedDeviceState::observe(
                Arc::clone(&version),
                101,
                ObservationSlots::All,
                Some(acked_v12)
            ),
            Some(DeviceObservation::Unchanged)
        ));

        // Mutating 4/10 (40% > 30%) points of dev 101 promotes automatically to full Snapshot!
        let mut burst_muts: Vec<SlotMutation> = (3..7u32)
            .map(|slot| {
                let sample = PointSample::observed(
                    1000 + slot as i32,
                    Arc::from(format!("p{slot}")),
                    NGValue::Int64(500 + slot as i64),
                    now,
                );
                SlotMutation {
                    local_slot: slot,
                    state: SlotState::try_initial(
                        &budget,
                        SnapshotScope::Telemetry,
                        &sample,
                        64,
                        14,
                    )
                    .expect("burst"),
                }
            })
            .collect();
        version = version
            .try_next(&budget, &mut burst_muts, now)
            .expect("v14");
        let promoted = VersionedDeviceState::observe(
            Arc::clone(&version),
            101,
            ObservationSlots::All,
            Some(acked_v12),
        )
        .expect("device exists");
        assert!(
            matches!(promoted, DeviceObservation::Snapshot(s) if s.version() == 14 && s.scope_count(SnapshotScope::Telemetry) == 10)
        );

        // Activation generation bump (1 -> 2) forces a full Snapshot even with an old cursor.
        let v_gen2 =
            ChannelStateVersion::try_empty(make_topology(2), &budget).expect("gen 2 empty");
        let switched =
            VersionedDeviceState::observe(v_gen2, 101, ObservationSlots::All, Some(acked_v12))
                .expect("gen 2 device");
        assert!(
            matches!(switched, DeviceObservation::Snapshot(s) if s.activation_generation() == 2 && s.version() == 0)
        );
    }
}
