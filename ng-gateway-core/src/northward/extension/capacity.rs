//! Policy, admission and live charges owned by the original extension-store actor.

use super::{capacity, State};
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::{
    domain::resource_quota::{
        ExtensionStoreQuotaSnapshot, ExtensionStoreRefusal, ExtensionStoreRefusalReason as Reason,
        QuotaAmount, QuotaUsage,
    },
    settings::ExtensionStoreSettings,
};
use ng_gateway_sdk::error::{NorthwardError, NorthwardResult};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

const REJECTION_WINDOW: usize = 32;

/// One synchronously locked domain. No serialization, I/O, waiting or SQL runs under its lock.
pub(super) struct Capacity {
    limits: ExtensionStoreSettings,
    revision: u64,
    owner_id: Uuid,
    created_at: DateTime<Utc>,
    started: Instant,
    owners: BTreeMap<Instant, usize>,
    pending: usize,
    bytes: usize,
    peak_pending: usize,
    peak_bytes: usize,
    last_retirement: Option<Instant>,
    successful_handoffs: u64,
    last_successful_handoff: Option<Instant>,
    refusals: VecDeque<ExtensionStoreRefusal>,
    refusals_total: u64,
    refusals_evicted: u64,
}

impl Capacity {
    /// Retain the same owner and live charges for its entire lifetime.
    pub(super) fn new(limits: ExtensionStoreSettings) -> Self {
        Self {
            limits,
            revision: 1,
            owner_id: Uuid::new_v4(),
            created_at: Utc::now(),
            started: Instant::now(),
            owners: BTreeMap::new(),
            pending: 0,
            bytes: 0,
            peak_pending: 0,
            peak_bytes: 0,
            last_retirement: None,
            successful_handoffs: 0,
            last_successful_handoff: None,
            refusals: VecDeque::with_capacity(REJECTION_WINDOW),
            refusals_total: 0,
            refusals_evicted: 0,
        }
    }

    /// CAS the already validated policy and leave all accepted charges in place.
    pub(super) fn publish(
        &mut self,
        expected_owner: Uuid,
        expected_revision: u64,
        limits: ExtensionStoreSettings,
    ) -> NGResult<u64> {
        if self.owner_id != expected_owner || self.revision != expected_revision {
            return Err(NGError::ConfigurationConflict(
                "Extension store runtime policy revision changed".into(),
            ));
        }
        if self.limits != limits {
            self.revision = self.revision.checked_add(1).ok_or_else(|| {
                NGError::InvalidStateError("Extension store policy revision exhausted".into())
            })?;
            self.limits = limits;
        }
        Ok(self.revision)
    }

    /// Sample limit, use, peak and refusal history from the same local instant.
    pub(super) fn snapshot(&self, accepting: bool) -> ExtensionStoreQuotaSnapshot {
        let now = Instant::now();
        let policy = self.limits;
        ExtensionStoreQuotaSnapshot {
            owner_id: self.owner_id,
            owner_created_at: self.created_at,
            sampled_at: Utc::now(),
            owner_uptime_ms: elapsed_ms(now.saturating_duration_since(self.started)),
            policy_revision: QuotaAmount(self.revision),
            accepting,
            draining: self.pending > policy.max_pending || self.bytes > policy.max_bytes,
            pending: usage(policy.max_pending, self.pending, self.peak_pending),
            bytes: usage(policy.max_bytes, self.bytes, self.peak_bytes),
            max_request_bytes: policy.max_request_bytes.into(),
            max_result_bytes: policy.max_result_bytes.into(),
            max_keys: policy.max_keys.into(),
            max_json_depth: policy.max_json_depth.into(),
            request_timeout_ms: QuotaAmount(policy.request_timeout_ms),
            oldest_owner_age_ms: self
                .owners
                .first_key_value()
                .map(|(started, _)| elapsed_ms(now.saturating_duration_since(*started))),
            last_retirement_age_ms: self
                .last_retirement
                .map(|retired| elapsed_ms(now.saturating_duration_since(retired))),
            successful_handoffs: QuotaAmount(self.successful_handoffs),
            last_successful_handoff_age_ms: self
                .last_successful_handoff
                .map(|completed| elapsed_ms(now.saturating_duration_since(completed))),
            refusals_total: QuotaAmount(self.refusals_total),
            refusals_evicted: QuotaAmount(self.refusals_evicted),
            recent_refusals: self.refusals.iter().copied().collect(),
        }
    }

