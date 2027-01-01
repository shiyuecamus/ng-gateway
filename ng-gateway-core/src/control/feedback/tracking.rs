//! Compare only changes delivered by authorized production ingress. State predicates
//! never replace the protocol outcome or assert a causal relation to a command.

use crate::southward::state::{
    pages::{SlotState, SlotValue},
    slots::PointStaticMeta,
    snapshot::DefaultStateVersion,
};
use chrono::{DateTime, Utc};
use ng_gateway_domain::domain::control::feedback::{Baseline, Verdict, MAX_ORIGINAL};
use ng_gateway_models::{
    generation::ActivationGeneration,
    identity::OperationId,
    key::PointKey,
    sample::{PointSample, SampleUpdateKind},
    value::NGValue,
};
use ng_gateway_repository::control_operation::feedback::Decision;
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
};
use serde::Serialize;
use serde_json::{
    value::{to_raw_value, RawValue},
    Error as JsonError,
};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Notify;

#[derive(Serialize)]
struct Location {
    activation: ActivationGeneration,
    point_key: PointKey,
    version: String,
    observation: String,
    semantic: String,
    complete_read: bool,
    sample: Option<PointSample>,
}

impl Location {
    fn new(
        meta: &PointStaticMeta,
        activation: ActivationGeneration,
        slot: Option<&SlotState>,
    ) -> Self {
        Self {
            activation,
            point_key: meta.key,
            version: slot.map_or(0, |s| s.last_channel_version).to_string(),
            observation: slot.map_or(0, |s| s.revisions.observation).to_string(),
            complete_read: slot.is_some_and(|s| s.complete_read),
            semantic: slot.map_or(0, |s| s.revisions.semantic).to_string(),
            sample: slot.map(|s| s.to_point_sample(meta)),
        }
    }
}

struct Retire(Arc<Notify>);
impl Drop for Retire {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

/// Fixed per-predicate state. Only a single bounded original is retained, even when a
/// device publishes much faster than the persistence worker can be scheduled.
pub(crate) struct Watch {
    pub(super) operation: OperationId,
    pub(super) meta: PointStaticMeta,
    activation: ActivationGeneration,
    generation: IngressGeneration,
    decision: Shared<Decision>,
    before: Option<SlotState>,
    boundary: u64,
    armed_ms: DateTime<Utc>,
    last_source: Option<DateTime<Utc>>,
    last_revision: u64,
    pub(super) until: Instant,
    started: Option<Instant>,
    preexisting: bool,
    different: bool,
    latest: Option<SlotState>,
    terminal: Option<(Verdict, &'static str)>,
    wake: Retire,
}

fn matches(value: &SlotValue, expected: &NGValue, tolerance: Option<f64>) -> bool {
    match (value, expected) {
        (SlotValue::Float32(left), NGValue::Float32(right)) => {
            (f64::from(f32::from_bits(*left)) - f64::from(*right)).abs() <= tolerance.unwrap_or(0.0)
        }
        (SlotValue::Float64(left), NGValue::Float64(right)) => {
            (f64::from_bits(*left) - *right).abs() <= tolerance.unwrap_or(0.0)
        }
        _ => value.same_as_ng(Some(expected)),
    }
}

fn current(slot: &SlotState, generation: IngressGeneration) -> bool {
    slot.origin_epochs.config_epoch == Some(generation.config_epoch)
        && slot.origin_epochs.session_epoch == Some(generation.session_epoch)
}

/// The snapshot includes source time and clock quality. Reject variable backing
/// beyond the declared audit bound before touching its serialized representation.
fn fits(slot: &SlotState) -> bool {
    slot.logical_bytes as usize <= MAX_ORIGINAL
}

impl Watch {
    pub(super) fn prepare(
        decision: Shared<Decision>,
        version: &DefaultStateVersion,
        generation: IngressGeneration,
        wake: Arc<Notify>,
    ) -> DriverResult<(Baseline, Self)> {
        let configured = &decision.binding;
        let point_id = configured.point_id;
        let meta = version
            .topology
            .point_by_id(point_id.into())
            .filter(|m| {
                m.device_id == i32::from(decision.device)
                    && m.channel_id == i32::from(decision.channel)
                    && m.logical_data_type == configured.data_type
                    && m.feedback_basis == Some(configured.rule.basis)
                    && m.point_key.as_ref() == configured.rule.point_key
            })
            .ok_or_else(|| {
                DriverError::ConfigurationError("feedback point identity changed".into())
            })?;
        let before = version.tree.get(meta.local_slot);
        if before.is_some_and(|sample| !fits(sample)) {
            return Err(DriverError::DataAdmission);
        }
        let activation = version.topology.activation_generation;
        let known = before.filter(|s| current(s, generation) && s.qualifies(configured.rule.basis));
        if configured.rule.require_change && known.is_none() {
            return Err(DriverError::ValidationError(
                "feedback transition requires a qualified pre-execution sample".into(),
            ));
        }
        let preexisting =
            known.is_some_and(|s| matches(&s.value, &decision.expected, configured.rule.tolerance));
        let different = known.is_some() && !preexisting;
        let original = to_raw_value(&Location::new(meta, activation, before))
            .map_err(|_| DriverError::DataAdmission)?;
        if original.get().len() > MAX_ORIGINAL {
            return Err(DriverError::DataAdmission);
        }
        let armed_ms = Utc::now();
        let duration = configured.rule.timeout_ms;
        let until = Instant::now() + Duration::from_millis(u64::from(duration));
        let baseline = Baseline {
            point_id,
            original,
            deadline_ms: armed_ms.timestamp_millis() + i64::from(duration),
        };
        Ok((
            baseline,
            Self {
                operation: decision.operation,
                meta: meta.clone(),
                activation,
                generation,
                decision,
                before: before.cloned(),
                boundary: 0,
                armed_ms,
                last_source: known.and_then(|s| s.source_time),
                last_revision: 0,
                until,
                started: None,
                preexisting,
                different,
                latest: None,
                terminal: None,
                wake: Retire(wake),
            },
        ))
    }

