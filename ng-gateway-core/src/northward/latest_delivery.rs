//! Per-destination latest-state delivery ledger, separate from event ordering.

use crate::southward::snapshot_cache::{SnapshotDispatch, SnapshotRevision, SnapshotScope};
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_sdk::{
    delivery::{DeliveryConfirmation, DeliveryError, DeliveryReceipt, DeliveryRequest},
    northward::{
        model::{AttributeData, QueuePolicy, TelemetryData},
        NorthwardData,
    },
    sample::{PointSample, SampleOrigin},
};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, Write},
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
    metadata: Arc<HashMap<String, serde_json::Value>>,
    bytes: usize,
}

struct PointSlot {
    latest: Option<LatestPoint>,
    confirmed: Option<(RevisionToken, DeliveryConfirmation)>,
    in_flight: Option<Uuid>,
    dirty: bool,
    queued: bool,
    blocked: Option<BlockedRevision>,
    retry_at: Instant,
}

struct PendingAttempt {
    revisions: Vec<(PointKey, RevisionToken)>,
    repair_epoch: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PermanentScope {
    Revision,
    Configuration,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{error}")]
pub(crate) struct DeliveryFailure {
    pub error: DeliveryError,
    pub scope: PermanentScope,
}

impl DeliveryFailure {
    pub(crate) fn configuration(error: DeliveryError) -> Self {
        Self {
            error,
            scope: PermanentScope::Configuration,
        }
    }
}

impl From<DeliveryError> for DeliveryFailure {
    fn from(error: DeliveryError) -> Self {
        Self {
            error,
            scope: PermanentScope::Revision,
        }
    }
}

struct BlockedRevision {
    token: RevisionToken,
    scope: PermanentScope,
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

/// Latest values and destination confirmation are deliberately different states.
pub(crate) struct LatestDelivery {
    policy: QueuePolicy,
    points: HashMap<PointKey, PointSlot>,
    ready: VecDeque<PointKey>,
    attempts: HashMap<Uuid, PendingAttempt>,
    latest_bytes: usize,
    event_count: usize,
    event_bytes: usize,
    lifecycle_barriers: HashMap<i32, usize>,
    connected_devices: HashMap<i32, ConnectedDevice>,
    lifecycle_bytes: usize,
    replay_needed: HashSet<i32>,
    repair_epoch: u64,
}

impl LatestDelivery {
    pub(crate) fn new(policy: QueuePolicy) -> Self {
        Self {
            policy,
            points: HashMap::new(),
            ready: VecDeque::new(),
            attempts: HashMap::new(),
            latest_bytes: 0,
            event_count: 0,
            event_bytes: 0,
            lifecycle_barriers: HashMap::new(),
            connected_devices: HashMap::new(),
            lifecycle_bytes: 0,
            replay_needed: HashSet::new(),
            repair_epoch: 0,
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

    /// Validate the immutable data/revision pair and admit it atomically.
    pub(crate) fn admit(&mut self, dispatch: SnapshotDispatch, now: Instant) -> NGResult<bool> {
        if dispatch.revisions.len() > self.policy.latest_capacity as usize {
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
        if proposed_count > self.policy.latest_capacity as usize
            || proposed_bytes
                .saturating_add(self.event_bytes)
                .saturating_add(self.lifecycle_bytes)
                > self.retained_budget()
        {
            return Ok(false);
        }
        for candidate in candidates {
            let key = candidate.key;
            let slot = self.points.entry(key).or_insert_with(|| PointSlot {
                latest: None,
                confirmed: None,
                in_flight: None,
                dirty: true,
                queued: false,
                blocked: None,
                retry_at: now,
            });
            if let Some(current) = &slot.latest {
                if candidate.token.precedes(&current.token) {
                    continue;
                }
                let changed = current.token != candidate.token;
                let reconfigured =
                    current.token.origin.config_epoch != candidate.token.origin.config_epoch;
                self.latest_bytes = self.latest_bytes.saturating_sub(current.bytes);
                if changed {
                    slot.dirty = true;
                    slot.retry_at = now;
                }
                if reconfigured
                    || slot.blocked.as_ref().is_some_and(|blocked| {
                        blocked.scope == PermanentScope::Revision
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
        }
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
        let retained = if is_lifecycle(data) {
            bytes.saturating_mul(2)
        } else {
            bytes
        };
        let max_events =
            (self.policy.capacity as usize).saturating_add(self.policy.buffer_capacity as usize);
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
            return Ok(false);
        }
        if self.event_count >= max_events
            || self
                .latest_bytes
                .saturating_add(self.event_bytes)
                .saturating_add(self.lifecycle_bytes)
                .saturating_add(retained)
                > self.retained_budget()
        {
            return Ok(false);
        }
        self.event_count += 1;
        self.event_bytes += retained;
        if is_lifecycle(data) {
            *self.lifecycle_barriers.entry(data.device_id()).or_default() += 1;
        }
        Ok(true)
    }

    pub(crate) fn release_event(&mut self, data: &NorthwardData, received: bool) -> NGResult<()> {
        let bytes = encoded_size(data, self.policy.delivery_max_payload_bytes as usize)?;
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
        for _ in 0..self.ready.len() {
            let key = self.ready.pop_front()?;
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
        let data = point_envelope(&first, samples);
        self.attempts.insert(
            id,
            PendingAttempt {
                revisions,
                repair_epoch: self.repair_epoch,
            },
        );
        Some(DeliveryRequest {
            delivery_id: id,
            data: Arc::new(data),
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
        let Some(attempt) = self.attempts.remove(&id) else {
            return CompletionOutcome::Obsolete;
        };
        let result = match result {
            Ok(receipt) if receipt.delivery_id != id => Err(DeliveryFailure::configuration(
                DeliveryError::Permanent("delivery receipt identity mismatch".into()),
            )),
            other => other.clone(),
        };
        let outcome = match &result {
            Ok(receipt) if receipt.confirmation == DeliveryConfirmation::NotApplicable => {
                CompletionOutcome::NotApplicable
            }
            Ok(_) => CompletionOutcome::Confirmed,
            Err(DeliveryFailure {
                error: DeliveryError::Permanent(_),
                ..
            }) => CompletionOutcome::Blocked,
            Err(_) => CompletionOutcome::Retry,
        };
        let mut any_blocked = false;
        for (key, token) in attempt.revisions {
            let Some(slot) = self.points.get_mut(&key) else {
                continue;
            };
            if slot.in_flight != Some(id) {
                continue;
            }
            slot.in_flight = None;
            let Some(latest) = &slot.latest else {
                self.points.remove(&key);
                continue;
            };
            match &result {
                Ok(receipt) => {
                    slot.confirmed = Some((token.clone(), receipt.confirmation));
                    slot.dirty = latest.token != token || attempt.repair_epoch != self.repair_epoch;
                }
                Err(DeliveryFailure {
                    error: DeliveryError::Permanent(_),
                    scope,
                }) if attempt.repair_epoch == self.repair_epoch
                    && match scope {
                        PermanentScope::Revision => latest.token.same_semantic_state(&token),
                        PermanentScope::Configuration => {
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
                }
            }
            if slot.dirty && slot.blocked.is_none() && !slot.queued {
                slot.queued = true;
                self.ready.push_back(key);
            }
        }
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
            slot.confirmed = None;
            slot.blocked = None;
            slot.dirty = true;
            slot.queued = true;
            slot.retry_at = now;
            self.ready.push_back(*key);
        }
    }

    pub(crate) fn repair_configuration(&mut self, now: Instant) -> NGResult<()> {
        self.repair_epoch = self
            .repair_epoch
            .checked_add(1)
            .ok_or_else(|| NGError::Error("delivery configuration revision exhausted".into()))?;
        for (key, slot) in &mut self.points {
            slot.blocked = None;
            slot.dirty = true;
            slot.retry_at = now;
            if slot.latest.is_some() && slot.dirty && slot.in_flight.is_none() && !slot.queued {
                slot.queued = true;
                self.ready.push_back(*key);
            }
        }
        Ok(())
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::new(self.policy);
    }

    pub(crate) fn retain_devices(&mut self, live: &HashSet<i32>) {
        self.retain(|key| live.contains(&key.device_id));
        self.connected_devices.retain(|device_id, device| {
            if live.contains(device_id) {
                return true;
            }
            self.lifecycle_bytes = self.lifecycle_bytes.saturating_sub(device.bytes);
            false
        });
        self.replay_needed
            .retain(|device_id| live.contains(device_id));
    }

    pub(crate) fn retain_points(&mut self, device_id: i32, live: &HashSet<(SnapshotScope, i32)>) {
        self.retain(|key| key.device_id != device_id || live.contains(&(key.scope, key.point_id)));
    }

    fn retain(&mut self, keep: impl Fn(&PointKey) -> bool) {
        self.points.retain(|key, slot| {
            if keep(key) {
                return true;
            }
            if let Some(latest) = slot.latest.take() {
                self.latest_bytes = self.latest_bytes.saturating_sub(latest.bytes);
            }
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

fn split_dispatch(dispatch: SnapshotDispatch, max_bytes: usize) -> NGResult<Vec<LatestPoint>> {
    let device_id = dispatch.data.device_id();
    let mut revisions: HashMap<(SnapshotScope, i32), SnapshotRevision> = HashMap::new();
    for revision in dispatch.revisions {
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
    let empty_metadata = Arc::new(HashMap::new());
    let mut append = |scope,
                      samples: &[PointSample],
                      device_name: &str,
                      timestamp,
                      metadata: &Arc<HashMap<String, serde_json::Value>>|
     -> NGResult<()> {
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
                device_name: Arc::from(device_name),
                timestamp,
                metadata: Arc::clone(metadata),
                bytes: 0,
            };
            point.bytes = encoded_size(&point_envelope(&point, vec![sample.clone()]), max_bytes)?;
            output.push(point);
        }
        Ok(())
    };
    match dispatch.data.as_ref() {
        NorthwardData::Telemetry(data) => append(
            SnapshotScope::Telemetry,
            &data.values,
            &data.device_name,
            data.timestamp,
            &Arc::new(data.metadata.clone()),
        )?,
        NorthwardData::Attributes(data) => {
            append(
                SnapshotScope::ClientAttribute,
                &data.client_attributes,
                &data.device_name,
                data.timestamp,
                &empty_metadata,
            )?;
            append(
                SnapshotScope::SharedAttribute,
                &data.shared_attributes,
                &data.device_name,
                data.timestamp,
                &empty_metadata,
            )?;
            append(
                SnapshotScope::ServerAttribute,
                &data.server_attributes,
                &data.device_name,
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
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let new_size = self
            .bytes
            .checked_add(bytes.len())
            .filter(|size| *size <= self.limit)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "delivery payload exceeds byte limit",
                )
            })?;
        self.bytes = new_size;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_sdk::{northward::model::DeviceConnectedData, value::NGValue};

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
    fn old_ack_cannot_clear_new_latest_and_one_point_has_one_attempt() -> NGResult<()> {
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        assert!(ledger.admit(dispatch(1, &[(1, 10)]), now)?);
        let first = ledger.next_attempt(now).expect("initial attempt");
        assert!(ledger.admit(dispatch(2, &[(1, 20)]), now)?);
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
        ledger.admit(dispatch(1, &[(1, 10)]), now)?;
        let first = ledger.next_attempt(now).expect("initial attempt");
        ledger.complete(first.delivery_id, &Err(DeliveryError::TimedOut.into()), now);
        assert!(ledger.next_attempt(now).is_none());
        let retry = ledger
            .next_attempt(now + Duration::from_millis(policy.delivery_retry_ms))
            .expect("unchanged state retries");
        assert_ne!(retry.delivery_id, first.delivery_id);
        assert_eq!(
            serde_json::to_value(&retry.data)?,
            serde_json::to_value(&first.data)?
        );
        Ok(())
    }

    #[test]
    fn reconnect_replays_full_latest_and_discards_old_receipts() -> NGResult<()> {
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        ledger.admit(dispatch(1, &[(1, 10), (2, 20)]), now)?;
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
    fn permanent_failure_blocks_new_values_until_repaired() -> NGResult<()> {
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        ledger.admit(dispatch(1, &[(1, 10)]), now)?;
        let first = ledger.next_attempt(now).expect("initial attempt");
        assert_eq!(
            ledger.complete(
                first.delivery_id,
                &Err(DeliveryFailure::configuration(DeliveryError::Permanent(
                    "mapping".into()
                ))),
                now
            ),
            CompletionOutcome::Blocked
        );
        ledger.admit(dispatch(2, &[(1, 20)]), now)?;
        assert!(ledger.next_attempt(now + Duration::from_secs(60)).is_none());
        ledger.repair_configuration(now)?;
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
        assert!(!ledger.admit(dispatch(1, &[(1, 10), (2, 20)]), Instant::now())?);
        assert!(ledger.points.is_empty());
        let mut invalid = dispatch(1, &[(1, 10)]);
        invalid.revisions.clear();
        assert!(ledger.admit(invalid, Instant::now()).is_err());
        assert!(ledger.points.is_empty());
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
        ledger.admit(dispatch(1, &[(1, 10)]), now)?;
        assert!(ledger.next_attempt(now).is_none());
        ledger.release_event(&event, false)?;
        assert!(ledger.next_attempt(now).is_some());
        Ok(())
    }

    #[test]
    fn removing_then_readding_point_keeps_old_attempt_fenced() -> NGResult<()> {
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        ledger.admit(dispatch(1, &[(1, 10)]), now)?;
        let first = ledger.next_attempt(now).expect("initial attempt");
        ledger.retain_points(7, &HashSet::new());
        ledger.admit(dispatch(2, &[(1, 20)]), now)?;
        assert!(ledger.next_attempt(now).is_none());
        ledger.complete(first.delivery_id, &acknowledged(first.delivery_id), now);
        assert!(ledger.next_attempt(now).is_some());
        Ok(())
    }

    #[test]
    fn not_applicable_is_preserved_as_its_own_confirmation_kind() -> NGResult<()> {
        let mut ledger = LatestDelivery::new(QueuePolicy::default());
        let now = Instant::now();
        ledger.admit(dispatch(1, &[(1, 10)]), now)?;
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
    fn configuration_repair_fences_both_old_ack_and_old_permanent_failure() -> NGResult<()> {
        let policy = QueuePolicy::default();
        let mut ledger = LatestDelivery::new(policy);
        let now = Instant::now();
        ledger.admit(dispatch(1, &[(1, 10)]), now)?;
        let first = ledger.next_attempt(now).expect("initial attempt");
        ledger.repair_configuration(now)?;
        ledger.complete(first.delivery_id, &acknowledged(first.delivery_id), now);
        let second = ledger
            .next_attempt(now)
            .expect("old configuration ACK must leave repaired state dirty");
        ledger.repair_configuration(now)?;
        assert_eq!(
            ledger.complete(
                second.delivery_id,
                &Err(DeliveryFailure::configuration(DeliveryError::Permanent(
                    "old mapping".into()
                ))),
                now
            ),
            CompletionOutcome::Retry
        );
        assert!(
            ledger
                .next_attempt(now + Duration::from_millis(policy.delivery_retry_ms))
                .is_some(),
            "old configuration failure reblocked the repaired state"
        );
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
        ledger.admit(telemetry, now)?;
        ledger.admit(attributes, now)?;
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
        assert!(limited.admit(dispatch(1, &[(1, 10)]), now).is_err());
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
        ledger.admit(binary_dispatch(1, 0, 16_000), now)?;
        let large = ledger
            .next_attempt(now)
            .expect("large value admitted to native encoder");
        ledger.admit(binary_dispatch(2, 0, 8), now)?;
        assert_eq!(
            ledger.complete(
                large.delivery_id,
                &Err(DeliveryError::Permanent("native encoding budget exceeded".into()).into()),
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
        ledger.admit(binary_dispatch(1, 1, 16_000), now)?;
        let first = ledger.next_attempt(now).expect("first observation");
        ledger.complete(
            first.delivery_id,
            &Err(DeliveryError::Permanent("native encoding budget exceeded".into()).into()),
            now,
        );
        ledger.admit(binary_dispatch(1, 2, 16_000), now)?;
        assert!(
            ledger.next_attempt(now + Duration::from_secs(60)).is_none(),
            "Always cadence must not defeat semantic blocking"
        );
        ledger.admit(binary_dispatch(2, 3, 8), now)?;
        assert!(
            ledger.next_attempt(now).is_some(),
            "a changed semantic state must escape an obsolete encoding failure"
        );
        Ok(())
    }
}
