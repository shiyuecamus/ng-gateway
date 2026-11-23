//! Runtime facts from the existing authoritative southward latest-state owner.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::settings::{Settings, Southward, SouthwardRetainedStateLimits};
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The two actual hot-admission fields in the authoritative retained domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SouthwardRetainedStateQuotaKey {
    /// Maximum bytes retained by one configured channel.
    IngressMaxChannelBytes,
    /// Maximum bytes retained by all channels.
    IngressMaxStateBytes,
}

impl SouthwardRetainedStateQuotaKey {
    /// Effective value read from the original reservation policy.
    pub fn running(self, sample: &SouthwardRetainedStateQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::IngressMaxChannelBytes => sample.max_channel_bytes,
            Self::IngressMaxStateBytes => sample.retained.limit,
        }
    }
}

impl GlobalQuotaKey for SouthwardRetainedStateQuotaKey {
    type Values = SouthwardRetainedStateLimits;
    const ALL: &'static [Self] = &[Self::IngressMaxChannelBytes, Self::IngressMaxStateBytes];

    fn as_str(self) -> &'static str {
        match self {
            Self::IngressMaxChannelBytes => "ingress_max_channel_bytes",
            Self::IngressMaxStateBytes => "ingress_max_state_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::HotAdmission
    }

    fn unit(self) -> QuotaUnit {
        QuotaUnit::Bytes
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        (
            QuotaAmount(1),
            QuotaAmount((usize::MAX as u64).min(i64::MAX as u64)),
        )
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::IngressMaxChannelBytes => policy.max_channel_bytes,
            Self::IngressMaxStateBytes => policy.max_state_bytes,
        }
        .into()
    }
}

/// A delta can change the retained-state thresholds without resetting accepted backing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SouthwardRetainedStateQuotaPatch {
    /// New per-channel retained budget within the retained gateway budget.
    pub ingress_max_channel_bytes: Option<QuotaAmount>,
    /// New shared retained-state budget.
    pub ingress_max_state_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for SouthwardRetainedStateQuotaPatch {
    type Values = SouthwardRetainedStateLimits;
    type Key = SouthwardRetainedStateQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "southward"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::SouthwardRetainedState;

    fn values(settings: &Settings) -> Self::Values {
        (&settings.general.southward).into()
    }

    fn defaults() -> Self::Values {
        (&Southward::default()).into()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [self.ingress_max_channel_bytes, self.ingress_max_state_bytes]
            .into_iter()
            .zip(Self::Key::ALL.iter().copied())
            .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut previous: Self::Values) -> NGResult<Self::Values> {
        for (key, value) in self.entries() {
            let (min, max) = key.bounds();
            if !(min.0..=max.0).contains(&value.0) {
                return Err(NGError::ConfigurationError(format!(
                    "{} is outside the supported range",
                    key.as_str()
                )));
            }
            let native = usize::try_from(value.0)?;
            match key {
                SouthwardRetainedStateQuotaKey::IngressMaxChannelBytes => {
                    previous.max_channel_bytes = native
                }
                SouthwardRetainedStateQuotaKey::IngressMaxStateBytes => {
                    previous.max_state_bytes = native
                }
            }
        }
        previous.validate()?;
        Ok(previous)
    }
}

/// A channel's measured share of the original gateway retained-state policy.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelRetainedStateQuotaSnapshot {
    /// Stable ID of the selected channel.
    pub channel_id: i32,
    /// Identity of the charge retained across compatible configuration generations.
    pub owner_id: Uuid,
    /// Confirmed configuration revision represented by the sampled runtime binding.
    pub configuration_revision: QuotaAmount,
    /// The current original runtime binding epoch.
    pub configuration_epoch: QuotaAmount,
    /// Policy revision that supplied the inherited channel limit.
    pub policy_revision: QuotaAmount,
    /// UTC time of the sample.
    pub sampled_at: DateTime<Utc>,
    /// Whether the current channel binding can submit new observations.
    pub accepting: bool,
    /// Channel charge and headroom within its own inherited limit.
    pub retained: QuotaUsage,
    /// Whether retained work is still above the current inherited limit.
    pub draining: bool,
    /// Refusals at the inherited channel bound during preparation or reservation.
    pub refused_channel: QuotaAmount,
    /// Reservations refused by the shared gateway limit for this same channel.
    pub refused_gateway: QuotaAmount,
}

/// The two distinct southward byte domains preserve their own measurements.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SouthwardRetainedStateQuotaSnapshot {
    /// Runtime identity of the owner shared by active and retained channel generations.
    pub owner_id: Uuid,
    /// Policy revision of actual retained-state admission.
    pub policy_revision: QuotaAmount,
    /// UTC time of the sample.
    pub sampled_at: DateTime<Utc>,
    /// Whether the gateway is accepting new southward state.
    pub accepting: bool,
    /// Actual authoritative bytes, including reservations that have not yet committed.
    pub retained: QuotaUsage,
    /// Current maximum retained share of one channel.
    pub max_channel_bytes: QuotaAmount,
    /// Current startup sample-size validation limit.
    pub max_sample_bytes: QuotaAmount,
    /// Count of authoritative gateway reservations rejected by the real global bound.
    pub refused_gateway_reservations: QuotaAmount,
    /// Count of authoritative channel reservations rejected by the real channel bound.
    pub refused_channel_reservations: QuotaAmount,
    /// Whether the actual gateway retained bytes exceed the running global limit.
    pub draining: bool,
    /// Actual staged incoming bytes in the separate process domain, including its shared control.
    pub staging_used_bytes: QuotaAmount,
    /// Running limit of that same staging domain.
    pub staging_limit_bytes: QuotaAmount,
}

impl SouthwardRetainedStateQuotaSnapshot {
    /// Confirm the two live limits and the unchanged startup sample-size dependency.
    pub fn has_policy(&self, policy: &SouthwardRetainedStateLimits) -> bool {
        self.max_sample_bytes == policy.max_sample_bytes.into()
            && SouthwardRetainedStateQuotaKey::ALL
                .iter()
                .all(|key| key.running(self) == key.configured(policy))
    }
}
