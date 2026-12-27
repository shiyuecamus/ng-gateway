//! Per-destination latest-state delivery ledger with group-indexed fair scheduling,
//! bounded replaceable retry timers, shared canonical sample admission, and full
//! generation fencing.

#[cfg(all(ng_measurement, unix))]
use super::commissioning_observation::{
    Handoff, Outcome as HandoffOutcome, Selected as TracedSelection,
};
#[cfg(ng_measurement)]
use super::mapped_delivery_observation::MappingDeliveryTrace;
#[cfg(ng_measurement)]
use crate::dirty_observation;
use crate::{
    commissioning::verification::output::Attempt,
    native_operation::ComponentBackend,
    northward::canonical_batch::{
        measure_json_bytes, CanonicalPointEntry, CanonicalSampleBatch, RevisionToken,
        SelectedPoints,
    },
};
use ng_gateway_domain::{
    domain::resource_quota::{
        northward_app_queue::{
            AppQueueAdmissionRefusals, AppQueueDeliveryCompletions, AppQueueDeliveryProgress,
            AppQueueRefusals, AppQueueRetention,
        },
        QuotaAmount, QuotaUsage,
    },
    error::{NGError, NGResult},
};
#[cfg(ng_measurement)]
use ng_gateway_models::value::NGValue;
use ng_gateway_models::{
    generation::{RepairGeneration, RouteGeneration, SessionGeneration},
    key::{DeviceKey, PointKey, SnapshotScope},
    sample::SampleOrigin,
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use ng_gateway_sdk::{
    admission::DataLease as SdkDataLease,
    allocation::Shared as SdkShared,
    delivery::{
        DeliveryConfirmation, DeliveryError, DeliveryFencing, DeliveryReceipt, DeliveryRequest,
    },
    delivery_view::DeliverySelection,
    ingress::IngressGeneration,
    northward::{model::QueuePolicy, NorthwardData},
};
use serde::Serialize;
use std::{
    collections::{hash_map::DefaultHasher, BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fmt::{Debug, Formatter, Result as FmtResult},
    hash::{Hash, Hasher},
    mem,
    num::NonZeroU64,
    ops::Bound,
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Fair scheduling quantum capping points taken per group per attempt so a single
/// large device cannot starve smaller devices sharing the same sink.
const MAX_POINTS_PER_QUANTUM: usize = 256;

/// Compatibility group key guaranteeing all ready points inside one [`ReadyGroup`]
/// can be batched together without scanning incompatible devices, scopes, frozen
/// contexts, or configuration/session generations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DeliveryGroupKey {
    device_id: i32,
    device_key: DeviceKey,
    scope: SnapshotScope,
    context_fingerprint: u64,
    source_generation_fingerprint: u64,
}

impl DeliveryGroupKey {
    fn from_entry(entry: &CanonicalPointEntry) -> Self {
        Self {
            device_id: entry.device_id,
            device_key: entry.device_key,
            scope: entry.scope,
            context_fingerprint: entry.context_fingerprint,
            source_generation_fingerprint: source_generation_fingerprint(&entry.token.origin),
        }
    }
}

fn source_generation_fingerprint(origin: &SampleOrigin) -> u64 {
    let mut hasher = DefaultHasher::new();
    origin.config_epoch.hash(&mut hasher);
    origin.session_epoch.hash(&mut hasher);
    hasher.finish()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScheduleState {
    /// Clean, in-flight, or permanently blocked.
    Idle,
    /// Enqueued in its owning [`ReadyGroup`].
    Ready(DeliveryGroupKey),
    /// Waiting in [`RetryTimerIndex`] until its exact retry deadline arrives.
    RetryScheduled,
}

struct PointSlot {
    latest: Option<Arc<CanonicalPointEntry>>,
    in_flight: Option<Uuid>,
    dirty: bool,
    /// Largest batch still eligible for this point after an unsent encoding refusal.
    batch_limit: usize,
    schedule: ScheduleState,
    blocked: Option<BlockedRevision>,
}

impl PointSlot {
    /// A clean cached point is idle. A retired point still owns its in-flight attempt.
    fn holds_work(&self) -> bool {
        self.dirty || self.in_flight.is_some()
    }
}

/// Per-group ready queue tracked by `LatestDelivery`.
#[derive(Default)]
struct ReadyGroup {
    /// Dirty ready points belonging strictly to this compatibility group.
    points: VecDeque<PointKey>,
    /// Ensures this group appears at most once in `LatestDelivery::runnable_groups`.
    in_runnable: bool,
}

/// Bounded, replaceable retry timer index visiting only due entries in `O(due * log D)`
/// and guaranteeing at most one timer entry per point slot.
#[derive(Default)]
struct RetryTimerIndex {
    /// Ordered by earliest `retry_at`, tie-broken by monotonic sequence and key.
    due: BTreeSet<(Instant, u64, PointKey)>,
    /// Exact active `(retry_at, seq)` per point for O(log D) replacement or cancellation.
    by_point: HashMap<PointKey, (Instant, u64)>,
    next_seq: u64,
}

impl RetryTimerIndex {
    /// Schedule or replace the retry timer for `key` without accumulating duplicates.
    fn upsert(&mut self, key: PointKey, retry_at: Instant) {
        if let Some((prev_at, prev_seq)) = self.by_point.remove(&key) {
            self.due.remove(&(prev_at, prev_seq, key));
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.due.insert((retry_at, seq, key));
        self.by_point.insert(key, (retry_at, seq));
    }

    /// Cancel any active retry timer for `key` in O(log D).
    fn remove(&mut self, key: &PointKey) -> bool {
        if let Some((prev_at, prev_seq)) = self.by_point.remove(key) {
            self.due.remove(&(prev_at, prev_seq, *key));
            true
        } else {
            false
        }
    }

    /// Pop only entries with `retry_at <= now` (`O(due * log D)`), never scanning future entries.
    fn pop_due(&mut self, now: Instant, mut visit: impl FnMut(PointKey)) {
        while let Some(&(at, seq, key)) = self.due.first() {
            if at > now {
                break;
            }
            self.due.remove(&(at, seq, key));
            self.by_point.remove(&key);
            visit(key);
        }
    }

    /// Return the earliest scheduled retry instant in O(1).
    fn next_deadline(&self) -> Option<Instant> {
        self.due.first().map(|(at, _, _)| *at)
    }

    /// Clear all scheduled retry timers.
    fn clear(&mut self) {
        self.due.clear();
        self.by_point.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.by_point.len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Which real state must change before a rejected delivery can be attempted again.
pub(crate) enum RejectionScope {
    /// A newer semantic payload revision may repair content or encoding.
    Revision,
    /// Data changes alone cannot repair credentials, routing or configuration.
    Configuration,
}

#[derive(thiserror::Error)]
#[error("{error}")]
pub(crate) struct DeliveryFailure {
    pub error: DeliveryError,
    pub scope: RejectionScope,
    /// Actual terminal diagnostic data retires before its received responsibility.
    _receiving: Option<ComponentBackend<Shared<DataLease>, SdkShared<SdkDataLease>>>,
}

impl Debug for DeliveryFailure {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("DeliveryFailure")
            .field("error", &self.error)
            .field("scope", &self.scope)
            .finish()
    }
}

impl DeliveryFailure {
    /// Keep an admitted terminal error until the worker has applied and logged it.
    pub(crate) fn received_linked(
        error: DeliveryError,
        receiving: SdkShared<SdkDataLease>,
    ) -> Self {
        let mut failure = Self::from(error);
        failure._receiving = Some(ComponentBackend::Fixture(receiving));
        failure
    }

    /// Keep an admitted terminal error bound to a host `DataLease`.
    pub(crate) fn received(error: DeliveryError, receiving: Shared<DataLease>) -> Self {
        let mut failure = Self::from(error);
        failure._receiving = Some(ComponentBackend::Native(receiving));
        failure
    }
}

impl From<DeliveryError> for DeliveryFailure {
    fn from(error: DeliveryError) -> Self {
        let scope = match &error {
            DeliveryError::ConfigurationRejected(_) => RejectionScope::Configuration,
            _ => RejectionScope::Revision,
        };
        Self {
            error,
            scope,
            _receiving: None,
        }
    }
}

struct BlockedRevision {
    token: RevisionToken,
    scope: RejectionScope,
}

struct ConnectedDevice {
    data: Arc<NorthwardData>,
    bytes: usize,
}

/// Result of consuming terminal evidence, used for metrics without lying about ACKs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompletionOutcome {
    Confirmed,
    NotApplicable,
    Retry,
    Split,
    Blocked,
    Obsolete,
}

#[derive(Default)]
struct RetentionPeaks {
    latest_slots: usize,
    ordinary_bytes: usize,
    ordinary_events: usize,
    reply_slots: usize,
    reply_bytes: usize,
}

pub(crate) enum EventQueueRefusal {
    MailboxFull,
    MailboxWaitElapsed,
    DisconnectedBufferFull,
}

#[derive(Default)]
struct DeliveryObservations {
    peaks: RetentionPeaks,
    refusals: AppQueueRefusals,
    ordinary_admission_refusals: AppQueueAdmissionRefusals,
    completions: AppQueueDeliveryCompletions,
    last_completion: Option<Instant>,
}

/// Active in-flight delivery attempt bound to its exact host fencing identity,
/// generational point keys, and sample revisions.
struct AttemptRecord {
    #[cfg(all(ng_measurement, unix))]
    traced: Option<TracedSelection>,
    evidence: Option<Attempt>,
    fencing: DeliveryFencing,
    revisions: Vec<(PointKey, RevisionToken)>,
    /// Only a byte-limited selection can supply a group packing hint.
    full_envelope: Option<DeliveryGroupKey>,
}

/// Outstanding position in an authoritative device replay. A new refusal during
/// traversal requests another pass after the current one reaches its end.
#[derive(Default)]
struct DeviceRepair {
    lifecycle: bool,
    offset: u32,
    rearmed: bool,
    single_point: bool,
}

#[derive(Clone, Copy)]
pub(super) struct RepairPosition {
    pub lifecycle: bool,
    pub device_id: i32,
    pub offset: u32,
    incarnation: Option<(DeviceKey, Option<IngressGeneration>)>,
    pub limit: u32,
    pub route: RouteGeneration,
}

/// Latest values and destination confirmation are deliberately different states.
pub(crate) struct LatestDelivery {
    /// Bound once before the app actor accepts any data.
    pub(super) destination: Option<(i32, u64)>,
    policy: QueuePolicy,
    /// Unique nonzero incarnation of the owning northward app actor.
    app_instance_id: NonZeroU64,
    /// Active connected sink session generation (`None` while disconnected).
    sink_session_generation: Option<SessionGeneration>,
    /// Distinguishes the initial session establishment from subsequent reconnect replays.
    has_connected_once: bool,
    /// Authoritative route generation currently authorizing this app's deliveries.
    route_generation: RouteGeneration,
    /// Strictly monotonic per-sink repair generation advanced on reconnect or explicit repair.
    repair_generation: RepairGeneration,
    /// Fail-closed latch set if generation advancement ever reaches `u64::MAX`.
    fencing_exhausted: bool,
    points: HashMap<PointKey, PointSlot>,
    /// Confirmed entries whose authoritative source can reconstruct a reconnect replay.
    reclaimable: BTreeSet<PointKey>,
    source_replay_required: bool,
    /// Compatibility groups holding ready points (`O(1)` lookup per group).
    groups: HashMap<DeliveryGroupKey, ReadyGroup>,
    /// One advisory hint per scope, not a cache growing with device churn.
    /// It can narrow packing but cannot authorize, refuse or confirm a point.
    split_groups: [Option<DeliveryGroupKey>; SnapshotScope::COUNT],
    /// Device-to-group reverse index for O(groups_for_device) unblocking when lifecycle barriers clear.
    device_groups: HashMap<i32, HashSet<DeliveryGroupKey>>,
    /// Fair round-robin queue of currently runnable, unblocked groups.
    runnable_groups: VecDeque<DeliveryGroupKey>,
    /// Bounded replaceable retry timer index visiting only due items (`O(due * log D)`).
    retry_timers: RetryTimerIndex,
    /// Per-sink independent repair set for devices deferred by this sink's own backpressure
    /// or pre-announcement state, never re-dirtying healthy sinks via southward `DirtyQueue`.
    announced: HashMap<i32, (DeviceKey, Option<IngressGeneration>)>,
    repair_devices: BTreeMap<i32, DeviceRepair>,
    repair_after: Option<i32>,
    sweep_slot: Option<usize>,
    repeat_sweep: bool,
    attempts: HashMap<Uuid, AttemptRecord>,
    /// Point slots with dirty or still-owned in-flight work.
    pending_latest: usize,
    /// Start of the current uninterrupted period with delivery work under reservation.
    pending_since: Option<Instant>,
    latest_bytes: usize,
    // Capturing point keys outside this ledger must never retire a point admitted in between.
    snapshot_admissions: u64,
    event_count: usize,
    event_bytes: usize,
    /// Reply reservations never consume ordinary latest/event capacity.
    reply_count: usize,
    /// Logical retained reply bytes; encoding peak is reserved separately by policy.
    reply_bytes: usize,
    lifecycle_barriers: HashMap<i32, usize>,
    connected_devices: HashMap<i32, ConnectedDevice>,
    lifecycle_bytes: usize,
    replay_needed: HashSet<i32>,
    observations: DeliveryObservations,
}

impl LatestDelivery {
    /// Construct a new latest-state ledger bound to one real app incarnation and route generation.
    pub(crate) fn new(
        policy: QueuePolicy,
        app_instance_id: NonZeroU64,
        route_generation: RouteGeneration,
    ) -> Self {
        Self {
            destination: None,
            policy,
            app_instance_id,
            sink_session_generation: Some(SessionGeneration::initial()),
            has_connected_once: false,
            route_generation,
            repair_generation: RepairGeneration::initial(),
            fencing_exhausted: false,
            points: HashMap::new(),
            reclaimable: BTreeSet::new(),
            source_replay_required: false,
            groups: HashMap::new(),
            split_groups: [None; SnapshotScope::COUNT],
            device_groups: HashMap::new(),
            runnable_groups: VecDeque::new(),
            retry_timers: RetryTimerIndex::default(),
            announced: HashMap::new(),
            repair_devices: BTreeMap::new(),
            repair_after: None,
            sweep_slot: None,
            repeat_sweep: false,
            attempts: HashMap::new(),
            pending_latest: 0,
            pending_since: None,
            latest_bytes: 0,
            snapshot_admissions: 0,
            event_count: 0,
            event_bytes: 0,
            reply_count: 0,
            reply_bytes: 0,
            lifecycle_barriers: HashMap::new(),
            connected_devices: HashMap::new(),
            lifecycle_bytes: 0,
            replay_needed: HashSet::new(),
            observations: DeliveryObservations::default(),
        }
    }

    /// Return the authoritative host fencing identity for the currently active delivery epoch.
    pub(crate) fn current_fencing(&self) -> Option<DeliveryFencing> {
        if self.fencing_exhausted {
            return None;
        }
        Some(DeliveryFencing {
            app_instance_id: self.app_instance_id.get(),
            sink_session_generation: self.sink_session_generation?,
            route_generation: self.route_generation,
            repair_generation: self.repair_generation,
        })
    }

    /// Return the earliest retry deadline across all waiting points in O(1).
    pub(crate) fn next_retry_deadline(&self) -> Option<Instant> {
        self.retry_timers.next_deadline()
    }

    /// Return the exact count of currently active retry timer entries (test verification helper).
    #[cfg(test)]
    pub(super) fn retry_timer_count(&self) -> usize {
        self.retry_timers.len()
    }

    /// Verify two sinks share the exact same [`CanonicalPointEntry`] allocation for `(device_id, scope, point_id)`.
    #[cfg(test)]
    pub(super) fn shares_point_entry_with(&self, other: &Self, key: PointKey) -> bool {
        match (
            self.points.get(&key).and_then(|s| s.latest.as_ref()),
            other.points.get(&key).and_then(|s| s.latest.as_ref()),
        ) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// Record a device ID that requires independent local snapshot repair for this sink only.
    pub(crate) fn mark_repair_device(&mut self, device_id: i32) {
        if let Some(job) = self.repair_devices.get_mut(&device_id) {
            job.rearmed = true;
        } else if self.repair_devices.len() < self.repair_capacity() {
            self.repair_devices
                .insert(device_id, DeviceRepair::default());
        } else {
            self.request_sweep();
        }
    }

    pub(super) fn defer_announcement(&mut self, device_id: i32) -> bool {
        if !self.repair_devices.contains_key(&device_id)
            && self.repair_devices.len() >= self.repair_capacity()
        {
            self.request_sweep();
            return false;
        }
        self.repair_devices.entry(device_id).or_default().lifecycle = true;
        true
    }

    fn repair_capacity(&self) -> usize {
        (self.policy.latest_capacity as usize).max(1)
    }

    pub(super) fn set_announcement(
        &mut self,
        id: i32,
        key: DeviceKey,
        source: Option<IngressGeneration>,
    ) {
        if self.announced.insert(id, (key, source)) != Some((key, source)) {
            for hint in &mut self.split_groups {
                if hint.is_some_and(|key| key.device_id == id) {
                    *hint = None;
                }
            }
            self.repair_devices.remove(&id);
        }
        self.mark_repair_device(id);
    }

    pub(super) fn is_announced(
        &self,
        id: i32,
        key: DeviceKey,
        source: Option<IngressGeneration>,
    ) -> bool {
        self.announced.get(&id) == Some(&(key, source))
    }

    pub(super) fn repair_count(&self) -> usize {
        self.repair_devices.len()
    }

    pub(super) fn route_generation(&self) -> RouteGeneration {
        self.route_generation
    }

    pub(super) fn request_sweep(&mut self) {
        if self.sweep_slot.is_some() {
            self.repeat_sweep = true;
        } else {
            self.sweep_slot = Some(0);
        }
    }

    /// Walk the published directory only on explicit overflow or contention.
    /// Never advance past a live target until its bounded marker is present.
    pub(super) fn refill_repairs(
        &mut self,
        slots: usize,
        mut authorized_id: impl FnMut(usize) -> Option<i32>,
    ) {
        let Some(mut index) = self.sweep_slot else {
            return;
        };
        let stop = index.saturating_add(64).min(slots);
        while index < stop {
            if let Some(id) = authorized_id(index) {
                if self.repair_devices.len() >= self.repair_capacity()
                    && !self.repair_devices.contains_key(&id)
                {
                    break;
                }
                // A missed update may concern a prefix an existing cursor
                // already visited. Preserve its progress and queue one replay.
                self.mark_repair_device(id);
            }
            index += 1;
        }
        self.sweep_slot = if index < slots {
            Some(index)
        } else if mem::take(&mut self.repeat_sweep) {
            Some(0)
        } else {
            None
        };
    }

    pub(crate) fn has_repair_devices(&self) -> bool {
        self.sweep_slot.is_some() || !self.repair_devices.is_empty()
    }

    pub(super) fn next_repair(&mut self) -> Option<RepairPosition> {
        let next = self
            .repair_after
            .and_then(|after| {
                self.repair_devices
                    .range((Bound::Excluded(after), Bound::Unbounded))
                    .next()
            })
            .or_else(|| self.repair_devices.first_key_value())?;
        let (&device_id, job) = next;
        self.repair_after = Some(device_id);
        Some(RepairPosition {
            device_id,
            offset: job.offset,
            lifecycle: job.lifecycle,
            incarnation: self.announced.get(&device_id).copied(),
            limit: if job.single_point {
                1
            } else {
                self.policy.latest_capacity.clamp(1, 64)
            },
            route: self.route_generation,
        })
    }

    pub(super) fn finish_repair(
        &mut self,
        position: RepairPosition,
        next: Option<u32>,
        admitted: bool,
    ) {
        if position.route != self.route_generation
            || position.incarnation != self.announced.get(&position.device_id).copied()
        {
            return;
        }
        let Some(job) = self.repair_devices.get_mut(&position.device_id) else {
            return;
        };
        if !admitted {
            job.single_point = true;
            return;
        }
        if let Some(offset) = next {
            job.offset = offset;
        } else if job.rearmed {
            *job = DeviceRepair::default();
        } else {
            self.repair_devices.remove(&position.device_id);
        }
    }

    fn device_blocked(&self, device_id: i32) -> bool {
        self.lifecycle_barriers.contains_key(&device_id) || self.replay_needed.contains(&device_id)
    }

    fn enqueue_ready(&mut self, key: PointKey, group_key: DeliveryGroupKey) {
        let device_blocked = self.device_blocked(group_key.device_id);
        let group = self.groups.entry(group_key).or_default();
        group.points.push_back(key);
        self.device_groups
            .entry(group_key.device_id)
            .or_default()
            .insert(group_key);
        if !device_blocked && !group.in_runnable {
            group.in_runnable = true;
            self.runnable_groups.push_back(group_key);
        }
    }

    fn wake_device_groups(&mut self, device_id: i32) {
        if self.device_blocked(device_id) {
            return;
        }
        let Some(group_keys) = self.device_groups.get(&device_id) else {
            return;
        };
        for &group_key in group_keys {
            if let Some(group) = self.groups.get_mut(&group_key) {
                if !group.points.is_empty() && !group.in_runnable {
                    group.in_runnable = true;
                    self.runnable_groups.push_back(group_key);
                }
            }
        }
    }

    fn promote_due_retries(&mut self, now: Instant) {
        let mut promoted = Vec::new();
        self.retry_timers.pop_due(now, |key| promoted.push(key));
        for key in promoted {
            let Some(slot) = self.points.get_mut(&key) else {
                continue;
            };
            if !matches!(slot.schedule, ScheduleState::RetryScheduled) {
                continue;
            }
            let Some(entry) = slot.latest.as_ref() else {
                slot.schedule = ScheduleState::Idle;
                continue;
            };
            if !slot.dirty || slot.in_flight.is_some() || slot.blocked.is_some() {
                slot.schedule = ScheduleState::Idle;
                continue;
            }
            let group_key = DeliveryGroupKey::from_entry(entry);
            slot.schedule = ScheduleState::Ready(group_key);
            self.enqueue_ready(key, group_key);
        }
    }

    fn retained_budget(&self) -> usize {
        // A replacing observation can leave an old immutable request alive while
        // the native adapter also holds its encoded payload.
        let reserved =
            self.policy.delivery_max_in_flight as u64 * self.policy.delivery_max_payload_bytes * 2;
        self.policy
            .latest_max_bytes
            .saturating_sub(reserved)
            .min(usize::MAX as u64) as usize
    }

    fn reply_retained_budget(&self) -> usize {
        let reserved = self
            .policy
            .delivery_max_payload_bytes
            .saturating_mul(u64::from(self.policy.reply_max_in_flight))
            .saturating_mul(2);
        self.policy
            .reply_max_bytes
            .saturating_sub(reserved)
            .min(usize::MAX as u64) as usize
    }

    fn ordinary_event_limit(&self) -> usize {
        let capacity = self.policy.capacity as usize;
        if self.policy.buffer_enabled {
            capacity.saturating_add(self.policy.buffer_capacity as usize)
        } else {
            capacity
        }
    }

    fn ordinary_bytes(&self) -> usize {
        self.latest_bytes
            .saturating_add(self.event_bytes)
            .saturating_add(self.lifecycle_bytes)
    }

    fn has_pending_work(&self) -> bool {
        self.pending_latest != 0
            || self.event_count != 0
            || self.reply_count != 0
            || !self.replay_needed.is_empty()
    }

    /// Keep the first reservation time across lane changes, retries, and coalescing.
    fn refresh_pending_period(&mut self, now: impl FnOnce() -> Instant) {
        if self.has_pending_work() {
            self.pending_since.get_or_insert_with(now);
        } else {
            self.pending_since = None;
        }
    }

    /// Read original reservations under the same ledger guard used for admission.
    pub(crate) fn quota_retention(&self) -> AppQueueRetention {
        let measured = |limit: usize, used: usize, peak: usize| QuotaUsage {
            limit: limit.into(),
            used: used.into(),
            peak: peak.into(),
            available: limit.saturating_sub(used).into(),
        };
        let ordinary_limit = self.retained_budget();
        let reply_limit = self.reply_retained_budget();
        AppQueueRetention {
            latest_slots: measured(
                self.policy.latest_capacity as usize,
                self.points.len(),
                self.observations.peaks.latest_slots,
            ),
            ordinary_bytes: measured(
                ordinary_limit,
                self.ordinary_bytes(),
                self.observations.peaks.ordinary_bytes,
            ),
            ordinary_events: measured(
                self.ordinary_event_limit(),
                self.event_count,
                self.observations.peaks.ordinary_events,
            ),
            reply_slots: measured(
                self.policy.reply_capacity as usize,
                self.reply_count,
                self.observations.peaks.reply_slots,
            ),
            reply_bytes: measured(
                reply_limit,
                self.reply_bytes,
                self.observations.peaks.reply_bytes,
            ),
            reserved_ordinary_encoding_bytes: QuotaAmount(
                self.policy.latest_max_bytes - ordinary_limit as u64,
            ),
            reserved_reply_encoding_bytes: QuotaAmount(
                self.policy.reply_max_bytes - reply_limit as u64,
            ),
            refusals: self.observations.refusals,
            ordinary_admission_refusals: self.observations.ordinary_admission_refusals,
        }
    }

    /// Read monotonic time since progress in the current busy period without scanning the queues.
    pub(crate) fn quota_progress(&self, now: Instant) -> AppQueueDeliveryProgress {
        let age = |at: Instant| {
            now.checked_duration_since(at)
                .map(|elapsed| QuotaAmount(elapsed.as_millis().min(u64::MAX as u128) as u64))
        };
        let last_completion = self.observations.last_completion;
        AppQueueDeliveryProgress {
            completions: self.observations.completions,
            last_completion_age_ms: last_completion.and_then(age),
            has_pending_work: self.has_pending_work(),
            no_progress_age_ms: self.pending_since.and_then(|started| {
                let last_progress = last_completion.map_or(started, |last| started.max(last));
                age(last_progress)
            }),
        }
    }

    pub(crate) fn record_ordinary_queue_refusal(&mut self, reason: EventQueueRefusal) {
        let refusals = &mut self.observations.ordinary_admission_refusals;
        let counter = match reason {
            EventQueueRefusal::MailboxFull => &mut refusals.mailbox_full,
            EventQueueRefusal::MailboxWaitElapsed => &mut refusals.mailbox_wait_elapsed,
            EventQueueRefusal::DisconnectedBufferFull => &mut refusals.disconnected_buffer_full,
        };
        counter.0 = counter.0.saturating_add(1);
    }

    /// Store the terminal evidence of a still-owned attempt.
    pub(crate) fn record_completion(&mut self, confirmation: DeliveryConfirmation, now: Instant) {
        let completions = &mut self.observations.completions;
        let counter = match confirmation {
            DeliveryConfirmation::TransportFlushed => &mut completions.transport_flushed,
            DeliveryConfirmation::BrokerAcknowledged => &mut completions.broker_acknowledged,
            DeliveryConfirmation::AppliedLocally => &mut completions.applied_locally,
            DeliveryConfirmation::NotApplicable => return,
        };
        counter.0 = counter.0.saturating_add(1);
        self.observations.last_completion = Some(now);
    }

    /// Admit a shared [`CanonicalSampleBatch`] atomically without cloning per-point samples
    /// or re-running JSON sizing per sink.
    pub(crate) fn admit(&mut self, batch: &CanonicalSampleBatch, now: Instant) -> NGResult<bool> {
        if batch.entries.len() > self.policy.latest_capacity as usize {
            let refusals = &mut self.observations.refusals.latest_slots.0;
            *refusals = refusals.saturating_add(1);
            return Ok(false);
        }
        let retained_budget = self.retained_budget();
        if batch.batch_encoded_bytes > retained_budget {
            return Err(NGError::Error(
                "delivery payload exceeds retained budget".into(),
            ));
        }
        let mut proposed_bytes = self.latest_bytes;
        let mut proposed_count = self.points.len();
        for entry in batch.entries.iter() {
            if entry.token.semantic == 0 {
                return Err(NGError::Error(
                    "snapshot has invalid or repeated revision identities".into(),
                ));
            }
            let entry_bytes = entry.encoded_bytes();
            let key = entry.point_key;
            if let Some(slot) = self.points.get(&key) {
                if let Some(current) = &slot.latest {
                    if entry.token.precedes(&current.token) {
                        continue;
                    }
                    proposed_bytes = proposed_bytes.saturating_sub(current.encoded_bytes());
                }
            } else {
                proposed_count += 1;
            }
            proposed_bytes = proposed_bytes
                .checked_add(entry_bytes)
                .ok_or_else(|| NGError::Error("latest delivery byte accounting overflow".into()))?;
        }
        let slot_limit = self.policy.latest_capacity as usize;
        let byte_limit =
            retained_budget.saturating_sub(self.event_bytes.saturating_add(self.lifecycle_bytes));
        let mut reclaim = Vec::new();
        if !self.reclaimable.is_empty()
            && (proposed_count > slot_limit || proposed_bytes > byte_limit)
        {
            let incoming: HashSet<_> = batch.entries.iter().map(|entry| entry.point_key).collect();
            for key in &self.reclaimable {
                if incoming.contains(key) {
                    continue;
                }
                let Some(latest) = self.points.get(key).and_then(|slot| slot.latest.as_ref())
                else {
                    continue;
                };
                reclaim.push(*key);
                proposed_count -= 1;
                proposed_bytes -= latest.encoded_bytes();
                if proposed_count <= slot_limit && proposed_bytes <= byte_limit {
                    break;
                }
            }
        }
        if proposed_count > self.policy.latest_capacity as usize {
            let refusals = &mut self.observations.refusals.latest_slots.0;
            *refusals = refusals.saturating_add(1);
            return Ok(false);
        }
        if proposed_bytes
            .saturating_add(self.event_bytes)
            .saturating_add(self.lifecycle_bytes)
            > retained_budget
        {
            let refusals = &mut self.observations.refusals.ordinary_retained_bytes.0;
            *refusals = refusals.saturating_add(1);
            return Ok(false);
        }

        for key in reclaim {
            if let Some(latest) = self.points.remove(&key).and_then(|slot| slot.latest) {
                self.latest_bytes -= latest.encoded_bytes();
                self.source_replay_required = true;
            }
            self.reclaimable.remove(&key);
        }
        self.snapshot_admissions = self.snapshot_admissions.saturating_add(1);
        #[cfg(all(ng_measurement, unix))]
        if let Some(trace) = Handoff::active() {
            let newer = batch.entries.iter().filter_map(|item| {
                let previous = self
                    .points
                    .get(&item.point_key)
                    .and_then(|slot| slot.latest.as_deref());
                if previous
                    .is_some_and(|old| item.token == old.token || item.token.precedes(&old.token))
                {
                    return None;
                }
                Some((item.as_ref(), previous))
            });
            trace.admit(self.destination, newer);
        }
        #[cfg(ng_measurement)]
        if let Some(trace) = MappingDeliveryTrace::active() {
            let accepted = batch.entries.iter().filter_map(|entry| {
                let previous = self
                    .points
                    .get(&entry.point_key)
                    .and_then(|slot| slot.latest.as_deref());
                if previous.is_some_and(|old| entry.token.precedes(&old.token)) {
                    return None;
                }
                let predecessor = previous
                    .filter(|old| old.token.origin == entry.token.origin)
                    .map_or(0, |old| old.token.observation);
                Some((entry.as_ref(), predecessor))
            });
            trace.admitted(
                self.app_instance_id.get(),
                self.route_generation.get(),
                accepted,
            );
        }
        for entry in batch.entries.iter() {
            let key = entry.point_key;
            let next_group = DeliveryGroupKey::from_entry(entry);
            let slot = self.points.entry(key).or_insert_with(|| PointSlot {
                latest: None,
                in_flight: None,
                dirty: false,
                batch_limit: MAX_POINTS_PER_QUANTUM,
                schedule: ScheduleState::Idle,
                blocked: None,
            });
            let held = slot.holds_work();
            let mut cancel_retry = false;
            if let Some(current) = &slot.latest {
                if entry.token.precedes(&current.token) {
                    continue;
                }
                let changed = current.token != entry.token;
                let reconfigured =
                    current.token.origin.config_epoch != entry.token.origin.config_epoch;
                self.latest_bytes = self.latest_bytes.saturating_sub(current.encoded_bytes());
                if changed {
                    if reconfigured {
                        slot.batch_limit = MAX_POINTS_PER_QUANTUM;
                    } else if entry.sample_bytes < current.sample_bytes {
                        slot.batch_limit = slot
                            .batch_limit
                            .saturating_mul(current.sample_bytes)
                            .checked_div(entry.sample_bytes)
                            .unwrap_or(MAX_POINTS_PER_QUANTUM)
                            .min(MAX_POINTS_PER_QUANTUM);
                    }
                    self.reclaimable.remove(&key);
                    #[cfg(ng_measurement)]
                    if dirty_observation::enabled() {
                        if let (
                            true,
                            Some(NGValue::UInt16(previous)),
                            Some(NGValue::UInt16(next)),
                        ) = (
                            slot.in_flight.is_some()
                                || (slot.dirty
                                    && slot.blocked.is_none()
                                    && !matches!(slot.schedule, ScheduleState::Idle)),
                            current.sample.value.as_ref(),
                            entry.sample.value.as_ref(),
                        ) {
                            dirty_observation::superseded(
                                slot.in_flight,
                                entry.sample.point_id,
                                *previous,
                                *next,
                                now,
                            );
                        }
                    }
                    slot.dirty = true;
                    if matches!(slot.schedule, ScheduleState::RetryScheduled) {
                        cancel_retry = true;
                        slot.schedule = ScheduleState::Idle;
                    }
                }
                if reconfigured
                    || slot.blocked.as_ref().is_some_and(|blocked| {
                        blocked.scope == RejectionScope::Revision
                            && !blocked.token.same_semantic_state(&entry.token)
                    })
                {
                    slot.blocked = None;
                }
            } else {
                slot.dirty = true;
            }
            self.latest_bytes += entry.encoded_bytes();
            slot.latest = Some(Arc::clone(entry));
            let needs_enqueue = slot.dirty
                && slot.in_flight.is_none()
                && slot.blocked.is_none()
                && match slot.schedule {
                    ScheduleState::Idle => true,
                    ScheduleState::Ready(existing_group) => existing_group != next_group,
                    ScheduleState::RetryScheduled => false,
                };
            if needs_enqueue {
                slot.schedule = ScheduleState::Ready(next_group);
            }
            self.pending_latest += usize::from(!held && slot.holds_work());
            if cancel_retry {
                self.retry_timers.remove(&key);
            }
            if needs_enqueue {
                self.enqueue_ready(key, next_group);
            }
        }
        self.refresh_pending_period(|| now);
        self.observations.peaks.latest_slots =
            self.observations.peaks.latest_slots.max(self.points.len());
        self.observations.peaks.ordinary_bytes = self
            .observations
            .peaks
            .ordinary_bytes
            .max(self.ordinary_bytes());
        Ok(true)
    }

    /// Reserve an independent event before queue admission, including lifecycle ordering.
    pub(crate) fn reserve_event(&mut self, data: &NorthwardData) -> NGResult<bool> {
        if matches!(
            data,
            NorthwardData::Telemetry(_) | NorthwardData::Attributes(_)
        ) {
            return Err(NGError::InvalidStateError(
                "point state must use CanonicalSampleBatch".into(),
            ));
        }
        let bytes = encoded_size(data, self.policy.delivery_max_payload_bytes as usize)?;
        if data.is_reply() {
            if self.reply_count >= self.policy.reply_capacity as usize {
                let refusals = &mut self.observations.refusals.reply_slots.0;
                *refusals = refusals.saturating_add(1);
                return Ok(false);
            }
            let available = self.reply_retained_budget();
            if self
                .reply_bytes
                .checked_add(bytes)
                .is_none_or(|sum| sum > available)
            {
                let refusals = &mut self.observations.refusals.reply_retained_bytes.0;
                *refusals = refusals.saturating_add(1);
                return Ok(false);
            }
            self.reply_count += 1;
            self.reply_bytes += bytes;
            self.pending_since.get_or_insert_with(Instant::now);
            self.observations.peaks.reply_slots =
                self.observations.peaks.reply_slots.max(self.reply_count);
            self.observations.peaks.reply_bytes =
                self.observations.peaks.reply_bytes.max(self.reply_bytes);
            return Ok(true);
        }
        let retained = if is_lifecycle(data) {
            bytes.saturating_mul(2)
        } else {
            bytes
        };
        let reserved_devices = self.connected_devices.len()
            + self
                .lifecycle_barriers
                .keys()
                .filter(|id| !self.connected_devices.contains_key(id))
                .count();
        if is_lifecycle(data)
            && !self.connected_devices.contains_key(&data.device_id())
            && !self.lifecycle_barriers.contains_key(&data.device_id())
            && reserved_devices >= self.policy.latest_capacity as usize
        {
            let refusals = &mut self.observations.refusals.lifecycle_devices.0;
            *refusals = refusals.saturating_add(1);
            return Ok(false);
        }
        if self.event_count >= self.ordinary_event_limit() {
            let refusals = &mut self.observations.refusals.ordinary_events.0;
            *refusals = refusals.saturating_add(1);
            return Ok(false);
        }
        if self.ordinary_bytes().saturating_add(retained) > self.retained_budget() {
            let refusals = &mut self.observations.refusals.ordinary_retained_bytes.0;
            *refusals = refusals.saturating_add(1);
            return Ok(false);
        }
        self.event_count += 1;
        self.event_bytes += retained;
        self.pending_since.get_or_insert_with(Instant::now);
        self.observations.peaks.ordinary_events = self
            .observations
            .peaks
            .ordinary_events
            .max(self.event_count);
        self.observations.peaks.ordinary_bytes = self
            .observations
            .peaks
            .ordinary_bytes
            .max(self.ordinary_bytes());
        if is_lifecycle(data) {
            *self.lifecycle_barriers.entry(data.device_id()).or_default() += 1;
        }
        Ok(true)
    }

    pub(crate) fn release_event(&mut self, data: &NorthwardData, received: bool) -> NGResult<()> {
        let bytes = encoded_size(data, self.policy.delivery_max_payload_bytes as usize)?;
        if data.is_reply() {
            self.reply_count = self.reply_count.saturating_sub(1);
            self.reply_bytes = self.reply_bytes.saturating_sub(bytes);
            self.refresh_pending_period(Instant::now);
            return Ok(());
        }
        let bytes = if is_lifecycle(data) && !received {
            bytes.saturating_mul(2)
        } else {
            bytes
        };
        self.event_count = self.event_count.saturating_sub(1);
        self.event_bytes = self.event_bytes.saturating_sub(bytes);
        let mut unblocked_device = None;
        if is_lifecycle(data) {
            let device_id = data.device_id();
            if let Some(count) = self.lifecycle_barriers.get_mut(&device_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.lifecycle_barriers.remove(&device_id);
                    unblocked_device = Some(device_id);
                }
            }
        }
        if let Some(device_id) = unblocked_device {
            self.wake_device_groups(device_id);
        }
        self.refresh_pending_period(Instant::now);
        Ok(())
    }

    /// Transfer the extra lifecycle reservation into the bounded reconnect image.
    pub(crate) fn received_event(&mut self, data: &Arc<NorthwardData>) -> NGResult<()> {
        if !is_lifecycle(data) {
            return Ok(());
        }
        let bytes = encoded_size(
            data.as_ref(),
            self.policy.delivery_max_payload_bytes as usize,
        )?;
        self.event_bytes = self.event_bytes.saturating_sub(bytes);
        let device_id = data.device_id();
        if let Some(old) = self.connected_devices.remove(&device_id) {
            self.lifecycle_bytes = self.lifecycle_bytes.saturating_sub(old.bytes);
        }
        if matches!(data.as_ref(), NorthwardData::DeviceConnected(_)) {
            self.connected_devices.insert(
                device_id,
                ConnectedDevice {
                    data: Arc::clone(data),
                    bytes,
                },
            );
            self.lifecycle_bytes += bytes;
        }
        if self.replay_needed.remove(&device_id) {
            self.wake_device_groups(device_id);
        }
        Ok(())
    }

    /// Re-announce known connected devices before any new-session point delivery.
    pub(crate) fn next_replay_event(&mut self) -> NGResult<Option<Arc<NorthwardData>>> {
        let candidate = self.replay_needed.iter().find_map(|device_id| {
            if self.lifecycle_barriers.contains_key(device_id) {
                return None;
            }
            self.connected_devices
                .get(device_id)
                .map(|device| Arc::clone(&device.data))
        });
        let Some(data) = candidate else {
            return Ok(None);
        };
        if !self.reserve_event(&data)? {
            return Ok(None);
        }
        self.received_event(&data)?;
        Ok(Some(data))
    }

    /// Select one bounded batch in O(batch_size) from the front runnable group
    /// without scanning incompatible groups or non-due retry timers.
    pub(crate) fn next_attempt(&mut self, now: Instant) -> Option<DeliveryRequest> {
        let fencing = self.current_fencing()?;
        if self.attempts.len() >= self.policy.delivery_max_in_flight as usize {
            return None;
        }
        self.promote_due_retries(now);

        let max_payload = self.policy.delivery_max_payload_bytes as usize;
        #[cfg(ng_measurement)]
        let mut visited = 0usize;
        let mut selected: Vec<Arc<CanonicalPointEntry>> = Vec::new();
        let mut first_entry: Option<Arc<CanonicalPointEntry>> = None;
        let mut full_envelope = None;

        while let Some(group_key) = self.runnable_groups.pop_front() {
            if self.device_blocked(group_key.device_id) {
                if let Some(group) = self.groups.get_mut(&group_key) {
                    group.in_runnable = false;
                }
                continue;
            }
            let Some(mut group) = self.groups.remove(&group_key) else {
                continue;
            };
            group.in_runnable = false;
            let mut estimated_bytes = 0usize;
            let mut batch_limit = MAX_POINTS_PER_QUANTUM;
            let mut target_bytes = max_payload;
            let mut cut_at_limit = false;

            while selected.len() < batch_limit {
                let Some(key) = group.points.pop_front() else {
                    break;
                };
                #[cfg(ng_measurement)]
                {
                    visited += 1;
                }
                let Some(slot) = self.points.get_mut(&key) else {
                    continue;
                };
                if slot.schedule != ScheduleState::Ready(group_key) {
                    continue;
                }
                let Some(entry) = slot.latest.as_ref() else {
                    slot.schedule = ScheduleState::Idle;
                    continue;
                };
                if !slot.dirty || slot.in_flight.is_some() || slot.blocked.is_some() {
                    slot.schedule = ScheduleState::Idle;
                    continue;
                }
                // Verify exact context equality in the astronomically rare case of a hash collision.
                if let Some(initial) = first_entry.as_ref() {
                    if initial.device_name != entry.device_name
                        || initial.metadata != entry.metadata
                    {
                        group.points.push_front(key);
                        break;
                    }
                }
                if selected.len() >= slot.batch_limit {
                    group.points.push_front(key);
                    break;
                }
                batch_limit = batch_limit.min(slot.batch_limit);
                if selected.is_empty() {
                    // A sink may need additional framing. After an explicit
                    // pre-transport refusal, bisect the sample space, keeping
                    // the fixed envelope whole. Smaller values can still pack
                    // more points. A singleton always gets the full wire limit.
                    if self.split_groups[group_key.scope.index()] == Some(group_key) {
                        target_bytes -=
                            max_payload.saturating_sub(entry.envelope_overhead_bytes) / 2;
                    }
                    estimated_bytes = entry.encoded_bytes();
                    first_entry = Some(Arc::clone(entry));
                } else {
                    let next = estimated_bytes
                        .saturating_add(1)
                        .saturating_add(entry.sample_bytes);
                    if next > target_bytes {
                        cut_at_limit = true;
                        group.points.push_front(key);
                        break;
                    }
                    estimated_bytes = next;
                }
                slot.schedule = ScheduleState::Idle;
                selected.push(Arc::clone(entry));
            }

            if !group.points.is_empty() {
                group.in_runnable = true;
                self.groups.insert(group_key, group);
                // Round-robin fairness: rotate partially drained group to the tail.
                self.runnable_groups.push_back(group_key);
            } else if let Some(set) = self.device_groups.get_mut(&group_key.device_id) {
                set.remove(&group_key);
                if set.is_empty() {
                    self.device_groups.remove(&group_key.device_id);
                }
            }

            if !selected.is_empty() {
                // A tiny prefix followed by a huge point is not evidence
                // that normal full envelopes have reached this codec's limit.
                if target_bytes == max_payload
                    && estimated_bytes > max_payload / 2
                    && (cut_at_limit || estimated_bytes == max_payload)
                {
                    full_envelope = Some(group_key);
                }
                break;
            }
        }

        #[cfg(ng_measurement)]
        if dirty_observation::enabled() {
            dirty_observation::scanned(visited, 0, selected.len(), now);
        }
        let first = first_entry?;
        let id = Uuid::new_v4();
        let mut revisions = Vec::with_capacity(selected.len());
        for entry in &selected {
            if let Some(slot) = self.points.get_mut(&entry.point_key) {
                slot.in_flight = Some(id);
            }
            revisions.push((entry.point_key, entry.token.clone()));
        }
        #[cfg(ng_measurement)]
        if let Some(trace) = MappingDeliveryTrace::active() {
            trace.selected(
                self.app_instance_id.get(),
                self.route_generation.get(),
                first.timestamp.timestamp_millis(),
                &selected,
            );
        }
        #[cfg(ng_measurement)]
        dirty_observation::submitted(id, selected.iter().map(|entry| &entry.sample), now);
        #[cfg(all(ng_measurement, unix))]
        let traced = Handoff::active()
            .and_then(|trace| trace.select(self.destination, selected.iter().map(AsRef::as_ref)));
        let evidence = Attempt::select(self.destination, &selected);
        let data: Arc<dyn DeliverySelection> = Arc::new(SelectedPoints {
            context: first,
            entries: selected,
        });
        let mut data = ng_gateway_sdk::delivery::DeliveryPayload::from(data);
        if let Some(active) = &evidence {
            data = data.with_observer(active.log.clone());
        }
        self.attempts.insert(
            id,
            AttemptRecord {
                #[cfg(all(ng_measurement, unix))]
                traced,
                evidence,
                fencing,
                revisions,
                full_envelope,
            },
        );
        Some(DeliveryRequest {
            delivery_id: id,
            data,
            deadline: now + Duration::from_millis(self.policy.delivery_timeout_ms),
            max_payload_bytes: self.policy.delivery_max_payload_bytes as usize,
            fencing,
        })
    }

    /// Apply terminal evidence only when attempt identity and full host fencing match the active epoch.
    pub(crate) fn complete(
        &mut self,
        id: Uuid,
        fencing: DeliveryFencing,
        result: &Result<DeliveryReceipt, DeliveryFailure>,
        now: Instant,
    ) -> CompletionOutcome {
        let Some(current) = self.current_fencing() else {
            return CompletionOutcome::Obsolete;
        };
        if fencing != current {
            return CompletionOutcome::Obsolete;
        }
        if self
            .attempts
            .get(&id)
            .is_none_or(|record| record.fencing != fencing)
        {
            return CompletionOutcome::Obsolete;
        }
        let Some(record) = self.attempts.remove(&id) else {
            return CompletionOutcome::Obsolete;
        };
        let revisions = record.revisions;
        let mismatch;
        let result = match result {
            Ok(receipt) if receipt.delivery_id != id => {
                mismatch = Err(DeliveryError::ConfigurationRejected(
                    "delivery receipt identity mismatch".into(),
                )
                .into());
                &mismatch
            }
            other => other,
        };
        #[cfg(ng_measurement)]
        if dirty_observation::enabled() {
            dirty_observation::completed(
                id,
                matches!(result, Ok(receipt) if receipt.confirmation == DeliveryConfirmation::BrokerAcknowledged),
                now,
            );
        }
        // Only this typed refusal proves that nothing reached the transport or a local applier.
        // Every rejected selection strictly shrinks until it fits or one revision is irreducible.
        let split = matches!(
            result,
            Err(DeliveryFailure {
                error: DeliveryError::UnsentPayloadTooLarge,
                ..
            })
        ) && revisions.len() > 1;
        #[cfg(all(ng_measurement, unix))]
        if let Some(traced) = record.traced {
            if split {
                traced.finish(HandoffOutcome::UnsentSplit);
            } else if matches!(result, Ok(receipt) if receipt.confirmation==DeliveryConfirmation::BrokerAcknowledged)
            {
                traced.finish(HandoffOutcome::Acknowledged);
            }
        }
        let mut refused_group = record.full_envelope.filter(|_| split);
        let next_limit = revisions.len().div_ceil(2);
        let outcome = match result {
            Err(_) if split => CompletionOutcome::Split,
            Ok(receipt) if receipt.confirmation == DeliveryConfirmation::NotApplicable => {
                CompletionOutcome::NotApplicable
            }
            Ok(receipt) => {
                self.record_completion(receipt.confirmation, now);
                CompletionOutcome::Confirmed
            }
            Err(DeliveryFailure {
                error:
                    DeliveryError::UnsentPayloadTooLarge
                    | DeliveryError::PayloadRejected(_)
                    | DeliveryError::ConfigurationRejected(_),
                ..
            }) => CompletionOutcome::Blocked,
            Err(_) => CompletionOutcome::Retry,
        };
        if let (Some(evidence), Ok(receipt)) = (record.evidence, result) {
            evidence.confirmed(id, fencing, receipt.confirmation, now);
        }
        let mut any_blocked = false;
        let retry_deadline = now + Duration::from_millis(self.policy.delivery_retry_ms);
        for (key, token) in revisions {
            let Some(slot) = self.points.get_mut(&key) else {
                continue;
            };
            if slot.in_flight != Some(id) {
                continue;
            }
            slot.in_flight = None;
            let Some(latest) = slot.latest.as_ref().map(Arc::clone) else {
                self.points.remove(&key);
                self.retry_timers.remove(&key);
                self.pending_latest -= 1;
                continue;
            };
            let mut schedule_retry = false;
            match result {
                Ok(_) => {
                    // Only clear dirty when both revision token and generational point key match.
                    slot.dirty = latest.token != token;
                }
                Err(_) if split => {
                    slot.dirty = true;
                    if let Some(group) = refused_group {
                        if latest.token == token && DeliveryGroupKey::from_entry(&latest) == group {
                            self.split_groups[group.scope.index()] = refused_group.take();
                        }
                    }
                    if latest.token.origin == token.origin {
                        slot.batch_limit = slot.batch_limit.min(next_limit);
                    }
                }
                Err(DeliveryFailure {
                    error:
                        DeliveryError::UnsentPayloadTooLarge
                        | DeliveryError::PayloadRejected(_)
                        | DeliveryError::ConfigurationRejected(_),
                    scope,
                    ..
                }) if match scope {
                    RejectionScope::Revision => latest.token.same_semantic_state(&token),
                    RejectionScope::Configuration => {
                        latest.token.origin.config_epoch == token.origin.config_epoch
                    }
                } =>
                {
                    slot.dirty = true;
                    slot.blocked = Some(BlockedRevision {
                        token: token.clone(),
                        scope: *scope,
                    });
                    any_blocked = true;
                }
                Err(_) => {
                    slot.dirty = true;
                    schedule_retry = true;
                    #[cfg(ng_measurement)]
                    dirty_observation::scheduled_retry(latest.sample.point_id, now);
                }
            }
            let mut enqueue_group = None;
            if slot.dirty && slot.blocked.is_none() {
                if schedule_retry {
                    slot.schedule = ScheduleState::RetryScheduled;
                } else {
                    let group_key = DeliveryGroupKey::from_entry(&latest);
                    if slot.schedule != ScheduleState::Ready(group_key) {
                        slot.schedule = ScheduleState::Ready(group_key);
                        enqueue_group = Some(group_key);
                    }
                }
            } else {
                slot.schedule = ScheduleState::Idle;
            }
            if !slot.holds_work() && self.announced.contains_key(&latest.device_id) {
                self.reclaimable.insert(key);
            }
            self.pending_latest -= usize::from(!slot.holds_work());
            if schedule_retry {
                self.retry_timers.upsert(key, retry_deadline);
            } else {
                self.retry_timers.remove(&key);
            }
            if let Some(group_key) = enqueue_group {
                self.enqueue_ready(key, group_key);
            }
        }
        self.refresh_pending_period(|| now);
        if outcome == CompletionOutcome::Blocked && !any_blocked {
            CompletionOutcome::Retry
        } else {
            outcome
        }
    }

    /// Synchronize the ledger with the authoritative transport session observed by the actor.
    pub(crate) fn set_session(&mut self, session: Option<SessionGeneration>, now: Instant) {
        match session {
            Some(next) => {
                if !self.has_connected_once
                    && self.sink_session_generation == Some(next)
                    && self.attempts.is_empty()
                {
                    self.has_connected_once = true;
                    return;
                }
                if self.has_connected_once {
                    self.advance_repair_generation();
                } else {
                    self.has_connected_once = true;
                }
                self.sink_session_generation = Some(next);
                self.reset_attempts_for_replay(now);
            }
            None => {
                self.sink_session_generation = None;
                self.reset_attempts_for_replay(now);
            }
        }
    }

    /// Update the authoritative route generation and fence out attempts from prior routes.
    pub(crate) fn set_route_generation(&mut self, generation: RouteGeneration, now: Instant) {
        if generation <= self.route_generation {
            return;
        }
        self.route_generation = generation;
        self.split_groups.fill(None);
        if self.attempts.is_empty() {
            return;
        }
        self.attempts.clear();
        let mut to_enqueue = Vec::new();
        for (&key, slot) in &mut self.points {
            if slot.in_flight.take().is_some() {
                if let Some(latest) = slot.latest.as_ref() {
                    slot.dirty = true;
                    if slot.blocked.is_none() {
                        let group_key = DeliveryGroupKey::from_entry(latest);
                        if slot.schedule != ScheduleState::Ready(group_key) {
                            slot.schedule = ScheduleState::Ready(group_key);
                            to_enqueue.push((key, group_key));
                        }
                    }
                } else {
                    self.pending_latest = self.pending_latest.saturating_sub(1);
                }
            }
        }
        self.points.retain(|_, slot| slot.latest.is_some());
        for (key, group_key) in to_enqueue {
            self.retry_timers.remove(&key);
            self.enqueue_ready(key, group_key);
        }
        self.refresh_pending_period(|| now);
    }

    /// Synchronously fence out revoked devices and advance the authoritative route generation.
    pub(crate) fn revoke_scope(
        &mut self,
        generation: RouteGeneration,
        keep_device: impl Fn(i32) -> bool,
        now: Instant,
    ) {
        if generation > self.route_generation {
            self.set_route_generation(generation, now);
        }
        self.retain(|key| keep_device(key.device_id));
        self.retain_lifecycle_devices(&keep_device);
        self.repair_devices
            .retain(|device_id, _| keep_device(*device_id));
        self.refresh_pending_period(|| now);
    }

    fn advance_repair_generation(&mut self) {
        match self.repair_generation.checked_next() {
            Some(next) => self.repair_generation = next,
            None => self.fencing_exhausted = true,
        }
    }

    fn reset_attempts_for_replay(&mut self, now: Instant) {
        self.reclaimable.clear();
        if mem::take(&mut self.source_replay_required) {
            self.request_sweep();
        }
        self.attempts.clear();
        self.groups.clear();
        self.split_groups.fill(None);
        self.device_groups.clear();
        self.runnable_groups.clear();
        self.retry_timers.clear();
        self.replay_needed = self
            .connected_devices
            .keys()
            .filter(|device_id| !self.lifecycle_barriers.contains_key(device_id))
            .copied()
            .collect();
        self.points.retain(|_, slot| slot.latest.is_some());
        let mut to_enqueue = Vec::with_capacity(self.points.len());
        for (&key, slot) in &mut self.points {
            slot.in_flight = None;
            slot.blocked = None;
            slot.dirty = true;
            if let Some(latest) = slot.latest.as_ref() {
                let group_key = DeliveryGroupKey::from_entry(latest);
                slot.schedule = ScheduleState::Ready(group_key);
                to_enqueue.push((key, group_key));
            }
        }
        for (key, group_key) in to_enqueue {
            self.enqueue_ready(key, group_key);
        }
        self.pending_latest = self.points.len();
        self.refresh_pending_period(|| now);
    }

    pub(crate) fn clear(&mut self) {
        self.advance_repair_generation();
        let app_instance_id = self.app_instance_id;
        let sink_session_generation = self.sink_session_generation;
        let has_connected_once = self.has_connected_once;
        let route_generation = self.route_generation;
        let repair_generation = self.repair_generation;
        let fencing_exhausted = self.fencing_exhausted;
        *self = Self {
            observations: mem::take(&mut self.observations),
            snapshot_admissions: self.snapshot_admissions.saturating_add(1),
            sink_session_generation,
            has_connected_once,
            repair_generation,
            fencing_exhausted,
            ..Self::new(self.policy, app_instance_id, route_generation)
        };
    }

    pub(crate) fn clear_snapshots(&mut self) {
        self.retain(|_| false);
        self.retain_lifecycle_devices(|_| false);
        self.reclaimable.clear();
        self.source_replay_required = false;
        self.repair_devices.clear();
        self.sweep_slot = None;
        self.repeat_sweep = false;
        self.refresh_pending_period(Instant::now);
    }

    pub(super) fn snapshot_admissions(&self) -> u64 {
        self.snapshot_admissions
    }

    /// Do not retire a point using a roster captured across a newer admission.
    pub(super) fn retain_snapshots(
        &mut self,
        admissions: u64,
        keep_device: impl Fn(i32) -> bool,
        keep_point: impl Fn(&CanonicalPointEntry) -> bool,
    ) -> bool {
        if admissions == u64::MAX || admissions != self.snapshot_admissions {
            return false;
        }
        self.retain(keep_point);
        self.retain_lifecycle_devices(&keep_device);
        self.repair_devices.retain(|id, _| keep_device(*id));
        self.refresh_pending_period(Instant::now);
        true
    }

    fn retain_lifecycle_devices(&mut self, keep: impl Fn(i32) -> bool) {
        self.announced.retain(|id, _| keep(*id));
        for hint in &mut self.split_groups {
            if hint.is_some_and(|key| !keep(key.device_id)) {
                *hint = None;
            }
        }
        self.connected_devices.retain(|device_id, device| {
            if keep(*device_id) {
                return true;
            }
            self.lifecycle_bytes = self.lifecycle_bytes.saturating_sub(device.bytes);
            false
        });
        self.replay_needed.retain(|device_id| keep(*device_id));
    }

    fn retain(&mut self, mut keep: impl FnMut(&CanonicalPointEntry) -> bool) {
        let mut removed_timers = Vec::new();
        self.points.retain(|key, slot| {
            if slot.latest.as_ref().is_some_and(|entry| keep(entry)) {
                return true;
            }
            self.reclaimable.remove(key);
            if let Some(latest) = slot.latest.take() {
                self.latest_bytes = self.latest_bytes.saturating_sub(latest.encoded_bytes());
            }
            self.pending_latest -= usize::from(slot.dirty && slot.in_flight.is_none());
            slot.dirty = false;
            if matches!(slot.schedule, ScheduleState::RetryScheduled) {
                removed_timers.push(*key);
            }
            slot.schedule = ScheduleState::Idle;
            slot.in_flight.is_some()
        });
        for key in removed_timers {
            self.retry_timers.remove(&key);
        }
        // Prune retired points from ready groups in a single pass.
        self.groups.retain(|group_key, group| {
            group.points.retain(|key| {
                self.points
                    .get(key)
                    .is_some_and(|slot| slot.schedule == ScheduleState::Ready(*group_key))
            });
            !group.points.is_empty()
        });
        self.device_groups.retain(|_, set| {
            set.retain(|group_key| self.groups.contains_key(group_key));
            !set.is_empty()
        });
        self.runnable_groups
            .retain(|group_key| self.groups.contains_key(group_key));
    }

    #[cfg(test)]
    fn total_ready_points(&self) -> usize {
        self.groups.values().map(|group| group.points.len()).sum()
    }
}

pub(crate) fn is_lifecycle(data: &NorthwardData) -> bool {
    matches!(
        data,
        NorthwardData::DeviceConnected(_) | NorthwardData::DeviceDisconnected(_)
    )
}

pub(crate) fn encoded_size(value: &impl Serialize, limit: usize) -> NGResult<usize> {
    measure_json_bytes(value, limit).map_err(|error| {
        NGError::Error(format!(
            "delivery payload exceeds budget or cannot serialize: {error}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use ng_gateway_models::{sample::PointSample, value::NGValue};
    use ng_gateway_sdk::{
        delivery_view::{BorrowedValue, DeliveryView},
        ffi::northward_binary::{encoded_len, BinaryFrameError},
        northward::model::DeviceConnectedData,
    };
    use serde_json::Value;

    fn batch_for(
        device_id: i32,
        scope: SnapshotScope,
        revision: u64,
        values: &[(i32, i64)],
    ) -> Arc<CanonicalSampleBatch> {
        let now = Utc::now();
        let samples = values
            .iter()
            .map(|(point_id, value)| {
                (
                    PointSample::observed(
                        *point_id,
                        Arc::from(format!("p{point_id}")),
                        NGValue::Int64(*value),
                        now,
                    ),
                    revision,
                    0,
                )
            })
            .collect();
        CanonicalSampleBatch::from_test_parts(
            device_id,
            "test-device",
            now,
            scope,
            HashMap::new(),
            samples,
        )
        .expect("valid test batch")
    }

    fn dispatch(revision: u64, values: &[(i32, i64)]) -> Arc<CanonicalSampleBatch> {
        batch_for(7, SnapshotScope::Telemetry, revision, values)
    }

    fn acknowledged(id: Uuid) -> Result<DeliveryReceipt, DeliveryFailure> {
        Ok(DeliveryReceipt {
            delivery_id: id,
            confirmation: DeliveryConfirmation::BrokerAcknowledged,
        })
    }

    fn test_ledger(policy: QueuePolicy) -> LatestDelivery {
        LatestDelivery::new(policy, NonZeroU64::MIN, RouteGeneration::initial())
    }

    fn reset_session(ledger: &mut LatestDelivery, now: Instant) {
        let next = ledger
            .current_fencing()
            .and_then(|fencing| fencing.sink_session_generation.checked_next())
            .unwrap_or_else(SessionGeneration::initial);
        ledger.set_session(Some(next), now);
    }

    #[test]
    fn disabled_offline_buffer_cannot_reserve_ordinary_events() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy {
            capacity: 1,
            buffer_enabled: false,
            buffer_capacity: 8,
            ..QueuePolicy::default()
        });
        let event = NorthwardData::DeviceConnected(DeviceConnectedData {
            device_id: 7,
            device_name: "test-device".into(),
            device_type: "test".into(),
        });
        assert_eq!(ledger.quota_retention().ordinary_events.limit.0, 1);
        assert!(ledger.reserve_event(&event)?);
        assert!(!ledger.reserve_event(&event)?);
        assert_eq!(ledger.quota_retention().refusals.ordinary_events.0, 1);
        ledger.release_event(&event, false)?;
        assert!(ledger.reserve_event(&event)?);
        Ok(())
    }

    #[test]
    fn quota_progress_counts_only_exact_current_native_completions() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let now = Instant::now();
        assert_eq!(ledger.quota_progress(now).last_completion_age_ms, None);
        assert!(ledger.admit(&dispatch(1, &[(1, 10)]), now)?);
        let old = ledger.next_attempt(now).expect("initial attempt");
        reset_session(&mut ledger, now);
        let current = ledger.next_attempt(now).expect("new session attempt");
        assert_eq!(
            ledger.complete(
                old.delivery_id,
                old.fencing,
                &acknowledged(old.delivery_id),
                now
            ),
            CompletionOutcome::Obsolete
        );
        assert_eq!(
            ledger.complete(
                current.delivery_id,
                current.fencing,
                &acknowledged(old.delivery_id),
                now
            ),
            CompletionOutcome::Blocked
        );
        assert_eq!(ledger.quota_progress(now).last_completion_age_ms, None);
        reset_session(&mut ledger, now);
        let attempt = ledger
            .next_attempt(now)
            .expect("repaired configuration attempt");
        assert_eq!(
            ledger.complete(
                attempt.delivery_id,
                attempt.fencing,
                &Ok(DeliveryReceipt {
                    delivery_id: attempt.delivery_id,
                    confirmation: DeliveryConfirmation::NotApplicable,
                }),
                now,
            ),
            CompletionOutcome::NotApplicable
        );
        assert_eq!(ledger.quota_progress(now).last_completion_age_ms, None);
        for (revision, confirmation) in [
            (2, DeliveryConfirmation::TransportFlushed),
            (3, DeliveryConfirmation::BrokerAcknowledged),
            (4, DeliveryConfirmation::AppliedLocally),
        ] {
            assert!(ledger.admit(&dispatch(revision, &[(1, revision as i64)]), now)?);
            let attempt = ledger.next_attempt(now).expect("new value attempt");
            assert_eq!(
                ledger.complete(
                    attempt.delivery_id,
                    attempt.fencing,
                    &Ok(DeliveryReceipt {
                        delivery_id: attempt.delivery_id,
                        confirmation,
                    }),
                    now,
                ),
                CompletionOutcome::Confirmed
            );
        }
        ledger.clear();
        let progress = ledger.quota_progress(now + Duration::from_millis(25));
        assert_eq!(progress.completions.transport_flushed.0, 1);
        assert_eq!(progress.completions.broker_acknowledged.0, 1);
        assert_eq!(progress.completions.applied_locally.0, 1);
        assert_eq!(progress.last_completion_age_ms, Some(QuotaAmount(25)));
        assert_eq!(ledger.quota_retention().latest_slots.used.0, 0);
        assert_eq!(ledger.quota_retention().latest_slots.peak.0, 1);
        assert_eq!(
            test_ledger(QueuePolicy::default())
                .quota_progress(now)
                .last_completion_age_ms,
            None
        );
        Ok(())
    }

    #[test]
    fn pending_delivery_age_uses_admission_and_exact_progress_across_revisions() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(
            ledger.quota_progress(at(50)).no_progress_pressure(),
            Some(QuotaAmount(0))
        );
        assert!(ledger.admit(&dispatch(1, &[(1, 10)]), at(100))?);
        let first = ledger.next_attempt(at(120)).expect("initial attempt");
        assert!(ledger.admit(&dispatch(2, &[(1, 20)]), at(300))?);
        assert!(ledger.quota_progress(at(90)).has_pending_work);
        assert_eq!(ledger.quota_progress(at(90)).no_progress_pressure(), None);
        assert_eq!(
            ledger.quota_progress(at(400)).no_progress_age_ms,
            Some(QuotaAmount(300))
        );
        reset_session(&mut ledger, at(410));
        assert_eq!(
            ledger.complete(
                first.delivery_id,
                first.fencing,
                &acknowledged(first.delivery_id),
                at(420)
            ),
            CompletionOutcome::Obsolete
        );
        assert_eq!(
            ledger.quota_progress(at(420)).no_progress_age_ms,
            Some(QuotaAmount(320))
        );
        let current = ledger.next_attempt(at(430)).expect("replay attempt");
        assert!(ledger.admit(&dispatch(3, &[(1, 30)]), at(440))?);
        assert_eq!(
            ledger.complete(
                current.delivery_id,
                current.fencing,
                &acknowledged(current.delivery_id),
                at(450)
            ),
            CompletionOutcome::Confirmed
        );
        assert_eq!(
            ledger.quota_progress(at(560)).no_progress_age_ms,
            Some(QuotaAmount(110))
        );
        let next = ledger.next_attempt(at(570)).expect("new revision");
        assert_eq!(
            ledger.complete(
                next.delivery_id,
                next.fencing,
                &acknowledged(next.delivery_id),
                at(600)
            ),
            CompletionOutcome::Confirmed
        );
        assert_eq!(ledger.quota_retention().latest_slots.used, QuotaAmount(1));
        assert!(!ledger.quota_progress(at(1_800)).has_pending_work);
        assert_eq!(ledger.quota_progress(at(1_800)).no_progress_age_ms, None);
        assert!(ledger.admit(&dispatch(4, &[(1, 40)]), at(1_900))?);
        let retired = ledger.next_attempt(at(1_900)).expect("last revision");
        ledger.clear_snapshots();
        assert_eq!(
            ledger.quota_progress(at(2_000)).no_progress_age_ms,
            Some(QuotaAmount(100))
        );
        assert_eq!(
            ledger.complete(
                retired.delivery_id,
                retired.fencing,
                &Err(DeliveryError::TimedOut.into()),
                at(2_100)
            ),
            CompletionOutcome::Retry
        );
        let idle = ledger.quota_progress(at(2_100));
        assert_eq!(idle.no_progress_pressure(), Some(QuotaAmount(0)));
        assert_eq!(idle.completions.broker_acknowledged, QuotaAmount(2));
        Ok(())
    }

    #[test]
    fn lifecycle_replay_is_work_only_until_its_event_retires() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let event = Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
            device_id: 7,
            device_name: "test-device".into(),
            device_type: "test".into(),
        }));
        assert!(ledger.reserve_event(&event)?);
        let now = Instant::now();
        assert!(ledger.quota_progress(now).has_pending_work);
        ledger.received_event(&event)?;
        ledger.release_event(&event, true)?;
        ledger.record_completion(DeliveryConfirmation::BrokerAcknowledged, now);
        assert!(ledger.quota_retention().ordinary_bytes.used.0 > 0);
        assert!(!ledger.quota_progress(now).has_pending_work);
        let reconnect = now + Duration::from_secs(10);
        reset_session(&mut ledger, reconnect);
        assert!(ledger.next_replay_event()?.is_some());
        assert_eq!(
            ledger
                .quota_progress(reconnect + Duration::from_secs(1))
                .no_progress_age_ms,
            Some(QuotaAmount(1_000))
        );
        ledger.release_event(&event, true)?;
        assert!(
            !ledger
                .quota_progress(reconnect + Duration::from_secs(2))
                .has_pending_work
        );
        Ok(())
    }

    /// One oversized unsent envelope is evidence about this active group,
    /// not just the first points that happened to be selected by the worker.
    #[test]
    fn a_full_unsent_group_does_not_repeat_the_same_encoding_failure_on_untouched_keys(
    ) -> NGResult<()> {
        let now = Instant::now();
        let items: Vec<_> = (100..132).map(|id| (id, 25)).collect();
        let source = dispatch(1, &items);
        let sample = &source.entries[0];
        let limit = sample.envelope_overhead_bytes + 8 * sample.sample_bytes + 7;
        let mut ledger = test_ledger(QueuePolicy {
            delivery_max_payload_bytes: limit as u64,
            ..QueuePolicy::default()
        });
        assert!(ledger.admit(&source, now)?);
        let mut received = BTreeSet::new();
        let mut rejected = 0;
        let mut requests = 0;
        while let Some(request) = ledger.next_attempt(now) {
            requests += 1;
            assert!(requests < items.len());
            assert_eq!(request.max_payload_bytes, limit);
            let DeliveryView::Telemetry(batch) = request.data.view() else {
                panic!("expected telemetry");
            };
            let count = batch.values.len();
            assert!(count > 0);
            let result = if count > 4 {
                assert_eq!(count, 8);
                rejected += 1;
                Err(DeliveryError::UnsentPayloadTooLarge.into())
            } else {
                for field in batch.values.iter() {
                    assert!(received.insert(field.point_id));
                }
                acknowledged(request.delivery_id)
            };
            ledger.complete(request.delivery_id, request.fencing, &result, now);
        }
        assert_eq!(received, (100..132).collect());
        assert_eq!(rejected, 1, "re-encoded an already refused full envelope");
        assert_eq!(requests, 9);
        assert!(!ledger.quota_progress(now).has_pending_work);
        Ok(())
    }

    #[test]
    fn only_a_current_full_unsent_attempt_can_narrow_other_points() -> NGResult<()> {
        let now = Instant::now();
        let items: Vec<_> = (100..132).map(|key| (key, 31)).collect();
        let source = dispatch(1, &items);
        let sample = &source.entries[0];
        let limit = sample.envelope_overhead_bytes
            + 8 * (sample.sample_bytes + 1)
            + sample.sample_bytes / 2;
        let policy = QueuePolicy {
            delivery_max_payload_bytes: limit as u64,
            ..QueuePolicy::default()
        };
        for cause in [
            DeliveryError::TimedOut,
            DeliveryError::Disconnected,
            DeliveryError::PayloadRejected("field".into()),
            DeliveryError::UnsentPayloadTooLarge,
        ] {
            let mut ledger = test_ledger(policy);
            ledger.admit(&source, now)?;
            let first = ledger.next_attempt(now).ok_or(NGError::DataAdmission)?;
            if matches!(cause, DeliveryError::UnsentPayloadTooLarge) {
                ledger.set_route_generation(
                    first
                        .fencing
                        .route_generation
                        .checked_next()
                        .ok_or(NGError::DataAdmission)?,
                    now,
                );
            }
            ledger.complete(first.delivery_id, first.fencing, &Err(cause.into()), now);
            let second = ledger.next_attempt(now).ok_or(NGError::DataAdmission)?;
            let DeliveryView::Telemetry(batch) = second.data.view() else {
                panic!("expected telemetry")
            };
            assert_eq!(batch.values.len(), 8);
        }
        // A small individually unencodable pair cannot poison a full group.
        let mut ledger = test_ledger(policy);
        ledger.admit(&dispatch(1, &[(98, 12), (99, 13)]), now)?;
        let tiny = ledger.next_attempt(now).ok_or(NGError::DataAdmission)?;
        ledger.admit(&source, now)?;
        let failure = Err(DeliveryError::UnsentPayloadTooLarge.into());
        ledger.complete(tiny.delivery_id, tiny.fencing, &failure, now);
        let next = ledger.next_attempt(now).ok_or(NGError::DataAdmission)?;
        let DeliveryView::Telemetry(batch) = next.data.view() else {
            panic!("expected telemetry")
        };
        assert_eq!(batch.values.len(), 8);
        Ok(())
    }

    #[test]
    fn packing_feedback_preserves_other_devices_and_expires_with_authority() -> NGResult<()> {
        let now = Instant::now();
        let entries: Vec<_> = (100..132).map(|id| (id, 25)).collect();
        let batch = dispatch(1, &entries);
        let sample = &batch.entries[0];
        let limit = sample.envelope_overhead_bytes
            + 8 * (sample.sample_bytes + 1)
            + sample.sample_bytes / 2;
        let mut ledger = test_ledger(QueuePolicy {
            delivery_max_payload_bytes: limit as u64,
            ..QueuePolicy::default()
        });
        ledger.admit(&batch, now)?;
        ledger.admit(&batch_for(8, SnapshotScope::Telemetry, 1, &entries), now)?;
        let attempt = ledger.next_attempt(now).ok_or(NGError::DataAdmission)?;
        assert_eq!(attempt.data.view().device_id(), 7);
        assert_eq!(
            ledger.complete(
                attempt.delivery_id,
                attempt.fencing,
                &Err(DeliveryError::UnsentPayloadTooLarge.into()),
                now
            ),
            CompletionOutcome::Split
        );
        for (id, count) in [(8, 8), (7, 4)] {
            let next = ledger.next_attempt(now).ok_or(NGError::DataAdmission)?;
            let DeliveryView::Telemetry(data) = next.data.view() else {
                panic!("expected telemetry")
            };
            assert_eq!((data.device_id, data.values.len()), (id, count));
            ledger.complete(
                next.delivery_id,
                next.fencing,
                &acknowledged(next.delivery_id),
                now,
            );
        }
        // New route: untried points may fill a whole envelope again.
        ledger.set_route_generation(
            attempt
                .fencing
                .route_generation
                .checked_next()
                .ok_or(NGError::DataAdmission)?,
            now,
        );
        for id in [8, 7] {
            let next = ledger.next_attempt(now).ok_or(NGError::DataAdmission)?;
            let DeliveryView::Telemetry(data) = next.data.view() else {
                panic!("expected telemetry")
            };
            assert_eq!((data.device_id, data.values.len()), (id, 8));
            ledger.complete(
                next.delivery_id,
                next.fencing,
                &acknowledged(next.delivery_id),
                now,
            );
        }
        Ok(())
    }

    #[test]
    fn unsent_batch_subdivision() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let now = Instant::now();
        let points: Vec<_> = (1..=9).map(|id| (id, i64::from(id))).collect();
        assert!(ledger.admit(&dispatch(1, &points), now)?);
        let mut confirmed = Vec::<i32>::new();
        let mut attempts = 0;
        let mut isolated = false;
        while let Some(request) = ledger.next_attempt(now) {
            attempts += 1;
            assert!(attempts <= 40, "unsent attempts must converge");
            let DeliveryView::Telemetry(data) = request.data.view() else {
                panic!("telemetry selection");
            };
            let ids: Vec<_> = data.values.iter().map(|p| p.point_id).collect();
            assert!(!ids.is_empty());
            let size_refusal = ids.len() > 2 || ids.contains(&3);
            let result = if size_refusal {
                Err(DeliveryError::UnsentPayloadTooLarge.into())
            } else {
                confirmed.extend(&ids);
                acknowledged(request.delivery_id)
            };
            let outcome = ledger.complete(request.delivery_id, request.fencing, &result, now);
            if size_refusal && ids.len() == 1 {
                assert_eq!(ids, [3]);
                assert_eq!(outcome, CompletionOutcome::Blocked);
                isolated = true;
            } else if size_refusal {
                assert_eq!(outcome, CompletionOutcome::Split);
            } else {
                assert_eq!(outcome, CompletionOutcome::Confirmed);
            }
            assert_eq!(
                ledger.complete(request.delivery_id, request.fencing, &result, now),
                CompletionOutcome::Obsolete
            );
        }
        confirmed.sort_unstable();
        assert_eq!(confirmed, [1, 2, 4, 5, 6, 7, 8, 9]);
        assert!(isolated);
        assert!(ledger.retry_timers.next_deadline().is_none());
        assert!(ledger.admit(&dispatch(2, &[(3, 99)]), now)?);
        let fixed = ledger
            .next_attempt(now)
            .expect("new revision of the irreducible point");
        assert_eq!(
            ledger.complete(
                fixed.delivery_id,
                fixed.fencing,
                &acknowledged(fixed.delivery_id),
                now
            ),
            CompletionOutcome::Confirmed
        );
        assert!(!ledger.quota_progress(now).has_pending_work);
        Ok(())
    }

    #[test]
    fn old_ack_cannot_clear_new_latest_and_one_point_has_one_attempt() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let now = Instant::now();
        assert!(ledger.admit(&dispatch(1, &[(1, 10)]), now)?);
        let first = ledger.next_attempt(now).expect("initial attempt");
        assert!(ledger.admit(&dispatch(2, &[(1, 20)]), now)?);
        assert!(ledger.next_attempt(now).is_none());
        assert_eq!(
            ledger.complete(
                first.delivery_id,
                first.fencing,
                &acknowledged(first.delivery_id),
                now
            ),
            CompletionOutcome::Confirmed
        );
        let second = ledger.next_attempt(now).expect("new value stays dirty");
        match second.data.view() {
            DeliveryView::Telemetry(data) => {
                assert!(matches!(
                    data.values.get(0).and_then(|s| s.value),
                    Some(BorrowedValue::Int64(20))
                ));
            }
            _ => panic!("expected telemetry"),
        }
        ledger.complete(
            second.delivery_id,
            second.fencing,
            &acknowledged(second.delivery_id),
            now,
        );
        assert!(ledger.next_attempt(now).is_none());
        Ok(())
    }

    #[test]
    fn failed_unchanged_value_retries_without_another_observation() -> NGResult<()> {
        let policy = QueuePolicy::default();
        let mut ledger = test_ledger(policy);
        let now = Instant::now();
        ledger.admit(&dispatch(1, &[(1, 10)]), now)?;
        let first = ledger.next_attempt(now).expect("initial attempt");
        ledger.complete(
            first.delivery_id,
            first.fencing,
            &Err(DeliveryError::TimedOut.into()),
            now,
        );
        assert!(ledger.next_attempt(now).is_none());
        let retry = ledger
            .next_attempt(now + Duration::from_millis(policy.delivery_retry_ms))
            .expect("unchanged state retries");
        assert_ne!(retry.delivery_id, first.delivery_id);
        assert_eq!(
            serde_json::to_value(retry.data.view().untagged())?,
            serde_json::to_value(first.data.view().untagged())?
        );
        Ok(())
    }

    #[test]
    fn reconnect_replays_full_latest_and_discards_old_receipts() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let now = Instant::now();
        ledger.admit(&dispatch(1, &[(1, 10), (2, 20)]), now)?;
        let first = ledger.next_attempt(now).expect("batched initial attempt");
        ledger.complete(
            first.delivery_id,
            first.fencing,
            &acknowledged(first.delivery_id),
            now,
        );
        assert!(ledger.next_attempt(now).is_none());
        reset_session(&mut ledger, now);
        let replay = ledger.next_attempt(now).expect("full replay");
        assert!(
            matches!(replay.data.view(), DeliveryView::Telemetry(data) if data.values.len() == 2)
        );
        assert_eq!(
            ledger.complete(
                first.delivery_id,
                first.fencing,
                &acknowledged(first.delivery_id),
                now
            ),
            CompletionOutcome::Obsolete
        );
        assert!(
            ledger.next_attempt(now).is_none(),
            "old receipt must not release current attempt"
        );
        ledger.complete(
            replay.delivery_id,
            replay.fencing,
            &acknowledged(replay.delivery_id),
            now,
        );
        assert!(ledger.next_attempt(now).is_none());
        Ok(())
    }

    #[test]
    fn permanent_failure_blocks_new_values_until_session_replay() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let now = Instant::now();
        ledger.admit(&dispatch(1, &[(1, 10)]), now)?;
        let first = ledger.next_attempt(now).expect("initial attempt");
        assert_eq!(
            ledger.complete(
                first.delivery_id,
                first.fencing,
                &Err(DeliveryError::ConfigurationRejected("mapping".into()).into()),
                now
            ),
            CompletionOutcome::Blocked
        );
        ledger.admit(&dispatch(2, &[(1, 20)]), now)?;
        assert!(ledger.next_attempt(now + Duration::from_secs(60)).is_none());
        reset_session(&mut ledger, now);
        assert!(ledger.next_attempt(now).is_some());
        Ok(())
    }

    #[test]
    fn bounds_reject_entire_snapshot_without_partial_admission() -> NGResult<()> {
        let policy = QueuePolicy {
            latest_capacity: 1,
            ..QueuePolicy::default()
        };
        let mut ledger = test_ledger(policy);
        assert!(!ledger.admit(&dispatch(1, &[(1, 10), (2, 20)]), Instant::now())?);
        assert!(ledger.points.is_empty());
        assert!(CanonicalSampleBatch::from_test_parts(
            7,
            "test-device",
            Utc::now(),
            SnapshotScope::Telemetry,
            HashMap::new(),
            vec![(
                PointSample::observed(1, Arc::from("p1"), NGValue::Int64(10), Utc::now()),
                0,
                0
            )]
        )
        .is_err());
        assert_eq!(ledger.quota_retention().refusals.latest_slots.0, 1);
        assert!(ledger.admit(&dispatch(1, &[(1, 10)]), Instant::now())?);
        assert!(!ledger.admit(&dispatch(2, &[(2, 20)]), Instant::now())?);
        let live = ledger.quota_retention();
        assert_eq!(live.latest_slots.used.0, 1);
        assert_eq!(live.latest_slots.peak.0, 1);
        assert_eq!(live.refusals.latest_slots.0, 2);
        assert!(live.ordinary_bytes.used.0 > 0);
        ledger.clear_snapshots();
        let reclaimed = ledger.quota_retention();
        assert_eq!(reclaimed.latest_slots.used.0, 0);
        assert_eq!(reclaimed.latest_slots.peak, live.latest_slots.peak);
        assert_eq!(reclaimed.ordinary_bytes.used.0, 0);
        assert_eq!(reclaimed.ordinary_bytes.peak, live.ordinary_bytes.peak);
        Ok(())
    }

    #[test]
    fn lifecycle_confirmation_is_a_barrier_for_snapshot_submission() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let now = Instant::now();
        let event = NorthwardData::DeviceConnected(DeviceConnectedData {
            device_id: 7,
            device_name: "test-device".into(),
            device_type: "test".into(),
        });
        assert!(ledger.reserve_event(&event)?);
        ledger.admit(&dispatch(1, &[(1, 10)]), now)?;
        assert!(ledger.next_attempt(now).is_none());
        ledger.release_event(&event, false)?;
        assert!(ledger.next_attempt(now).is_some());
        Ok(())
    }

    #[test]
    fn batch_pruning_visits_each_slot_once_and_retains_exact_namespaces() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let now = Instant::now();
        for id in 1..=24 {
            let telemetry = batch_for(id, SnapshotScope::Telemetry, 1, &[(1, 10), (2, 20)]);
            let attributes = batch_for(id, SnapshotScope::ClientAttribute, 1, &[(1, 10)]);
            assert!(ledger.admit(&telemetry, now)?);
            assert!(ledger.admit(&attributes, now)?);
        }
        assert_eq!((ledger.points.len(), ledger.total_ready_points()), (72, 72));
        let previous_bytes = ledger.latest_bytes;

        assert!(ledger.retain_snapshots(
            ledger.snapshot_admissions(),
            |_| true,
            |p| p.scope == SnapshotScope::Telemetry && p.sample.point_id == 1
        ));

        assert_eq!(ledger.points.len(), 24);
        assert_eq!(ledger.pending_latest, 24);
        assert_eq!(ledger.total_ready_points(), 24);
        assert!(ledger
            .points
            .values()
            .filter_map(|slot| slot.latest.as_ref())
            .all(|key| key.scope == SnapshotScope::Telemetry && key.sample.point_id == 1));
        assert!(ledger.latest_bytes < previous_bytes);
        assert_eq!(
            ledger.latest_bytes,
            ledger
                .points
                .values()
                .filter_map(|slot| slot.latest.as_ref())
                .map(|point| point.encoded_bytes())
                .sum::<usize>(),
        );
        let mut visited = 0;
        ledger.retain(|_| {
            visited += 1;
            true
        });
        assert_eq!(visited, 24);
        Ok(())
    }

    #[test]
    fn expired_pruning_roster_preserves_new_unissued_delivery() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let now = Instant::now();
        let admissions = ledger.snapshot_admissions();

        assert!(ledger.admit(&dispatch(1, &[(1, 20)]), now)?);
        assert!(!ledger.retain_snapshots(admissions, |id| id == 7, |_| false));
        assert!(
            ledger.next_attempt(now).is_some(),
            "an older point roster retired a newly accepted, unissued value"
        );
        Ok(())
    }

    #[test]
    fn batch_pruning_then_readding_point_keeps_old_attempt_fenced() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let now = Instant::now();

        assert!(ledger.admit(&dispatch(1, &[(1, 10)]), now)?);
        let first = ledger.next_attempt(now).expect("initial attempt");
        let witness = ledger.snapshot_admissions();
        assert!(ledger.retain_snapshots(witness, |id| id == 7, |_| false));
        assert_eq!(ledger.latest_bytes, 0);
        assert_eq!(
            ledger.pending_latest, 1,
            "the removal retained one in-flight owner"
        );
        assert!(ledger.admit(&dispatch(2, &[(1, 20)]), now)?);
        assert!(!ledger.retain_snapshots(witness, |id| id == 7, |_| false));
        assert!(ledger.next_attempt(now).is_none());
        assert_eq!(
            ledger.complete(
                first.delivery_id,
                first.fencing,
                &acknowledged(first.delivery_id),
                now
            ),
            CompletionOutcome::Confirmed,
        );
        let second = ledger.next_attempt(now).expect("replacement stays dirty");
        assert_ne!(second.delivery_id, first.delivery_id);
        let DeliveryView::Telemetry(data) = second.data.view() else {
            panic!("expected telemetry");
        };
        assert!(matches!(
            data.values.get(0).and_then(|s| s.value),
            Some(BorrowedValue::Int64(20))
        ));
        assert_eq!(
            ledger.complete(
                first.delivery_id,
                first.fencing,
                &acknowledged(first.delivery_id),
                now
            ),
            CompletionOutcome::Obsolete,
        );
        assert_eq!(ledger.pending_latest, 1);
        ledger.complete(
            second.delivery_id,
            second.fencing,
            &acknowledged(second.delivery_id),
            now,
        );
        assert_eq!(ledger.pending_latest, 0);
        assert!(ledger.next_attempt(now).is_none());
        Ok(())
    }

    #[test]
    fn not_applicable_is_preserved_as_its_own_confirmation_kind() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let now = Instant::now();
        ledger.admit(&dispatch(1, &[(1, 10)]), now)?;
        let first = ledger.next_attempt(now).expect("initial attempt");
        assert_eq!(
            ledger.complete(
                first.delivery_id,
                first.fencing,
                &Ok(DeliveryReceipt {
                    delivery_id: first.delivery_id,
                    confirmation: DeliveryConfirmation::NotApplicable
                }),
                now
            ),
            CompletionOutcome::NotApplicable
        );
        assert!(ledger.next_attempt(now).is_none());
        Ok(())
    }

    #[test]
    fn retired_session_ack_and_permanent_failure_leave_the_replayed_revision_in_flight(
    ) -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let now = Instant::now();
        ledger.admit(&dispatch(1, &[(1, 10)]), now)?;
        let first = ledger
            .next_attempt(now)
            .ok_or_else(|| NGError::Error("first attempt missing".into()))?;
        reset_session(&mut ledger, now);
        let second = ledger
            .next_attempt(now)
            .ok_or_else(|| NGError::Error("second attempt missing".into()))?;
        reset_session(&mut ledger, now);
        let current = ledger
            .next_attempt(now)
            .ok_or_else(|| NGError::Error("replay missing".into()))?;
        assert_eq!(
            ledger.complete(
                first.delivery_id,
                first.fencing,
                &acknowledged(first.delivery_id),
                now
            ),
            CompletionOutcome::Obsolete
        );
        assert_eq!(
            ledger.complete(
                second.delivery_id,
                second.fencing,
                &Err(DeliveryError::ConfigurationRejected("retired mapping".into()).into()),
                now
            ),
            CompletionOutcome::Obsolete
        );
        assert!(ledger.next_attempt(now).is_none());
        assert_eq!(
            ledger.complete(
                current.delivery_id,
                current.fencing,
                &acknowledged(current.delivery_id),
                now
            ),
            CompletionOutcome::Confirmed
        );
        assert!(ledger.next_attempt(now).is_none());
        Ok(())
    }

    #[test]
    fn canonical_envelope_measurement() -> NGResult<()> {
        let now = Utc::now();
        let mut metadata: HashMap<String, Value> = HashMap::new();
        metadata.insert("escaped".into(), serde_json::json!({"x": ["\n", 1]}));
        let batch = CanonicalSampleBatch::from_test_parts(
            7,
            "sensor/温度\"",
            now,
            SnapshotScope::Telemetry,
            metadata,
            vec![
                (
                    PointSample::observed(5, Arc::from("p5"), NGValue::Int64(9), now),
                    1,
                    0,
                ),
                (
                    PointSample::observed(6, Arc::from("p6"), NGValue::Int64(11), now),
                    1,
                    0,
                ),
            ],
        )
        .map_err(|msg| NGError::Error(msg.into()))?;
        assert!(Arc::ptr_eq(
            &batch.entries[0].device_name,
            &batch.entries[1].device_name
        ));
        for entry in batch.entries.iter() {
            let actual = serde_json::to_vec(&entry.build_envelope(vec![entry.sample.clone()]))
                .map_err(|cause| NGError::StdError(Box::new(cause)))?;
            assert_eq!(entry.encoded_bytes(), actual.len());
        }
        let exact = batch
            .entries
            .iter()
            .map(|entry| entry.encoded_bytes())
            .max()
            .ok_or(NGError::DataAdmission)?;
        let mut ok_ledger = test_ledger(QueuePolicy {
            delivery_max_payload_bytes: exact as u64,
            ..QueuePolicy::default()
        });
        assert!(ok_ledger.admit(&batch, Instant::now())?);
        let mut small_ledger = test_ledger(QueuePolicy {
            delivery_max_payload_bytes: (exact - 1) as u64,
            ..QueuePolicy::default()
        });
        let at = Instant::now();
        assert!(small_ledger.admit(&batch, at)?);
        let first = small_ledger
            .next_attempt(at)
            .expect("an individually encodable point");
        assert!(encoded_len(first.data.view(), exact - 1).is_ok());
        Ok(())
    }

    #[test]
    fn payload_budget_and_scope_identity_are_independent() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let now = Instant::now();
        let telemetry = batch_for(7, SnapshotScope::Telemetry, 1, &[(1, 10)]);
        let attributes = batch_for(7, SnapshotScope::ClientAttribute, 1, &[(1, 10)]);
        ledger.admit(&telemetry, now)?;
        ledger.admit(&attributes, now)?;
        let first = ledger.next_attempt(now).expect("first scope");
        let second = ledger
            .next_attempt(now)
            .expect("second scope has an independent point key");
        assert_ne!(first.delivery_id, second.delivery_id);
        assert!(ledger.next_attempt(now).is_none());
        let mut limited = test_ledger(QueuePolicy {
            delivery_max_payload_bytes: 10,
            ..QueuePolicy::default()
        });
        assert!(limited.admit(&dispatch(1, &[(1, 10)]), now)?);
        let single = limited
            .next_attempt(now)
            .expect("attempt against the actual wire ceiling");
        assert!(matches!(
            encoded_len(single.data.view(), 10),
            Err(BinaryFrameError::LimitExceeded)
        ));
        assert_eq!(
            limited.complete(
                single.delivery_id,
                single.fencing,
                &Err(DeliveryError::UnsentPayloadTooLarge.into()),
                now
            ),
            CompletionOutcome::Blocked
        );
        assert!(limited.next_attempt(now).is_none());
        Ok(())
    }

    fn binary_dispatch(revision: u64, observation: u64, size: usize) -> Arc<CanonicalSampleBatch> {
        let now = Utc::now();
        CanonicalSampleBatch::from_test_parts(
            7,
            "test-device",
            now,
            SnapshotScope::Telemetry,
            HashMap::new(),
            vec![(
                PointSample::observed(
                    1,
                    Arc::from("binary"),
                    NGValue::Binary(vec![b'x'; size].into()),
                    now,
                ),
                revision,
                observation,
            )],
        )
        .expect("binary batch")
    }

    #[test]
    fn obsolete_large_value_encoding_failure_does_not_block_new_small_value() -> NGResult<()> {
        let policy = QueuePolicy::default();
        let mut ledger = test_ledger(policy);
        let now = Instant::now();
        ledger.admit(&binary_dispatch(1, 0, 16_000), now)?;
        let large = ledger
            .next_attempt(now)
            .expect("large value admitted to native encoder");
        ledger.admit(&binary_dispatch(2, 0, 8), now)?;
        assert_eq!(
            ledger.complete(
                large.delivery_id,
                large.fencing,
                &Err(
                    DeliveryError::PayloadRejected("native encoding budget exceeded".into()).into()
                ),
                now
            ),
            CompletionOutcome::Retry
        );
        let small = ledger
            .next_attempt(now + Duration::from_millis(policy.delivery_retry_ms))
            .expect("new small semantic state remains deliverable");
        assert!(
            matches!(small.data.view(), DeliveryView::Telemetry(data) if matches!(data.values.get(0).and_then(|s| s.value), Some(BorrowedValue::Binary(bytes)) if bytes.len() == 8))
        );
        Ok(())
    }

    #[test]
    fn observation_cadence_does_not_retry_permanently_failed_semantic_revision() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        let now = Instant::now();
        ledger.admit(&binary_dispatch(1, 1, 16_000), now)?;
        let first = ledger.next_attempt(now).expect("first observation");
        ledger.complete(
            first.delivery_id,
            first.fencing,
            &Err(DeliveryError::PayloadRejected("native encoding budget exceeded".into()).into()),
            now,
        );
        ledger.admit(&binary_dispatch(1, 2, 16_000), now)?;
        assert!(
            ledger.next_attempt(now + Duration::from_secs(60)).is_none(),
            "Always cadence must not defeat semantic blocking"
        );
        ledger.admit(&binary_dispatch(2, 3, 8), now)?;
        assert!(
            ledger.next_attempt(now).is_some(),
            "a changed semantic state must escape an obsolete encoding failure"
        );
        Ok(())
    }

    #[test]
    fn delivery_fencing_tracks_authoritative_generations_and_rejects_stale_completions(
    ) -> NGResult<()> {
        let instance_id = NonZeroU64::new(42).ok_or(NGError::DataAdmission)?;
        let route_v1 = RouteGeneration::from_raw(3).ok_or(NGError::DataAdmission)?;
        let route_v2 = route_v1.checked_next().ok_or(NGError::DataAdmission)?;
        let mut ledger = LatestDelivery::new(QueuePolicy::default(), instance_id, route_v1);
        let now = Instant::now();
        ledger.admit(&dispatch(1, &[(1, 100)]), now)?;
        let first = ledger.next_attempt(now).expect("initial fenced attempt");
        assert_eq!(first.fencing.app_instance_id, 42);
        assert_eq!(
            first.fencing.sink_session_generation,
            SessionGeneration::initial()
        );
        assert_eq!(first.fencing.route_generation, route_v1);
        assert_eq!(first.fencing.repair_generation, RepairGeneration::initial());

        let mut forged_instance = first.fencing;
        forged_instance.app_instance_id = 99;
        assert_eq!(
            ledger.complete(
                first.delivery_id,
                forged_instance,
                &acknowledged(first.delivery_id),
                now
            ),
            CompletionOutcome::Obsolete
        );
        assert!(ledger.quota_progress(now).has_pending_work);

        ledger.set_route_generation(route_v2, now);
        let re_routed = ledger.next_attempt(now).expect("re-routed attempt");
        assert_eq!(re_routed.fencing.route_generation, route_v2);
        assert_eq!(
            ledger.complete(
                first.delivery_id,
                first.fencing,
                &acknowledged(first.delivery_id),
                now
            ),
            CompletionOutcome::Obsolete
        );
        assert!(ledger.quota_progress(now).has_pending_work);

        let session_v2 = SessionGeneration::initial()
            .checked_next()
            .ok_or(NGError::DataAdmission)?;
        ledger.set_session(Some(SessionGeneration::initial()), now);
        ledger.set_session(None, now);
        assert!(ledger.next_attempt(now).is_none());
        ledger.set_session(Some(session_v2), now);
        let replayed = ledger.next_attempt(now).expect("replayed attempt");
        assert_eq!(replayed.fencing.app_instance_id, 42);
        assert_eq!(replayed.fencing.sink_session_generation, session_v2);
        assert_eq!(replayed.fencing.route_generation, route_v2);
        assert_eq!(
            replayed.fencing.repair_generation,
            RepairGeneration::initial()
                .checked_next()
                .ok_or(NGError::DataAdmission)?
        );

        assert_eq!(
            ledger.complete(
                re_routed.delivery_id,
                re_routed.fencing,
                &acknowledged(re_routed.delivery_id),
                now
            ),
            CompletionOutcome::Obsolete
        );
        assert!(ledger.quota_progress(now).has_pending_work);
        assert_eq!(
            ledger.complete(
                replayed.delivery_id,
                replayed.fencing,
                &acknowledged(replayed.delivery_id),
                now
            ),
            CompletionOutcome::Confirmed
        );
        assert!(!ledger.quota_progress(now).has_pending_work);
        Ok(())
    }

    #[test]
    fn group_fair_scheduling_prevents_large_device_from_starving_small_device() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy {
            delivery_max_in_flight: 8,
            latest_capacity: 2048,
            latest_max_bytes: 64 * 1024 * 1024,
            delivery_max_payload_bytes: 1024 * 1024,
            ..QueuePolicy::default()
        });
        let now = Instant::now();
        // Large device (600 points > MAX_POINTS_PER_QUANTUM=256) admitted first, then 1-point device.
        let large_pts: Vec<(i32, i64)> = (1..=600).map(|id| (id, id as i64)).collect();
        let large = batch_for(100, SnapshotScope::Telemetry, 1, &large_pts);
        let small = batch_for(200, SnapshotScope::Telemetry, 1, &[(1, 42)]);
        assert!(ledger.admit(&large, now)?);
        assert!(ledger.admit(&small, now)?);

        let first = ledger.next_attempt(now).expect("first quantum from large");
        assert_eq!(first.data.view().device_id(), 100);
        let second = ledger
            .next_attempt(now)
            .expect("small device must run before large device drains all remaining quanta");
        assert_eq!(second.data.view().device_id(), 200);
        let third = ledger.next_attempt(now).expect("second quantum from large");
        assert_eq!(third.data.view().device_id(), 100);
        Ok(())
    }

    #[test]
    fn retry_timer_index_replaces_existing_entry_and_visits_only_due_points() -> NGResult<()> {
        let policy = QueuePolicy {
            delivery_max_in_flight: 16,
            delivery_retry_ms: 500,
            ..QueuePolicy::default()
        };
        let mut ledger = test_ledger(policy);
        let t0 = Instant::now();
        assert!(ledger.admit(&batch_for(1, SnapshotScope::Telemetry, 1, &[(1, 10)]), t0)?);
        assert!(ledger.admit(&batch_for(2, SnapshotScope::Telemetry, 1, &[(2, 20)]), t0)?);

        let a1 = ledger.next_attempt(t0).expect("dev 1 attempt");
        let a2 = ledger.next_attempt(t0).expect("dev 2 attempt");

        // Fail dev 1 at t0 (due at t0+500ms) and dev 2 at t0+200ms (due at t0+700ms).
        ledger.complete(
            a1.delivery_id,
            a1.fencing,
            &Err(DeliveryError::TimedOut.into()),
            t0,
        );
        ledger.complete(
            a2.delivery_id,
            a2.fencing,
            &Err(DeliveryError::TimedOut.into()),
            t0 + Duration::from_millis(200),
        );
        assert_eq!(ledger.retry_timers.len(), 2);
        assert_eq!(
            ledger.next_retry_deadline(),
            Some(t0 + Duration::from_millis(500))
        );

        // Before 500ms nothing is due.
        assert!(ledger
            .next_attempt(t0 + Duration::from_millis(499))
            .is_none());

        // At 500ms ONLY dev 1 becomes due; dev 2 remains in retry index.
        let retry1 = ledger
            .next_attempt(t0 + Duration::from_millis(500))
            .expect("dev 1 due");
        assert_eq!(retry1.data.view().device_id(), 1);
        assert_eq!(ledger.retry_timers.len(), 1);
        assert!(ledger
            .next_attempt(t0 + Duration::from_millis(500))
            .is_none());

        // Failing dev 1 repeatedly keeps timer count bounded to <= 1 per point.
        ledger.complete(
            retry1.delivery_id,
            retry1.fencing,
            &Err(DeliveryError::TimedOut.into()),
            t0 + Duration::from_millis(500),
        );
        assert_eq!(ledger.retry_timers.len(), 2);

        // Superseding dev 1 with revision 2 cancels its retry timer immediately.
        assert!(ledger.admit(
            &batch_for(1, SnapshotScope::Telemetry, 2, &[(1, 99)]),
            t0 + Duration::from_millis(510)
        )?);
        assert_eq!(ledger.retry_timers.len(), 1);
        let immediate = ledger
            .next_attempt(t0 + Duration::from_millis(510))
            .expect("superseded point immediately ready");
        assert_eq!(immediate.data.view().device_id(), 1);
        Ok(())
    }

    #[test]
    fn a_second_sweep_revisits_the_already_scanned_prefix_without_discarding_the_cursor(
    ) -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy::default());
        ledger.request_sweep();
        ledger.refill_repairs(1, |_| Some(7));
        let prefix = ledger.next_repair().ok_or(NGError::DataAdmission)?;
        assert_eq!(prefix.offset, 0);
        ledger.finish_repair(prefix, Some(64), true);

        // Two concurrent nonblocking offers for the prefix lost the race
        // with this destination. Their notifications may coalesce.
        ledger.request_sweep();
        ledger.request_sweep();
        ledger.refill_repairs(1, |_| Some(7));
        let tail = ledger.next_repair().ok_or(NGError::DataAdmission)?;
        assert_eq!((tail.device_id, tail.offset), (7, 64));
        ledger.refill_repairs(1, |_| Some(7));
        ledger.finish_repair(tail, None, true);
        let retry = ledger.next_repair().ok_or(NGError::DataAdmission)?;
        assert_eq!((retry.device_id, retry.offset), (7, 0));
        ledger.finish_repair(retry, None, true);
        assert!(!ledger.has_repair_devices());
        Ok(())
    }

    #[test]
    fn device_repair_survives_backpressure_incremental_admission_and_overflow() -> NGResult<()> {
        let mut ledger = test_ledger(QueuePolicy {
            latest_capacity: 2,
            ..QueuePolicy::default()
        });
        for id in [7, 8, 9] {
            ledger.mark_repair_device(id);
        }
        let first = ledger.next_repair().ok_or(NGError::DataAdmission)?;
        ledger.finish_repair(first, None, false);
        assert!(ledger.admit(&dispatch(1, &[(1, 2)]), Instant::now())?);
        let other = ledger.next_repair().ok_or(NGError::DataAdmission)?;
        assert_eq!(other.device_id, 8);
        ledger.finish_repair(other, None, true);
        ledger.refill_repairs(1, |_| Some(9));
        let overflow = ledger.next_repair().ok_or(NGError::DataAdmission)?;
        assert_eq!(overflow.device_id, 9);
        ledger.finish_repair(overflow, None, true);
        let first = ledger.next_repair().ok_or(NGError::DataAdmission)?;
        assert_eq!((first.device_id, first.offset, first.limit), (7, 0, 1));
        ledger.finish_repair(first, Some(1), true);
        let rest = ledger.next_repair().ok_or(NGError::DataAdmission)?;
        assert_eq!(rest.offset, 1);
        ledger.finish_repair(rest, None, true);
        assert!(!ledger.has_repair_devices());
        Ok(())
    }

    #[test]
    fn confirmed_source_backed_points_make_room_and_reconnect_reconciles_the_source() -> NGResult<()>
    {
        let mut ledger = test_ledger(QueuePolicy {
            latest_capacity: 1,
            ..QueuePolicy::default()
        });
        let now = Instant::now();
        let x = dispatch(1, &[(1, 12)]);
        let y = dispatch(1, &[(2, 35)]);
        ledger.set_announcement(x.device_id, x.entries[0].device_key, None);
        assert!(ledger.admit(&x, now)?);
        let sent = ledger.next_attempt(now).ok_or(NGError::DataAdmission)?;
        assert!(!ledger.admit(&y, now)?);
        ledger.complete(
            sent.delivery_id,
            sent.fencing,
            &acknowledged(sent.delivery_id),
            now,
        );
        assert!(ledger.admit(&y, now)?);
        assert_eq!(ledger.points.len(), 1);
        reset_session(&mut ledger, now);
        assert!(ledger.sweep_slot.is_some());
        Ok(())
    }

    #[test]
    fn scope_revocation_prunes_pending_retry_and_repair_and_fences_in_flight_acks() -> NGResult<()>
    {
        let route_v1 = RouteGeneration::initial();
        let route_v2 = route_v1.checked_next().ok_or(NGError::DataAdmission)?;
        let mut ledger = LatestDelivery::new(QueuePolicy::default(), NonZeroU64::MIN, route_v1);
        let now = Instant::now();
        assert!(ledger.admit(&batch_for(10, SnapshotScope::Telemetry, 1, &[(1, 11)]), now)?);
        assert!(ledger.admit(&batch_for(20, SnapshotScope::Telemetry, 1, &[(2, 22)]), now)?);
        ledger.mark_repair_device(20);
        let in_flight_20 = {
            let a = ledger.next_attempt(now).expect("first attempt");
            let b = ledger.next_attempt(now).expect("second attempt");
            if a.data.view().device_id() == 20 {
                a
            } else {
                b
            }
        };

        // Revoke device 20 while keeping device 10.
        ledger.revoke_scope(route_v2, |dev_id| dev_id == 10, now);
        assert!(!ledger.has_repair_devices());
        assert!(ledger
            .points
            .values()
            .filter_map(|s| s.latest.as_ref())
            .all(|e| e.device_id == 10));
        // Late ACK from revoked route_v1 is strictly obsolete.
        assert_eq!(
            ledger.complete(
                in_flight_20.delivery_id,
                in_flight_20.fencing,
                &acknowledged(in_flight_20.delivery_id),
                now
            ),
            CompletionOutcome::Obsolete
        );
        // Device 10 is still deliverable under route_v2.
        let kept = ledger
            .next_attempt(now)
            .expect("kept device re-armed under new route");
        assert_eq!(kept.data.view().device_id(), 10);
        assert_eq!(kept.fencing.route_generation, route_v2);
        Ok(())
    }

    #[test]
    fn canonical_batch_shares_point_entries_across_multiple_sinks_without_cloning() -> NGResult<()>
    {
        let batch = dispatch(1, &[(1, 100), (2, 200)]);
        let now = Instant::now();
        let mut sink_a = test_ledger(QueuePolicy::default());
        let mut sink_b = test_ledger(QueuePolicy::default());
        assert!(sink_a.admit(&batch, now)?);
        assert!(sink_b.admit(&batch, now)?);

        let key = batch.entries[0].point_key;
        let ptr_a = sink_a.points[&key]
            .latest
            .as_ref()
            .ok_or(NGError::DataAdmission)?;
        let ptr_b = sink_b.points[&key]
            .latest
            .as_ref()
            .ok_or(NGError::DataAdmission)?;
        assert!(
            Arc::ptr_eq(ptr_a, ptr_b),
            "multiple sinks must share the exact same CanonicalPointEntry allocation"
        );
        Ok(())
    }
}
