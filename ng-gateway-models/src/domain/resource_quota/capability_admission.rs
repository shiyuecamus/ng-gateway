//! Numeric policy and observations of the original capability admission pool.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::settings::{CapabilitySettings, Settings};
use chrono::{DateTime, Utc};
use ng_gateway_error::NGResult;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Startup configuration for the original observational operation count and backing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityAdmissionQuotaPatch {
    /// Queued, active and uncollected original observations share this bound.
    pub max_pending: Option<QuotaAmount>,
    /// Original configured total retained capability bytes.
    pub max_pending_bytes: Option<QuotaAmount>,
}

/// The original capability resource table's two known fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityAdmissionQuotaKey {
    /// Bound for actual pending original operations.
    MaxPending,
    /// Bound for original application reservation backing.
    MaxPendingBytes,
}

impl CapabilityAdmissionQuotaKey {
    /// Read the actual installed policy for the sampled owner.
    pub fn installed(self, sample: &CapabilityAdmissionQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxPending => sample.observations.limit,
            Self::MaxPendingBytes => sample.backing.limit,
        }
    }
}

impl GlobalQuotaKey for CapabilityAdmissionQuotaKey {
    type Values = CapabilitySettings;
    const ALL: &'static [Self] = &[Self::MaxPending, Self::MaxPendingBytes];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxPending => "max_pending",
            Self::MaxPendingBytes => "max_pending_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxPending => QuotaUnit::Count,
            Self::MaxPendingBytes => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        match self {
            Self::MaxPending => (QuotaAmount(1), QuotaAmount(64)),
            Self::MaxPendingBytes => (QuotaAmount(1024), QuotaAmount(u32::MAX.into())),
        }
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxPending => policy.max_pending.into(),
            Self::MaxPendingBytes => policy.max_pending_bytes.into(),
        }
    }
}

impl GlobalQuotaPatch for CapabilityAdmissionQuotaPatch {
    type Values = CapabilitySettings;
    type Key = CapabilityAdmissionQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "capabilities"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::CapabilityAdmission;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        settings.general.capabilities
    }

    fn defaults() -> Self::Values {
        CapabilitySettings::default()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [self.max_pending, self.max_pending_bytes]
            .into_iter()
            .zip(Self::Key::ALL.iter().copied())
            .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            let number = usize::try_from(amount.0)?;
            match key {
                CapabilityAdmissionQuotaKey::MaxPending => policy.max_pending = number,
                CapabilityAdmissionQuotaKey::MaxPendingBytes => policy.max_pending_bytes = number,
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

/// Same-owner actual application observations and retained response backing.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityAdmissionQuotaSnapshot {
    /// Active original owner identity.
    pub owner_id: Uuid,
    /// Installed immutable startup policy revision.
    pub policy_revision: QuotaAmount,
    /// Current sample timestamp.
    pub sampled_at: DateTime<Utc>,
    /// Whether the runtime can accept another authorized observation.
    pub accepting: bool,
    /// Actual original operation slot occupancy, including undelivered responses.
    pub observations: QuotaUsage,
    /// Original byte domain with standing control overhead and retained backing.
    pub backing: QuotaUsage,
    /// Requested operation size could not fit within the configured pool.
    pub refused_envelope: QuotaAmount,
    /// Original semaphore had no operation capacity.
    pub refused_slots: QuotaAmount,
    /// The original retained backing refused an eligible charge.
    pub refused_backing: QuotaAmount,
    /// Actual response could not fit its original response limit.
    pub refused_response: QuotaAmount,
}

impl CapabilityAdmissionQuotaSnapshot {
    /// Match the startup file policy against the actual bound owner.
    pub fn has_policy(&self, policy: &CapabilitySettings) -> bool {
        CapabilityAdmissionQuotaKey::ALL
            .iter()
            .all(|&key| key.installed(self) == key.configured(policy))
    }
}
