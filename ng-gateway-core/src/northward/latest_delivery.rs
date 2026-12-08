//! Per-destination latest-state delivery ledger, separate from event ordering.

use crate::{
    dirty_observation,
    native_operation::ComponentBackend,
    southward::snapshot_cache::{SnapshotDispatch, SnapshotRevision, SnapshotScope},
};
use chrono::{DateTime, Utc};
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
use ng_gateway_models::{
    sample::{PointSample, SampleOrigin},
    value::NGValue,
};
use ng_gateway_runtime::{
    admission::DataLease,
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::{
    admission::DataLease as SdkDataLease,
    allocation::Shared as SdkShared,
    delivery::{DeliveryConfirmation, DeliveryError, DeliveryReceipt, DeliveryRequest},
    northward::{
        model::{AttributeData, QueuePolicy, TelemetryData},
        NorthwardData,
    },
};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::{Debug, Formatter, Result as FmtResult},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    mem,
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct PointKey {
    device_id: i32,
    scope: SnapshotScope,
    point_id: i32,
}

/// Sorted by device ID; each device's point buffer is sorted by (scope, point ID).
pub(super) type SnapshotRoster = Buffer<(i32, Buffer<(SnapshotScope, i32)>)>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct RevisionToken {
    origin: SampleOrigin,
    semantic: u64,
    observation: u64,
}

impl RevisionToken {
    fn same_semantic_state(&self, other: &Self) -> bool {
        self.origin == other.origin && self.semantic == other.semantic
    }
    fn precedes(&self, other: &Self) -> bool {
        let this = (
            &self.origin.config_epoch,
            &self.origin.session_epoch,
            &self.origin.source_epoch,
        );
        let that = (
            &other.origin.config_epoch,
            &other.origin.session_epoch,
            &other.origin.source_epoch,
        );
        this < that
            || (this == that
                && (self.semantic, self.observation) < (other.semantic, other.observation))
    }
}

#[derive(Clone, Debug)]
struct LatestPoint {
    key: PointKey,
    token: RevisionToken,
    sample: PointSample,
    device_name: Arc<str>,
    timestamp: DateTime<Utc>,
    metadata: Arc<HashMap<String, Value>>,
    bytes: usize,
}

struct PointSlot {
    latest: Option<LatestPoint>,
    in_flight: Option<Uuid>,
    dirty: bool,
    queued: bool,
    blocked: Option<BlockedRevision>,
    retry_at: Instant,
}

impl PointSlot {
    /// A clean cached point is idle. A retired point still owns its in-flight attempt.
    fn holds_work(&self) -> bool {
        self.dirty || self.in_flight.is_some()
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

/// Latest values and destination confirmation are deliberately different states.
pub(crate) struct LatestDelivery {
    policy: QueuePolicy,
    points: HashMap<PointKey, PointSlot>,
    ready: VecDeque<PointKey>,
    attempts: HashMap<Uuid, Vec<(PointKey, RevisionToken)>>,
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
    pub(crate) fn new(policy: QueuePolicy) -> Self {
        Self {
            policy,
            points: HashMap::new(),
            ready: VecDeque::new(),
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

    /// Validate the immutable data/revision pair and admit it atomically.
    pub(crate) fn admit(&mut self, dispatch: &SnapshotDispatch, now: Instant) -> NGResult<bool> {
        if dispatch.revisions.len() > self.policy.latest_capacity as usize {
            let refusals = &mut self.observations.refusals.latest_slots.0;
            *refusals = refusals.saturating_add(1);
            return Ok(false);
        }
        // Bound staging before cloning metadata or materializing per-point slots.
        encoded_size(dispatch.data.as_ref(), self.retained_budget())?;
        let candidates = split_dispatch(dispatch, self.policy.delivery_max_payload_bytes as usize)?;
        let mut proposed_bytes = self.latest_bytes;
        let mut proposed_count = self.points.len();
        for candidate in &candidates {
            if let Some(slot) = self.points.get(&candidate.key) {
                if let Some(current) = &slot.latest {
                    if candidate.token.precedes(&current.token) {
                        continue;
                    }
                    proposed_bytes = proposed_bytes.saturating_sub(current.bytes);
                }
            } else {
                proposed_count += 1;
            }
            proposed_bytes = proposed_bytes
                .checked_add(candidate.bytes)
                .ok_or_else(|| NGError::Error("latest delivery byte accounting overflow".into()))?;
        }
        if proposed_count > self.policy.latest_capacity as usize {
            let refusals = &mut self.observations.refusals.latest_slots.0;
            *refusals = refusals.saturating_add(1);
            return Ok(false);
        }
        if proposed_bytes
            .saturating_add(self.event_bytes)
            .saturating_add(self.lifecycle_bytes)
            > self.retained_budget()
        {
            let refusals = &mut self.observations.refusals.ordinary_retained_bytes.0;
            *refusals = refusals.saturating_add(1);
            return Ok(false);
        }
        self.snapshot_admissions = self.snapshot_admissions.saturating_add(1);
        for candidate in candidates {
            let key = candidate.key;
            let slot = self.points.entry(key).or_insert_with(|| PointSlot {
                latest: None,
                in_flight: None,
                dirty: false,
                queued: false,
                blocked: None,
                retry_at: now,
            });
            let held = slot.holds_work();
            if let Some(current) = &slot.latest {
                if candidate.token.precedes(&current.token) {
                    continue;
                }
                let changed = current.token != candidate.token;
                let reconfigured =
                    current.token.origin.config_epoch != candidate.token.origin.config_epoch;
                self.latest_bytes = self.latest_bytes.saturating_sub(current.bytes);
                if changed {
                    if dirty_observation::enabled() {
                        if let (
                            true,
                            Some(NGValue::UInt16(previous)),
                            Some(NGValue::UInt16(next)),
                        ) = (
                            slot.in_flight.is_some()
                                || slot.queued && slot.dirty && slot.blocked.is_none(),
                            current.sample.value.as_ref(),
                            candidate.sample.value.as_ref(),
                        ) {
                            dirty_observation::superseded(
                                slot.in_flight,
                                key.point_id,
                                *previous,
                                *next,
                                now,
                            );
                        }
                    }
                    slot.dirty = true;
                    slot.retry_at = now;
                }
                if reconfigured
                    || slot.blocked.as_ref().is_some_and(|blocked| {
                        blocked.scope == RejectionScope::Revision
                            && !blocked.token.same_semantic_state(&candidate.token)
                    })
                {
                    slot.blocked = None;
                }
            } else {
                slot.dirty = true;
            }
            self.latest_bytes += candidate.bytes;
            slot.latest = Some(candidate);
            if slot.dirty && !slot.queued && slot.in_flight.is_none() && slot.blocked.is_none() {
                slot.queued = true;
                self.ready.push_back(key);
            }
            self.pending_latest += usize::from(!held && slot.holds_work());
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
                "point state must use SnapshotDispatch".into(),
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
        if is_lifecycle(data) {
            if let Some(count) = self.lifecycle_barriers.get_mut(&data.device_id()) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.lifecycle_barriers.remove(&data.device_id());
                }
            }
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
        if let Some(old) = self.connected_devices.remove(&data.device_id()) {
            self.lifecycle_bytes = self.lifecycle_bytes.saturating_sub(old.bytes);
        }
        if matches!(data.as_ref(), NorthwardData::DeviceConnected(_)) {
            self.connected_devices.insert(
                data.device_id(),
                ConnectedDevice {
                    data: Arc::clone(data),
                    bytes,
                },
            );
            self.lifecycle_bytes += bytes;
        }
        self.replay_needed.remove(&data.device_id());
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

    /// Select a bounded batch; each selected point acquires exactly one attempt owner.
    pub(crate) fn next_attempt(&mut self, now: Instant) -> Option<DeliveryRequest> {
        if self.attempts.len() >= self.policy.delivery_max_in_flight as usize {
            return None;
        }
        let mut selected = Vec::new();
        let mut estimated_bytes = 0usize;
        let mut first: Option<LatestPoint> = None;
        let mut scans = dirty_observation::enabled().then_some((0, 0));
        for _ in 0..self.ready.len() {
            let key = self.ready.pop_front()?;
            if let Some((visited, _)) = &mut scans {
                *visited += 1;
            }
            let Some(slot) = self.points.get_mut(&key) else {
                continue;
            };
            slot.queued = false;
            let Some(point) = &slot.latest else { continue };
            if !slot.dirty || slot.in_flight.is_some() || slot.blocked.is_some() {
                continue;
            }
            let compatible = first.as_ref().is_none_or(|initial| {
                initial.key.device_id == key.device_id
                    && initial.key.scope == key.scope
                    && initial.device_name == point.device_name
                    && initial.metadata == point.metadata
            });
            if let Some((_, waiting)) = &mut scans {
                *waiting += usize::from(slot.retry_at > now);
            }
            if slot.retry_at > now
                || self.lifecycle_barriers.contains_key(&key.device_id)
                || self.replay_needed.contains(&key.device_id)
                || !compatible
                || estimated_bytes.saturating_add(point.bytes)
                    > self.policy.delivery_max_payload_bytes as usize
            {
                slot.queued = true;
                self.ready.push_back(key);
                continue;
            }
            estimated_bytes += point.bytes;
            if first.is_none() {
                first = Some(point.clone());
            }
            selected.push((key, point.token.clone(), point.sample.clone()));
        }
        if let Some((visited, waiting)) = scans {
            dirty_observation::scanned(visited, waiting, selected.len(), now);
        }
        let first = first?;
        let id = Uuid::new_v4();
        let mut revisions = Vec::with_capacity(selected.len());
        let mut samples = Vec::with_capacity(selected.len());
        for (key, token, sample) in selected {
            if let Some(slot) = self.points.get_mut(&key) {
                slot.in_flight = Some(id);
            }
            revisions.push((key, token));
            samples.push(sample);
        }
        dirty_observation::submitted(id, &samples, now);
        let data = point_envelope(&first, samples);
        self.attempts.insert(id, revisions);
        Some(DeliveryRequest {
            delivery_id: id,
            data: Arc::new(data).into(),
            deadline: now + Duration::from_millis(self.policy.delivery_timeout_ms),
            max_payload_bytes: self.policy.delivery_max_payload_bytes as usize,
        })
    }

    pub(crate) fn complete(
        &mut self,
        id: Uuid,
        result: &Result<DeliveryReceipt, DeliveryFailure>,
        now: Instant,
    ) -> CompletionOutcome {
        let Some(revisions) = self.attempts.remove(&id) else {
            return CompletionOutcome::Obsolete;
        };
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
        if dirty_observation::enabled() {
            dirty_observation::completed(
                id,
                matches!(result, Ok(receipt) if receipt.confirmation == DeliveryConfirmation::BrokerAcknowledged),
                now,
            );
        }
        let outcome = match result {
            Ok(receipt) if receipt.confirmation == DeliveryConfirmation::NotApplicable => {
                CompletionOutcome::NotApplicable
            }
            Ok(receipt) => {
                self.record_completion(receipt.confirmation, now);
                CompletionOutcome::Confirmed
            }
            Err(DeliveryFailure {
                error: DeliveryError::PayloadRejected(_) | DeliveryError::ConfigurationRejected(_),
                ..
            }) => CompletionOutcome::Blocked,
            Err(_) => CompletionOutcome::Retry,
        };
        let mut any_blocked = false;
        for (key, token) in revisions {
            let Some(slot) = self.points.get_mut(&key) else {
                continue;
            };
            if slot.in_flight != Some(id) {
                continue;
            }
            slot.in_flight = None;
            let Some(latest) = &slot.latest else {
                self.points.remove(&key);
                self.pending_latest -= 1;
                continue;
            };
            match result {
                Ok(_) => {
                    slot.dirty = latest.token != token;
                }
                Err(DeliveryFailure {
                    error:
                        DeliveryError::PayloadRejected(_) | DeliveryError::ConfigurationRejected(_),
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
                    slot.retry_at = now + Duration::from_millis(self.policy.delivery_retry_ms);
                    dirty_observation::scheduled_retry(key.point_id, now);
                }
            }
            if slot.dirty && slot.blocked.is_none() && !slot.queued {
                slot.queued = true;
                self.ready.push_back(key);
            }
            self.pending_latest -= usize::from(!slot.holds_work());
        }
        self.refresh_pending_period(|| now);
        if outcome == CompletionOutcome::Blocked && !any_blocked {
            CompletionOutcome::Retry
        } else {
            outcome
        }
    }

    /// The old session's tickets are invalidated before a new full-state replay.
    pub(crate) fn reset_session(&mut self, now: Instant) {
        self.attempts.clear();
        self.ready.clear();
        self.replay_needed = self
            .connected_devices
            .keys()
            .filter(|device_id| !self.lifecycle_barriers.contains_key(device_id))
            .copied()
            .collect();
        self.points.retain(|_, slot| slot.latest.is_some());
        for (key, slot) in &mut self.points {
            slot.in_flight = None;
            slot.blocked = None;
            slot.dirty = true;
            slot.queued = true;
            slot.retry_at = now;
            self.ready.push_back(*key);
        }
        self.pending_latest = self.points.len();
        self.refresh_pending_period(|| now);
    }

    pub(crate) fn clear(&mut self) {
        *self = Self {
            observations: mem::take(&mut self.observations),
            snapshot_admissions: self.snapshot_admissions.saturating_add(1),
            ..Self::new(self.policy)
        };
    }

    pub(crate) fn clear_snapshots(&mut self) {
        self.retain(|_| false);
        self.retain_lifecycle_devices(|_| false);
        self.refresh_pending_period(Instant::now);
    }

    pub(super) fn snapshot_admissions(&self) -> u64 {
        self.snapshot_admissions
    }

    /// Do not retire a point using a roster captured across a newer admission.
    pub(super) fn retain_snapshots(&mut self, live: &SnapshotRoster, admissions: u64) -> bool {
        if admissions == u64::MAX || admissions != self.snapshot_admissions {
            return false;
        }
        let find_device = |device_id| live.binary_search_by_key(&device_id, |(id, _)| *id);
        self.retain(|key| {
            find_device(key.device_id).is_ok_and(|device| {
                live[device]
                    .1
                    .binary_search(&(key.scope, key.point_id))
                    .is_ok()
            })
        });
        self.retain_lifecycle_devices(|device_id| find_device(device_id).is_ok());
        self.refresh_pending_period(Instant::now);
        true
    }

    fn retain_lifecycle_devices(&mut self, keep: impl Fn(i32) -> bool) {
        self.connected_devices.retain(|device_id, device| {
            if keep(*device_id) {
                return true;
            }
            self.lifecycle_bytes = self.lifecycle_bytes.saturating_sub(device.bytes);
            false
        });
        self.replay_needed.retain(|device_id| keep(*device_id));
    }

    fn retain(&mut self, mut keep: impl FnMut(&PointKey) -> bool) {
        self.points.retain(|key, slot| {
            if keep(key) {
                return true;
            }
            if let Some(latest) = slot.latest.take() {
                self.latest_bytes = self.latest_bytes.saturating_sub(latest.bytes);
            }
            self.pending_latest -= usize::from(slot.dirty && slot.in_flight.is_none());
            slot.dirty = false;
            slot.queued = false;
            slot.in_flight.is_some()
        });
        self.ready
            .retain(|key| self.points.get(key).is_some_and(|slot| slot.queued));
    }
}

pub(crate) fn is_lifecycle(data: &NorthwardData) -> bool {
    matches!(
        data,
        NorthwardData::DeviceConnected(_) | NorthwardData::DeviceDisconnected(_)
    )
}

fn split_dispatch(dispatch: &SnapshotDispatch, max_bytes: usize) -> NGResult<Vec<LatestPoint>> {
    let device_id = dispatch.data.device_id();
    let mut revisions: HashMap<(SnapshotScope, i32), SnapshotRevision> = HashMap::new();
    for &revision in &dispatch.revisions {
        if revision.revision == 0
            || revisions
                .insert((revision.scope, revision.point_id), revision)
                .is_some()
        {
            return Err(NGError::Error(
                "snapshot has invalid or repeated revision identities".into(),
            ));
        }
    }
    let mut output = Vec::new();
    let mut append = |scope,
                      samples: &[PointSample],
                      device_name: &Arc<str>,
                      timestamp,
                      metadata: &Arc<HashMap<String, Value>>|
     -> NGResult<()> {
        let mut envelope_overhead = None;
        for sample in samples {
            let revision = revisions
                .remove(&(scope, sample.point_id))
                .ok_or_else(|| NGError::Error("snapshot sample has no exact revision".into()))?;
            let mut point = LatestPoint {
                key: PointKey {
                    device_id,
                    scope,
                    point_id: sample.point_id,
                },
                token: RevisionToken {
                    origin: sample.origin.clone(),
                    semantic: revision.revision,
                    observation: revision.observation_revision,
                },
                sample: sample.clone(),
                device_name: Arc::clone(device_name),
                timestamp,
                metadata: Arc::clone(metadata),
                bytes: 0,
            };
            // JSON keeps the array delimiters in an empty envelope. A one-element array
            // adds exactly the encoded sample, even for escaped names and nested metadata.
            let overhead = match envelope_overhead {
                Some(bytes) => bytes,
                None => *envelope_overhead.insert(encoded_size(
                    &point_envelope(&point, Vec::new()),
                    max_bytes,
                )?),
            };
            point.bytes = overhead + encoded_size(sample, max_bytes - overhead)?;
            output.push(point);
        }
        Ok(())
    };
    match dispatch.data.as_ref() {
        NorthwardData::Telemetry(data) => append(
            SnapshotScope::Telemetry,
            &data.values,
            &Arc::from(data.device_name.as_str()),
            data.timestamp,
            &Arc::new(data.metadata.clone()),
        )?,
        NorthwardData::Attributes(data) => {
            let device_name = Arc::from(data.device_name.as_str());
            let empty_metadata = Arc::default();
            append(
                SnapshotScope::ClientAttribute,
                &data.client_attributes,
                &device_name,
                data.timestamp,
                &empty_metadata,
            )?;
            append(
                SnapshotScope::SharedAttribute,
                &data.shared_attributes,
                &device_name,
                data.timestamp,
                &empty_metadata,
            )?;
            append(
                SnapshotScope::ServerAttribute,
                &data.server_attributes,
                &device_name,
                data.timestamp,
                &empty_metadata,
            )?;
        }
        _ => {
            return Err(NGError::InvalidStateError(
                "snapshot delivery accepts point state only".into(),
            ))
        }
    }
    if !revisions.is_empty() {
        return Err(NGError::Error(
            "snapshot revision has no matching sample".into(),
        ));
    }
    Ok(output)
}

fn point_envelope(first: &LatestPoint, samples: Vec<PointSample>) -> NorthwardData {
    if first.key.scope == SnapshotScope::Telemetry {
        NorthwardData::Telemetry(TelemetryData {
            device_id: first.key.device_id,
            device_name: first.device_name.to_string(),
            timestamp: first.timestamp,
            values: samples,
            metadata: (*first.metadata).clone(),
        })
    } else {
        let mut attributes = AttributeData {
            device_id: first.key.device_id,
            device_name: first.device_name.to_string(),
            timestamp: first.timestamp,
            client_attributes: Vec::new(),
            shared_attributes: Vec::new(),
            server_attributes: Vec::new(),
        };
        match first.key.scope {
            SnapshotScope::ClientAttribute => attributes.client_attributes = samples,
            SnapshotScope::SharedAttribute => attributes.shared_attributes = samples,
            SnapshotScope::ServerAttribute => attributes.server_attributes = samples,
            SnapshotScope::Telemetry => {}
        }
        NorthwardData::Attributes(attributes)
    }
}

pub(crate) fn encoded_size(value: &impl Serialize, limit: usize) -> NGResult<usize> {
    let mut counter = SizeCounter { bytes: 0, limit };
    serde_json::to_writer(&mut counter, value).map_err(|error| {
        NGError::Error(format!(
            "delivery payload exceeds budget or cannot serialize: {error}"
        ))
    })?;
    Ok(counter.bytes)
}

struct SizeCounter {
    bytes: usize,
    limit: usize,
}

impl Write for SizeCounter {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        let new_size = self
            .bytes
            .checked_add(bytes.len())
            .filter(|size| *size <= self.limit)
            .ok_or_else(|| {
                IoError::new(
                    StdErrorKind::InvalidData,
                    "delivery payload exceeds byte limit",
                )
            })?;
        self.bytes = new_size;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_models::value::NGValue;
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::northward::model::DeviceConnectedData;

    fn dispatch(revision: u64, values: &[(i32, i64)]) -> SnapshotDispatch {
        let now = Utc::now();
        SnapshotDispatch {
            data: Arc::new(NorthwardData::Telemetry(TelemetryData::new_with_ts(
                7,
                "test-device",
                now,
                values
                    .iter()
                    .map(|(point_id, value)| {
                        PointSample::observed(
                            *point_id,
                            Arc::from(format!("p{point_id}")),
                            NGValue::Int64(*value),
                            now,
                        )
                    })
                    .collect(),
            ))),
            revisions: values
                .iter()
                .map(|(point_id, _)| SnapshotRevision {
                    scope: SnapshotScope::Telemetry,
                    point_id: *point_id,
                    revision,
                    observation_revision: 0,
                })
                .collect(),
        }
    }

    fn acknowledged(id: Uuid) -> Result<DeliveryReceipt, DeliveryFailure> {
        Ok(DeliveryReceipt {
            delivery_id: id,
            confirmation: DeliveryConfirmation::BrokerAcknowledged,
        })
    }

    #[test]
    fn disabled_offline_buffer_cannot_reserve_ordinary_events() -> NGResult<()> {
        let mut ledger = LatestDelivery::new(QueuePolicy {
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
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        assert_eq!(ledger.quota_progress(now).last_completion_age_ms, None);
        assert!(ledger.admit(&dispatch(1, &[(1, 10)]), now)?);
        let old = ledger.next_attempt(now).expect("initial attempt");
        ledger.reset_session(now);
        let current = ledger.next_attempt(now).expect("new session attempt");
        assert_eq!(
            ledger.complete(old.delivery_id, &acknowledged(old.delivery_id), now),
            CompletionOutcome::Obsolete
        );
        assert_eq!(
            ledger.complete(current.delivery_id, &acknowledged(old.delivery_id), now),
            CompletionOutcome::Blocked
        );
        assert_eq!(ledger.quota_progress(now).last_completion_age_ms, None);
        ledger.reset_session(now);
        let attempt = ledger
            .next_attempt(now)
            .expect("repaired configuration attempt");
        assert_eq!(
            ledger.complete(
                attempt.delivery_id,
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
            LatestDelivery::new(QueuePolicy::default())
                .quota_progress(now)
                .last_completion_age_ms,
            None
        );
        Ok(())
    }

    #[test]
    fn pending_delivery_age_uses_admission_and_exact_progress_across_revisions() -> NGResult<()> {
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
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
        ledger.reset_session(at(410));
        assert_eq!(
            ledger.complete(first.delivery_id, &acknowledged(first.delivery_id), at(420)),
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
            ledger.complete(next.delivery_id, &acknowledged(next.delivery_id), at(600)),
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
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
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
        ledger.reset_session(reconnect);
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

    #[test]
    fn old_ack_cannot_clear_new_latest_and_one_point_has_one_attempt() -> NGResult<()> {
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        assert!(ledger.admit(&dispatch(1, &[(1, 10)]), now)?);
        let first = ledger.next_attempt(now).expect("initial attempt");
        assert!(ledger.admit(&dispatch(2, &[(1, 20)]), now)?);
        assert!(ledger.next_attempt(now).is_none());
        assert_eq!(
            ledger.complete(first.delivery_id, &acknowledged(first.delivery_id), now),
            CompletionOutcome::Confirmed
        );
        let second = ledger.next_attempt(now).expect("new value stays dirty");
        match second.data.as_ref() {
            NorthwardData::Telemetry(data) => {
                assert_eq!(data.values[0].value, Some(NGValue::Int64(20)))
            }
            _ => panic!("expected telemetry"),
        }
        ledger.complete(second.delivery_id, &acknowledged(second.delivery_id), now);
        assert!(ledger.next_attempt(now).is_none());
        Ok(())
    }

    #[test]
    fn failed_unchanged_value_retries_without_another_observation() -> NGResult<()> {
        let policy = QueuePolicy::default();
        let mut ledger = LatestDelivery::new(policy);
        let now = Instant::now();
        ledger.admit(&dispatch(1, &[(1, 10)]), now)?;
        let first = ledger.next_attempt(now).expect("initial attempt");
        ledger.complete(first.delivery_id, &Err(DeliveryError::TimedOut.into()), now);
        assert!(ledger.next_attempt(now).is_none());
        let retry = ledger
            .next_attempt(now + Duration::from_millis(policy.delivery_retry_ms))
            .expect("unchanged state retries");
        assert_ne!(retry.delivery_id, first.delivery_id);
        assert_eq!(
            serde_json::to_value(retry.data.as_ref())?,
            serde_json::to_value(first.data.as_ref())?
        );
        Ok(())
    }

    #[test]
    fn reconnect_replays_full_latest_and_discards_old_receipts() -> NGResult<()> {
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        ledger.admit(&dispatch(1, &[(1, 10), (2, 20)]), now)?;
        let first = ledger.next_attempt(now).expect("batched initial attempt");
        ledger.complete(first.delivery_id, &acknowledged(first.delivery_id), now);
        assert!(ledger.next_attempt(now).is_none());
        ledger.reset_session(now);
        let replay = ledger.next_attempt(now).expect("full replay");
        assert!(
            matches!(replay.data.as_ref(), NorthwardData::Telemetry(data) if data.values.len() == 2)
        );
        assert_eq!(
            ledger.complete(first.delivery_id, &acknowledged(first.delivery_id), now),
            CompletionOutcome::Obsolete
        );
        assert!(
            ledger.next_attempt(now).is_none(),
            "old receipt must not release current attempt"
        );
        ledger.complete(replay.delivery_id, &acknowledged(replay.delivery_id), now);
        assert!(ledger.next_attempt(now).is_none());
        Ok(())
    }

    #[test]
    fn permanent_failure_blocks_new_values_until_session_replay() -> NGResult<()> {
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        ledger.admit(&dispatch(1, &[(1, 10)]), now)?;
        let first = ledger.next_attempt(now).expect("initial attempt");
        assert_eq!(
            ledger.complete(
                first.delivery_id,
                &Err(DeliveryError::ConfigurationRejected("mapping".into()).into()),
                now
            ),
            CompletionOutcome::Blocked
        );
        ledger.admit(&dispatch(2, &[(1, 20)]), now)?;
        assert!(ledger.next_attempt(now + Duration::from_secs(60)).is_none());
        ledger.reset_session(now);
        assert!(ledger.next_attempt(now).is_some());
        Ok(())
    }

    #[test]
    fn bounds_reject_entire_snapshot_without_partial_admission() -> NGResult<()> {
        let policy = QueuePolicy {
            latest_capacity: 1,
            ..QueuePolicy::default()
        };
        let mut ledger = LatestDelivery::new(policy);
        assert!(!ledger.admit(&dispatch(1, &[(1, 10), (2, 20)]), Instant::now())?);
        assert!(ledger.points.is_empty());
        let mut invalid = dispatch(1, &[(1, 10)]);
        invalid.revisions.clear();
        assert!(ledger.admit(&invalid, Instant::now()).is_err());
        assert!(ledger.points.is_empty());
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
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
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
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        let budget = ByteBudget::try_new(64 * 1024)?;
        let mut roster = SnapshotRoster::try_with_capacity(&budget, 24)?;
        for id in 1..=24 {
            let mut telemetry = dispatch(1, &[(1, 10), (2, 20)]);
            let Some(NorthwardData::Telemetry(device)) = Arc::get_mut(&mut telemetry.data) else {
                panic!("expected unique telemetry fixture");
            };
            device.device_id = id;
            let sample = device.values[0].clone();
            let attributes = SnapshotDispatch {
                data: Arc::new(NorthwardData::Attributes(
                    AttributeData::new_client_attributes(id, "test-device", vec![sample]),
                )),
                revisions: vec![SnapshotRevision {
                    scope: SnapshotScope::ClientAttribute,
                    point_id: 1,
                    revision: 1,
                    observation_revision: 0,
                }],
            };
            assert!(ledger.admit(&telemetry, now)?);
            assert!(ledger.admit(&attributes, now)?);
            let mut keys = Buffer::try_with_capacity(&budget, 1)?;
            keys.try_push_with(|| (SnapshotScope::Telemetry, 1))?;
            roster.try_push_with(|| (id, keys))?;
        }
        let slots = ledger.points.len();
        let ready = ledger.ready.len();
        assert_eq!((slots, ready), (72, 72));
        let previous_bytes = ledger.latest_bytes;

        assert!(ledger.retain_snapshots(&roster, ledger.snapshot_admissions()));

        assert_eq!(ledger.points.len(), 24);
        assert_eq!(ledger.pending_latest, 24);
        assert_eq!(ledger.ready.len(), 24);
        assert!(ledger
            .points
            .keys()
            .all(|key| key.scope == SnapshotScope::Telemetry && key.point_id == 1));
        assert!(ledger.latest_bytes < previous_bytes);
        assert_eq!(
            ledger.latest_bytes,
            ledger
                .points
                .values()
                .filter_map(|slot| slot.latest.as_ref())
                .map(|point| point.bytes)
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
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        let budget = ByteBudget::try_new(64 * 1024)?;
        let mut roster = SnapshotRoster::try_with_capacity(&budget, 1)?;
        let empty = Buffer::try_with_capacity(&budget, 0)?;
        roster.try_push_with(|| (7, empty))?;
        let admissions = ledger.snapshot_admissions();

        // A subscription sync admits one new point after the old empty key set
        // was read but before this lifecycle pass gets the delivery ledger.
        assert!(ledger.admit(&dispatch(1, &[(1, 20)]), now)?);
        assert!(!ledger.retain_snapshots(&roster, admissions));
        assert!(
            ledger.next_attempt(now).is_some(),
            "an older point roster retired a newly accepted, unissued value"
        );
        Ok(())
    }

    #[test]
    fn batch_pruning_then_readding_point_keeps_old_attempt_fenced() -> NGResult<()> {
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        let budget = ByteBudget::try_new(64 * 1024)?;
        let mut empty_device = SnapshotRoster::try_with_capacity(&budget, 1)?;
        let no_points = Buffer::try_with_capacity(&budget, 0)?;
        empty_device.try_push_with(|| (7, no_points))?;

        assert!(ledger.admit(&dispatch(1, &[(1, 10)]), now)?);
        let first = ledger.next_attempt(now).expect("initial attempt");
        let witness = ledger.snapshot_admissions();
        assert!(ledger.retain_snapshots(&empty_device, witness));
        assert_eq!(ledger.latest_bytes, 0);
        assert_eq!(
            ledger.pending_latest, 1,
            "the removal retained one in-flight owner"
        );
        assert!(ledger.admit(&dispatch(2, &[(1, 20)]), now)?);
        assert!(!ledger.retain_snapshots(&empty_device, witness));
        assert!(ledger.next_attempt(now).is_none());
        assert_eq!(
            ledger.complete(first.delivery_id, &acknowledged(first.delivery_id), now),
            CompletionOutcome::Confirmed,
        );
        let second = ledger.next_attempt(now).expect("replacement stays dirty");
        assert_ne!(second.delivery_id, first.delivery_id);
        let NorthwardData::Telemetry(data) = second.data.as_ref() else {
            panic!("expected telemetry");
        };
        assert_eq!(data.values[0].value, Some(NGValue::Int64(20)));
        assert_eq!(
            ledger.complete(first.delivery_id, &acknowledged(first.delivery_id), now),
            CompletionOutcome::Obsolete,
        );
        assert_eq!(ledger.pending_latest, 1);
        ledger.complete(second.delivery_id, &acknowledged(second.delivery_id), now);
        assert_eq!(ledger.pending_latest, 0);
        assert!(ledger.next_attempt(now).is_none());
        Ok(())
    }

    #[test]
    fn not_applicable_is_preserved_as_its_own_confirmation_kind() -> NGResult<()> {
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        ledger.admit(&dispatch(1, &[(1, 10)]), now)?;
        let first = ledger.next_attempt(now).expect("initial attempt");
        assert_eq!(
            ledger.complete(
                first.delivery_id,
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
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        ledger.admit(&dispatch(1, &[(1, 10)]), now)?;
        let first = ledger
            .next_attempt(now)
            .ok_or_else(|| NGError::Error("first attempt missing".into()))?;
        ledger.reset_session(now);
        let second = ledger
            .next_attempt(now)
            .ok_or_else(|| NGError::Error("second attempt missing".into()))?;
        ledger.reset_session(now);
        let current = ledger
            .next_attempt(now)
            .ok_or_else(|| NGError::Error("replay missing".into()))?;
        assert_eq!(
            ledger.complete(first.delivery_id, &acknowledged(first.delivery_id), now),
            CompletionOutcome::Obsolete
        );
        assert_eq!(
            ledger.complete(
                second.delivery_id,
                &Err(DeliveryError::ConfigurationRejected("retired mapping".into()).into()),
                now
            ),
            CompletionOutcome::Obsolete
        );
        assert!(ledger.next_attempt(now).is_none());
        assert_eq!(
            ledger.complete(current.delivery_id, &acknowledged(current.delivery_id), now),
            CompletionOutcome::Confirmed
        );
        assert!(ledger.next_attempt(now).is_none());
        Ok(())
    }

    #[test]
    fn single_point_admission_counts_the_exact_encoded_envelope() -> NGResult<()> {
        let mut batch = dispatch(1, &[(5, 9), (6, 11)]);
        let NorthwardData::Telemetry(data) =
            Arc::get_mut(&mut batch.data).ok_or(NGError::DataAdmission)?
        else {
            return Err(NGError::Error("expected telemetry".into()));
        };
        data.device_name = "sensor/温度\"".into();
        data.metadata
            .insert("escaped".into(), serde_json::json!({"x": ["\n", 1]}));
        let points = split_dispatch(&batch, usize::MAX)?;
        assert!(Arc::ptr_eq(&points[0].device_name, &points[1].device_name));
        for point in &points {
            let actual = serde_json::to_vec(&point_envelope(point, vec![point.sample.clone()]))
                .map_err(|cause| NGError::StdError(Box::new(cause)))?;
            assert_eq!(point.bytes, actual.len());
        }
        let exact = points
            .iter()
            .map(|point| point.bytes)
            .max()
            .ok_or(NGError::DataAdmission)?;
        assert!(split_dispatch(&batch, exact).is_ok());
        assert!(split_dispatch(&batch, exact - 1).is_err());
        Ok(())
    }

    #[test]
    fn payload_budget_and_scope_identity_are_independent() -> NGResult<()> {
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        let telemetry = dispatch(1, &[(1, 10)]);
        let sample = match telemetry.data.as_ref() {
            NorthwardData::Telemetry(data) => data.values[0].clone(),
            _ => panic!("test fixture is telemetry"),
        };
        let attributes = SnapshotDispatch {
            data: Arc::new(NorthwardData::Attributes(
                AttributeData::new_client_attributes(7, "test-device", vec![sample]),
            )),
            revisions: vec![SnapshotRevision {
                scope: SnapshotScope::ClientAttribute,
                point_id: 1,
                revision: 1,
                observation_revision: 0,
            }],
        };
        ledger.admit(&telemetry, now)?;
        ledger.admit(&attributes, now)?;
        let first = ledger.next_attempt(now).expect("first scope");
        let second = ledger
            .next_attempt(now)
            .expect("second scope has an independent point key");
        assert_ne!(first.delivery_id, second.delivery_id);
        assert!(ledger.next_attempt(now).is_none());
        let mut limited = LatestDelivery::new(QueuePolicy {
            delivery_max_payload_bytes: 10,
            ..QueuePolicy::default()
        });
        assert!(limited.admit(&dispatch(1, &[(1, 10)]), now).is_err());
        assert!(limited.points.is_empty());
        Ok(())
    }

    fn binary_dispatch(revision: u64, observation: u64, size: usize) -> SnapshotDispatch {
        let now = Utc::now();
        SnapshotDispatch {
            data: Arc::new(NorthwardData::Telemetry(TelemetryData::new_with_ts(
                7,
                "test-device",
                now,
                vec![PointSample::observed(
                    1,
                    Arc::from("binary"),
                    NGValue::Binary(vec![b'x'; size].into()),
                    now,
                )],
            ))),
            revisions: vec![SnapshotRevision {
                scope: SnapshotScope::Telemetry,
                point_id: 1,
                revision,
                observation_revision: observation,
            }],
        }
    }

    #[test]
    fn obsolete_large_value_encoding_failure_does_not_block_new_small_value() -> NGResult<()> {
        let policy = QueuePolicy::default();
        let mut ledger = LatestDelivery::new(policy);
        let now = Instant::now();
        ledger.admit(&binary_dispatch(1, 0, 16_000), now)?;
        let large = ledger
            .next_attempt(now)
            .expect("large value admitted to native encoder");
        ledger.admit(&binary_dispatch(2, 0, 8), now)?;
        assert_eq!(
            ledger.complete(
                large.delivery_id,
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
            matches!(small.data.as_ref(), NorthwardData::Telemetry(data) if matches!(data.values[0].value.as_ref(), Some(NGValue::Binary(bytes)) if bytes.len() == 8))
        );
        Ok(())
    }

    #[test]
    fn observation_cadence_does_not_retry_permanently_failed_semantic_revision() -> NGResult<()> {
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        ledger.admit(&binary_dispatch(1, 1, 16_000), now)?;
        let first = ledger.next_attempt(now).expect("first observation");
        ledger.complete(
            first.delivery_id,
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
}
