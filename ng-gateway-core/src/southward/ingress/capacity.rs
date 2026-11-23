//! Live thresholds on the original authoritative southward state reservation.

use chrono::Utc;
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::{
    domain::resource_quota::{
        southward_retained_state::{
            ChannelRetainedStateQuotaSnapshot, SouthwardRetainedStateQuotaSnapshot,
        },
        QuotaAmount, QuotaPolicyWitness, QuotaUsage,
    },
    settings::SouthwardRetainedStateLimits,
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::ingress::IngressError;
use parking_lot::RwLock;
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Arc,
};
use uuid::Uuid;

/// One policy applies to the original retained counters across all generations.
pub(crate) struct RetainedStateQuotaOwner {
    owner_id: Uuid,
    policy: RwLock<Policy>,
    peak: AtomicUsize,
    refused_gateway: AtomicU64,
    refused_channel: AtomicU64,
}

struct Policy {
    limits: SouthwardRetainedStateLimits,
    revision: u64,
}

impl RetainedStateQuotaOwner {
    pub(crate) fn new(limits: SouthwardRetainedStateLimits) -> NGResult<Self> {
        limits.validate()?;
        Ok(Self {
            owner_id: Uuid::new_v4(),
            policy: RwLock::new(Policy {
                limits,
                revision: 1,
            }),
            peak: AtomicUsize::new(0),
            refused_gateway: AtomicU64::new(0),
            refused_channel: AtomicU64::new(0),
        })
    }

    /// A reservation and its two limits linearize on this owner before a policy may change.
    pub(crate) fn publish(
        &self,
        expected: QuotaPolicyWitness,
        limits: SouthwardRetainedStateLimits,
    ) -> NGResult<u64> {
        limits.validate()?;
        let mut policy = self.policy.write();
        if expected.owner_id != self.owner_id || expected.policy_revision.0 != policy.revision {
            return Err(NGError::ConfigurationConflict(
                "Southward retained-state owner or revision changed".into(),
            ));
        }
        if limits.max_sample_bytes != policy.limits.max_sample_bytes {
            return Err(NGError::ConfigurationConflict(
                "Southward sample size is a startup limit".into(),
            ));
        }
        if limits != policy.limits {
            policy.revision = policy.revision.checked_add(1).ok_or_else(|| {
                NGError::InvalidStateError(
                    "Southward retained-state policy revision exhausted".into(),
                )
            })?;
            policy.limits = limits;
        }
        Ok(policy.revision)
    }

    /// The preparation bound is read once for each batch before the authoritative reservation.
    pub(super) fn channel_limit(&self) -> usize {
        self.policy.read().limits.max_channel_bytes
    }

    /// Sample the same live policy applied by the original channel reservation.
    pub(super) fn channel_snapshot(
        &self,
        channel_id: i32,
        channel: &ChannelRetainedBudget,
        configuration_revision: u64,
        configuration_epoch: u64,
        accepting: bool,
    ) -> Option<ChannelRetainedStateQuotaSnapshot> {
        let policy = self.policy.try_read()?;
        let limit = policy.limits.max_channel_bytes;
        let used = channel.used.load(Ordering::Acquire);
        Some(ChannelRetainedStateQuotaSnapshot {
            channel_id,
            owner_id: channel.id,
            configuration_revision: QuotaAmount(configuration_revision),
            configuration_epoch: QuotaAmount(configuration_epoch),
            policy_revision: QuotaAmount(policy.revision),
            sampled_at: Utc::now(),
            accepting,
            retained: QuotaUsage {
                limit: limit.into(),
                used: used.into(),
                peak: channel.peak.load(Ordering::Relaxed).max(used).into(),
                available: limit.saturating_sub(used).into(),
            },
            draining: used > limit,
            refused_channel: QuotaAmount(channel.refused_channel.load(Ordering::Relaxed)),
            refused_gateway: QuotaAmount(channel.refused_gateway.load(Ordering::Relaxed)),
        })
    }