    /// The SQLite grant may have waited behind a different writer. Never interpret an
    /// observation from that wait as a response to the physical operation.
    fn arm(&mut self, current: &DefaultStateVersion, now: DateTime<Utc>) -> bool {
        let slot = current.tree.get(self.meta.local_slot);
        self.boundary = slot.map_or(0, |s| s.revisions.observation);
        self.last_revision = self.boundary;
        self.armed_ms = now;
        self.last_source = slot.and_then(|s| s.source_time);
        if current.topology.activation_generation != self.activation || Instant::now() >= self.until
        {
            return false;
        }
        match (&self.before, slot) {
            (None, None) => true,
            (Some(before), Some(value)) => {
                // A gap and an equal recovery can occur while SQLite grants
                // dispatch. Ordinary equal observations only advance observation.
                before.revisions.semantic == value.revisions.semantic
                    && before.value.same_as(&value.value)
                    && before.origin_epochs == value.origin_epochs
                    && before.source_id() == value.source_id()
                    && before.qualifies(self.decision.binding.rule.basis)
                        == value.qualifies(self.decision.binding.rule.basis)
                    && before.flags.freshness() == value.flags.freshness()
            }
            _ => false,
        }
    }

    fn done(&mut self, verdict: Verdict, reason: &'static str) {
        self.terminal = Some((verdict, reason));
        self.wake.0.notify_one();
    }

    fn update(&mut self, slot: &SlotState, now: Instant) {
        if self.terminal.is_some() || now > self.until {
            return;
        }
        if slot.flags.update_kind() == SampleUpdateKind::SourceGap {
            self.done(Verdict::Uncertain, "source_observation_gap");
            return;
        }
        if slot.flags.update_kind() != SampleUpdateKind::Observation {
            self.started = None;
            return;
        }
        if !current(slot, self.generation)
            || self.before.as_ref().is_some_and(|before| {
                before.source_id() != slot.source_id() || before.origin_epochs != slot.origin_epochs
            })
            || self.last_revision.checked_add(1) != Some(slot.revisions.observation)
        {
            self.done(Verdict::Uncertain, "generation_or_observation_gap");
            return;
        }
        self.last_revision = slot.revisions.observation;
        if slot
            .received_time
            .is_none_or(|received| received < self.armed_ms)
            || self
                .last_source
                .zip(slot.source_time)
                .is_some_and(|(old, new)| new < old)
        {
            self.done(Verdict::Uncertain, "out_of_order_or_pre_dispatch");
            return;
        }
        if slot.source_time.is_some() {
            self.last_source = slot.source_time;
        }
        if !fits(slot) {
            self.done(Verdict::Uncertain, "feedback_sample_too_large");
            return;
        }
        self.latest = Some(slot.clone());
        if !slot.qualifies(self.decision.binding.rule.basis) {
            self.started = None;
            return;
        }
        if !matches(
            &slot.value,
            &self.decision.expected,
            self.decision.binding.rule.tolerance,
        ) {
            self.different = true;
            self.started = None;
            return;
        }
        if self.decision.binding.rule.require_change && !self.different {
            return;
        }
        let since = *self.started.get_or_insert(now);
        if now.saturating_duration_since(since)
            < Duration::from_millis(u64::from(self.decision.binding.rule.stable_ms))
        {
            return;
        }
        if self.preexisting && !self.different {
            self.done(Verdict::AlreadyMet, "already_met_before_dispatch");
        } else {
            self.done(Verdict::Satisfied, "new_matching_production_observation");
        }
    }

