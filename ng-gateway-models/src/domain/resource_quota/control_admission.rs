//! Configurable admission limits for the original authority and execution services.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::settings::{ControlAdmissionQuotaLimits, ControlSettings, Settings};
use chrono::{DateTime, Utc};
use ng_gateway_error::NGResult;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Resource admission fields of the original control coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlAdmissionQuotaKey {
    /// Preflight validation and idempotency lookups.
    MaxPreflight,
    /// Logical bytes reserved by admitted preflight work.
    MaxPreflightBytes,
    /// Retained control executions.
    MaxPending,
    /// Logical bytes reserved by admitted executions.
    MaxPendingBytes,
}

impl ControlAdmissionQuotaKey {
    /// Read the bound the actual original coordinator uses for admission.
    pub fn running(self, sample: &ControlAdmissionQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxPreflight => sample.preflight.limit,
            Self::MaxPreflightBytes => sample.preflight_bytes.limit,
            Self::MaxPending => sample.pending.limit,
            Self::MaxPendingBytes => sample.bytes.limit,
        }
    }
}

impl GlobalQuotaKey for ControlAdmissionQuotaKey {
    type Values = ControlAdmissionQuotaLimits;
    const ALL: &'static [Self] = &[
        Self::MaxPreflight,
        Self::MaxPreflightBytes,
        Self::MaxPending,
        Self::MaxPendingBytes,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxPreflight => "max_preflight",
            Self::MaxPreflightBytes => "max_preflight_bytes",
            Self::MaxPending => "max_pending",
            Self::MaxPendingBytes => "max_pending_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::HotAdmission
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxPreflight | Self::MaxPending => QuotaUnit::Count,
            Self::MaxPreflightBytes | Self::MaxPendingBytes => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        (QuotaAmount(1), ControlAdmissionQuotaLimits::MAX.into())
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxPreflight => policy.max_preflight.into(),
            Self::MaxPreflightBytes => policy.max_preflight_bytes.into(),
            Self::MaxPending => policy.max_pending.into(),
            Self::MaxPendingBytes => policy.max_pending_bytes.into(),
        }
    }
}

/// Runtime admission view of the selected startup settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControlAdmissionQuotaPatch {
    /// Proposed preflight operation count.
    pub max_preflight: Option<QuotaAmount>,
    /// Proposed preflight operation byte budget.
    pub max_preflight_bytes: Option<QuotaAmount>,
    /// Proposed execution count.
    pub max_pending: Option<QuotaAmount>,
    /// Proposed execution byte budget.
    pub max_pending_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for ControlAdmissionQuotaPatch {
    type Values = ControlAdmissionQuotaLimits;
    type Key = ControlAdmissionQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "control"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::ControlAdmission;

    fn values(settings: &Settings) -> Self::Values {
        (&settings.general.control).into()
    }

    fn defaults() -> Self::Values {
        (&ControlSettings::default()).into()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.max_preflight,
            self.max_preflight_bytes,
            self.max_pending,
            self.max_pending_bytes,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut previous: Self::Values) -> NGResult<Self::Values> {
        for (key, value) in self.entries() {
            let limit = usize::try_from(value.0)?;
            match key {
                ControlAdmissionQuotaKey::MaxPreflight => previous.max_preflight = limit,
                ControlAdmissionQuotaKey::MaxPreflightBytes => previous.max_preflight_bytes = limit,
                ControlAdmissionQuotaKey::MaxPending => previous.max_pending = limit,
                ControlAdmissionQuotaKey::MaxPendingBytes => previous.max_pending_bytes = limit,
            }
        }
        previous.validate()?;
        Ok(previous)
    }
}

/// Actual original preflight and execution occupancy and policy.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlAdmissionQuotaSnapshot {
    /// Identity of the real coordinator in this process.
    pub owner_id: Uuid,
    /// Admission policy revision used for new work.
    pub policy_revision: QuotaAmount,
    /// Sample time of the two original stages.
    pub sampled_at: DateTime<Utc>,
    /// Whether the coordinator is available to admit new work.
    pub accepting: bool,
    /// Logical preflight operation count within the validation owner.
    pub preflight: QuotaUsage,
    /// Logical reservation from the same preflight work.
    pub preflight_bytes: QuotaUsage,
    /// Actual admitted execution owners until their original completion.
    pub pending: QuotaUsage,
    /// Logical reservation from those unresolved execution owners.
    pub bytes: QuotaUsage,
    /// Original reservation before admitting either stage.
    pub max_request_bytes: QuotaAmount,
    /// Preflight rejected before the operation count could be reserved.
    pub refused_preflight_count: QuotaAmount,
    /// Preflight rejected before reserving request bytes.
    pub refused_preflight_bytes: QuotaAmount,
    /// Execution refused at the operation count limit.
    pub refused_execution_count: QuotaAmount,
    /// Execution refused at the aggregate request byte limit.
    pub refused_execution_bytes: QuotaAmount,
    /// Existing reservations exceed a newly reduced admission limit.
    pub draining: bool,
}

impl ControlAdmissionQuotaSnapshot {
    /// Verify the requested policy on the same owner and original request-size contract.
    pub fn has_policy(&self, policy: &ControlAdmissionQuotaLimits) -> bool {
        self.max_request_bytes.0 == policy.max_request_bytes
            && ControlAdmissionQuotaKey::ALL
                .iter()
                .all(|key| key.running(self) == key.configured(policy))
    }
}