    /// Maintain exact totals even when bounded detail rolls out of the window.
    fn refuse(
        &mut self,
        reason: Reason,
        revision: u64,
        requested: Option<usize>,
        limit: Option<usize>,
        used: Option<usize>,
    ) {
        self.refusals_total = self.refusals_total.saturating_add(1);
        let mut next = ExtensionStoreRefusal {
            reason,
            policy_revision: QuotaAmount(revision),
            requested: requested.map(Into::into),
            limit: limit.map(Into::into),
            used: used.map(Into::into),
            last_seen_ms: elapsed_ms(self.started.elapsed()),
            occurrences: QuotaAmount(1),
        };
        if let Some(last) = self.refusals.back() {
            if last.reason == reason
                && last.policy_revision == next.policy_revision
                && last.requested == next.requested
                && last.limit == next.limit
                && last.used == next.used
            {
                next.occurrences = QuotaAmount(last.occurrences.0.saturating_add(1));
                self.refusals.pop_back();
            }
        }
        if self.refusals.len() == REJECTION_WINDOW {
            if let Some(evicted) = self.refusals.pop_front() {
                self.refusals_evicted = self.refusals_evicted.saturating_add(evicted.occurrences.0);
            }
        }
        self.refusals.push_back(next);
    }
}

fn usage(limit: usize, used: usize, peak: usize) -> QuotaUsage {
    QuotaUsage {
        limit: limit.into(),
        used: used.into(),
        peak: peak.into(),
        available: limit.saturating_sub(used).into(),
    }
}

fn elapsed_ms(duration: Duration) -> QuotaAmount {
    QuotaAmount(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
}

/// One actual operation charge. A timeout reply and unfinished SQL share this same lease.
pub(super) struct Admission {
    owner: Arc<State>,
    received_at: Instant,
    revision: u64,
    bytes: usize,
    successful_handoff: AtomicBool,
    /// The complete immutable policy captured with this operation's admission.
    pub(super) limits: ExtensionStoreSettings,
}

impl Admission {
    /// Linearize count, bytes and policy capture against the same live owner.
    pub(super) fn acquire(owner: &Arc<State>, received_at: Instant) -> NorthwardResult<Self> {
        let mut state = owner.capacity.lock();
        if !owner.accepting() {
            return Err(NorthwardError::NotConnected);
        }
        let revision = state.revision;
        let limits = state.limits;
        let bytes = limits.max_request_bytes + limits.max_result_bytes;
        let pending = state.pending;
        if pending >= limits.max_pending {
            state.refuse(
                Reason::CountLimit,
                revision,
                Some(1),
                Some(limits.max_pending),
                Some(pending),
            );
            drop(state);
            return Err(capacity());
        }
        let used = state.bytes;
        let Some(next_bytes) = used
            .checked_add(bytes)
            .filter(|next| *next <= limits.max_bytes)
        else {
            state.refuse(
                Reason::AggregateBytes,
                revision,
                Some(bytes),
                Some(limits.max_bytes),
                Some(used),
            );
            drop(state);
            return Err(capacity());
        };
        *state.owners.entry(received_at).or_default() += 1;
        state.pending += 1;
        state.bytes = next_bytes;
        state.peak_pending = state.peak_pending.max(state.pending);
        state.peak_bytes = state.peak_bytes.max(next_bytes);
        Ok(Self {
            owner: Arc::clone(owner),
            received_at,
            revision,
            bytes,
            successful_handoff: AtomicBool::new(false),
            limits,
        })
    }

    /// Mark only successful replies actually observed by the original caller.
    pub(super) fn confirm_handoff(&self) {
        self.successful_handoff.store(true, Ordering::Relaxed);
    }

    /// Rejections after admission retain the exact policy seen by their operation.
    pub(super) fn refuse(
        &self,
        reason: Reason,
        requested: Option<usize>,
        limit: Option<usize>,
    ) -> NorthwardError {
        self.owner
            .capacity
            .lock()
            .refuse(reason, self.revision, requested, limit, None);
        capacity()
    }

    /// The operation's original absolute deadline cannot be renewed by a policy change.
    pub(super) fn deadline(&self) -> Instant {
        self.received_at + Duration::from_millis(self.limits.request_timeout_ms)
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        let mut state = self.owner.capacity.lock();
        if let std::collections::btree_map::Entry::Occupied(mut owner) =
            state.owners.entry(self.received_at)
        {
            if *owner.get() == 1 {
                owner.remove();
            } else {
                *owner.get_mut() -= 1;
            }
        }
        state.pending -= 1;
        state.bytes -= self.bytes;
        let retired_at = Instant::now();
        state.last_retirement = Some(retired_at);
        if *self.successful_handoff.get_mut() {
            state.successful_handoffs = state.successful_handoffs.saturating_add(1);
            state.last_successful_handoff = Some(retired_at);
        }
    }
}
