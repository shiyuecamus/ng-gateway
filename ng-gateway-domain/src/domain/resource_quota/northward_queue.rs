//! Physical mailbox settings and readback for the original northward processor.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
};
use crate::{
    error::{NGError, NGResult},
    settings::{Northward, Settings},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use uuid::Uuid;

/// Capacity of the physical Tokio mailbox, separate from aggregate work and byte admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct NorthwardEventQueueLimit(pub usize);

impl NorthwardEventQueueLimit {
    /// Maximum native capacity shared with startup and live replacement.
    pub const MAX: usize = Semaphore::MAX_PERMITS;

    /// Validate before constructing the actual Tokio channel.
    pub fn validate(self) -> NGResult<()> {
        if !(1..=Self::MAX).contains(&self.0) {
            return Err(NGError::ConfigurationError(
                "Physical northward queue capacity is out of range".into(),
            ));
        }
        Ok(())
    }
}

/// The original configured mailbox key has a distinct cutover mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NorthwardEventQueueQuotaKey {
    /// Maximum physical mailbox reservations.
    QueueCapacity,
}

impl GlobalQuotaKey for NorthwardEventQueueQuotaKey {
    type Values = NorthwardEventQueueLimit;
    const ALL: &'static [Self] = &[Self::QueueCapacity];

    fn as_str(self) -> &'static str {
        "queue_capacity"
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::HotAfterDrain
    }

    fn unit(self) -> QuotaUnit {
        QuotaUnit::Count
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        (QuotaAmount(1), NorthwardEventQueueLimit::MAX.into())
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        policy.0.into()
    }
}

/// A complete configuration operation changes the original physical queue's capacity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NorthwardEventQueueQuotaPatch {
    /// Desired capacity after the old queue and handlers have retired.
    pub queue_capacity: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for NorthwardEventQueueQuotaPatch {
    type Values = NorthwardEventQueueLimit;
    type Key = NorthwardEventQueueQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "northward"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::NorthwardEventQueue;

    fn values(settings: &Settings) -> Self::Values {
        NorthwardEventQueueLimit(settings.general.northward.queue_capacity())
    }

    fn defaults() -> Self::Values {
        NorthwardEventQueueLimit(Northward::default().queue_capacity())
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        self.queue_capacity
            .map(|value| (Self::Key::QueueCapacity, value))
            .into_iter()
    }

    fn desired(self, previous: Self::Values) -> NGResult<Self::Values> {
        let chosen = match self.queue_capacity {
            Some(value) => NorthwardEventQueueLimit(usize::try_from(value.0)?),
            None => previous,
        };
        chosen.validate()?;
        Ok(chosen)
    }
}

/// Physical slot facts from the actual current Tokio mailbox and its retained processor.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NorthwardEventQueueQuotaSnapshot {
    /// Incarnation of the original processor's resource owner.
    pub owner_id: Uuid,
    /// Actual physical cutover revision for this resource.
    pub policy_revision: QuotaAmount,
    /// Instant the active mailbox was read.
    pub sampled_at: DateTime<Utc>,
    /// Actual maximum mailbox reservations.
    pub limit: QuotaAmount,
    /// Reserved physical slots, read from the active native mailbox.
    pub used: QuotaAmount,
    /// Physical slots available, independently of whether the bus admits work.
    pub available: QuotaAmount,
    /// Whether the original bus currently accepts new submissions.
    pub accepting: bool,
    /// Whether the currently running queue is being drained for a cutover.
    pub replacing: bool,
    /// Commands still holding their original event admissions across all stages.
    pub accepted_events: QuotaAmount,
    /// Actual running handler slots across all stages.
    pub executing_events: QuotaAmount,
    /// Count of refused submissions while draining the original queue.
    pub refused_drain: QuotaAmount,
}