    /// Measure the actual retained and staging domains independently.
    pub(crate) fn snapshot(
        &self,
        retained: &AtomicUsize,
        staging: &ByteBudget,
        accepting: bool,
    ) -> SouthwardRetainedStateQuotaSnapshot {
        let policy = self.policy.read();
        let limit = policy.limits.max_state_bytes;
        let used = retained.load(Ordering::Acquire);
        SouthwardRetainedStateQuotaSnapshot {
            owner_id: self.owner_id,
            policy_revision: QuotaAmount(policy.revision),
            sampled_at: Utc::now(),
            accepting,
            retained: QuotaUsage {
                limit: limit.into(),
                used: used.into(),
                peak: self.peak.load(Ordering::Relaxed).max(used).into(),
                available: limit.saturating_sub(used).into(),
            },
            max_channel_bytes: policy.limits.max_channel_bytes.into(),
            max_sample_bytes: policy.limits.max_sample_bytes.into(),
            refused_gateway_reservations: QuotaAmount(self.refused_gateway.load(Ordering::Relaxed)),
            refused_channel_reservations: QuotaAmount(self.refused_channel.load(Ordering::Relaxed)),
            draining: used > limit,
            staging_used_bytes: staging.used_bytes().into(),
            staging_limit_bytes: staging.limit().into(),
        }
    }
}

fn record_refusal(counter: &AtomicU64) {
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        Some(value.saturating_add(1))
    });
}

/// The original channel charge also owns its bounded historical measurements.
#[derive(Debug)]
pub(super) struct ChannelRetainedBudget {
    id: Uuid,
    pub(super) used: AtomicUsize,
    peak: AtomicUsize,
    refused_channel: AtomicU64,
    refused_gateway: AtomicU64,
}

impl ChannelRetainedBudget {
    pub(super) fn new() -> Self {
        Self {
            id: Uuid::new_v4(),
            used: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            refused_channel: AtomicU64::new(0),
            refused_gateway: AtomicU64::new(0),
        }
    }

    pub(super) fn record_channel_refusal(&self) {
        record_refusal(&self.refused_channel);
    }
}

pub(super) struct BatchReservation {
    global: Arc<AtomicUsize>,
    channel: Arc<ChannelRetainedBudget>,
    global_increase: usize,
    global_decrease: usize,
    channel_increase: usize,
    channel_decrease: usize,
}

impl BatchReservation {
    pub(super) fn new(
        owner: &RetainedStateQuotaOwner,
        global: Arc<AtomicUsize>,
        channel: Arc<ChannelRetainedBudget>,
        old_global: usize,
        old_channel: usize,
        new: usize,
    ) -> Result<Self, IngressError> {
        let global_increase = new.saturating_sub(old_global);
        let channel_increase = new.saturating_sub(old_channel);
        let policy = owner.policy.read();
        let used = reserve_bytes(
            &global,
            global_increase,
            policy.limits.max_state_bytes,
            "gateway",
        )
        .inspect_err(|_| {
            record_refusal(&owner.refused_gateway);
            record_refusal(&channel.refused_gateway);
        })?;
        owner.peak.fetch_max(used, Ordering::Relaxed);
        let channel_used = reserve_bytes(
            &channel.used,
            channel_increase,
            policy.limits.max_channel_bytes,
            "channel",
        )
        .inspect_err(|_| {
            global.fetch_sub(global_increase, Ordering::AcqRel);
            record_refusal(&owner.refused_channel);
            channel.record_channel_refusal();
        })?;
        if channel_increase != 0 {
            channel.peak.fetch_max(channel_used, Ordering::Relaxed);
        }
        Ok(Self {
            global,
            channel,
            global_increase,
            global_decrease: old_global.saturating_sub(new),
            channel_increase,
            channel_decrease: old_channel.saturating_sub(new),
        })
    }

    pub(super) fn commit(mut self) {
        if self.global_decrease != 0 {
            self.global
                .fetch_sub(self.global_decrease, Ordering::AcqRel);
        }
        if self.channel_decrease != 0 {
            self.channel
                .used
                .fetch_sub(self.channel_decrease, Ordering::AcqRel);
        }
        self.global_increase = 0;
        self.channel_increase = 0;
    }
}

impl Drop for BatchReservation {
    fn drop(&mut self) {
        if self.global_increase != 0 {
            self.global
                .fetch_sub(self.global_increase, Ordering::AcqRel);
        }
        if self.channel_increase != 0 {
            self.channel
                .used
                .fetch_sub(self.channel_increase, Ordering::AcqRel);
        }
    }
}

fn reserve_bytes(
    counter: &AtomicUsize,
    bytes: usize,
    limit: usize,
    scope: &'static str,
) -> Result<usize, IngressError> {
    if bytes == 0 {
        return Ok(counter.load(Ordering::Acquire));
    }
    counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            current.checked_add(bytes).filter(|next| *next <= limit)
        })
        .map(|previous| previous + bytes)
        .map_err(|_| IngressError::BudgetExceeded { scope, limit })
}