    pub(super) fn result(&self) -> Result<(Verdict, Box<RawValue>), JsonError> {
        let (verdict, reason) = self
            .terminal
            .unwrap_or((Verdict::Uncertain, "observer_lost"));
        #[derive(Serialize)]
        struct Proof {
            reason: &'static str,
            boundary: String,
            armed_at: DateTime<Utc>,
            reading: Option<Location>,
        }
        let reading = self
            .latest
            .as_ref()
            .map(|s| Location::new(&self.meta, self.activation, Some(s)));
        let original = to_raw_value(&Proof {
            reason,
            boundary: self.boundary.to_string(),
            armed_at: self.armed_ms,
            reading,
        })?;
        if original.get().len() > MAX_ORIGINAL {
            return Ok((
                Verdict::Uncertain,
                to_raw_value(&"feedback_original_too_large")?,
            ));
        }
        Ok((verdict, original))
    }
}

/// Only explicitly awaited point slots are present. Normal collection pays one empty check.
#[derive(Default)]
pub(crate) struct Watches(BTreeMap<u32, Watch>);

impl Watches {
    pub(crate) fn arm(&mut self, version: &DefaultStateVersion, mut watches: Vec<Watch>) -> bool {
        let now = Utc::now();
        if watches
            .iter_mut()
            .any(|watch| self.0.contains_key(&watch.meta.local_slot) || !watch.arm(version, now))
        {
            return false;
        }
        for watch in watches {
            self.0.insert(watch.meta.local_slot, watch);
        }
        true
    }

    /// Work is bounded by the smaller of the active feedback set and the actual dirty batch.
    pub(crate) fn publish(
        &mut self,
        version: &DefaultStateVersion,
        slots: impl ExactSizeIterator<Item = u32>,
    ) {
        if self.0.is_empty() {
            return;
        }
        let now = Instant::now();
        if self.0.len() <= slots.len() {
            for (&local, watch) in &mut self.0 {
                if let Some(slot) = version
                    .tree
                    .get(local)
                    .filter(|s| s.last_channel_version == version.version)
                {
                    watch.update(slot, now);
                }
            }
        } else {
            for local in slots {
                if let (Some(watch), Some(slot)) = (self.0.get_mut(&local), version.tree.get(local))
                {
                    watch.update(slot, now);
                }
            }
        }
    }

    /// A lost observation invalidates ongoing stability evidence for that Slot only.
    pub(crate) fn lost(&mut self, affected: impl Fn(u32) -> bool) {
        for (&slot, watch) in &mut self.0 {
            if affected(slot) && watch.terminal.is_none() {
                watch.done(Verdict::Uncertain, "source_observation_gap");
            }
        }
    }

    pub(crate) fn retire(&mut self, operation: OperationId) {
        self.0.retain(|_, watch| watch.operation != operation);
    }

    pub(crate) fn has(&self, id: OperationId, slot: u32) -> bool {
        self.0.get(&slot).is_some_and(|watch| watch.operation == id)
    }

    /// The same writer fence orders a timeout against a final matching observation.
    pub(crate) fn take(
        &mut self,
        operation: OperationId,
        slot: u32,
        forced: bool,
    ) -> Option<Watch> {
        let watch = self
            .0
            .get_mut(&slot)
            .filter(|watch| watch.operation == operation)?;
        if watch.terminal.is_none() {
            if forced {
                watch.done(Verdict::Uncertain, "observer_interrupted");
            } else if Instant::now() >= watch.until {
                let (verdict, reason) = match watch.latest.as_ref() {
                    None => (Verdict::Expired, "no_new_production_sample"),
                    Some(s) if !s.qualifies(watch.decision.binding.rule.basis) => {
                        (Verdict::Uncertain, "quality_not_usable")
                    }
                    Some(s)
                        if !matches(
                            &s.value,
                            &watch.decision.expected,
                            watch.decision.binding.rule.tolerance,
                        ) =>
                    {
                        (Verdict::Mismatch, "feedback_mismatch")
                    }
                    Some(_) if watch.preexisting && !watch.different => {
                        (Verdict::AlreadyMet, "no_transition_after_dispatch")
                    }
                    _ => (Verdict::Expired, "stability_not_confirmed"),
                };
                watch.done(verdict, reason);
            } else {
                return None;
            }
        }
        self.0.remove(&slot)
    }
}
