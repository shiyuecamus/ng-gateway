//! Startup limits and runtime facts for the original Southward configuration owner.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::settings::{Settings, Southward, SouthwardConfigurationQuotaLimits};
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Editable startup fields of the actual configuration coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SouthwardConfigurationQuotaKey {
    /// Number of admitted publications.
    ConfigurationMaxPending,
    /// Bytes of all original current serialized operation reservations.
    ConfigurationMaxPendingBytes,
}

impl SouthwardConfigurationQuotaKey {
    /// Read the actual coordinator limit.
    pub fn running(self, sample: &SouthwardConfigurationQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::ConfigurationMaxPending => sample.pending.limit,
            Self::ConfigurationMaxPendingBytes => sample.bytes.limit,
        }
    }
}

impl GlobalQuotaKey for SouthwardConfigurationQuotaKey {
    type Values = SouthwardConfigurationQuotaLimits;
    const ALL: &'static [Self] = &[
        Self::ConfigurationMaxPending,
        Self::ConfigurationMaxPendingBytes,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::ConfigurationMaxPending => "configuration_max_pending",
            Self::ConfigurationMaxPendingBytes => "configuration_max_pending_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::ConfigurationMaxPending => QuotaUnit::Count,
            Self::ConfigurationMaxPendingBytes => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        (
            QuotaAmount(1),
            QuotaAmount((usize::MAX as u64).min(i64::MAX as u64)),
        )
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::ConfigurationMaxPending => policy.max_pending,
            Self::ConfigurationMaxPendingBytes => policy.max_pending_bytes,
        }
        .into()
    }
}

/// Changes to the original publication settings are loaded on verified startup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SouthwardConfigurationQuotaPatch {
    /// Desired original admission count.
    pub configuration_max_pending: Option<QuotaAmount>,
    /// Desired original total encoded operation reservation.
    pub configuration_max_pending_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for SouthwardConfigurationQuotaPatch {
    type Values = SouthwardConfigurationQuotaLimits;
    type Key = SouthwardConfigurationQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "southward"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::SouthwardConfiguration;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        (&settings.general.southward).into()
    }

    fn defaults() -> Self::Values {
        (&Southward::default()).into()
    }

    fn validate(values: &Self::Values) -> NGResult<()> {
        values.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.configuration_max_pending,
            self.configuration_max_pending_bytes,
        ]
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
                SouthwardConfigurationQuotaKey::ConfigurationMaxPending => {
                    previous.max_pending = native
                }
                SouthwardConfigurationQuotaKey::ConfigurationMaxPendingBytes => {
                    previous.max_pending_bytes = native
                }
            }
        }
        previous.validate()?;
        Ok(previous)
    }
}

/// Coherent occupancy and errors from the actual Southward publication gate.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SouthwardConfigurationQuotaSnapshot {
    /// Identity of the actual original publication owner across its requests.
    pub owner_id: Uuid,
    /// Startup revision of that one owner.
    pub policy_revision: QuotaAmount,
    /// UTC time of the original-owner sample.
    pub sampled_at: DateTime<Utc>,
    /// Whether the owner accepts publication.
    pub accepting: bool,
    /// Count from actual admission through commit and activation.
    pub pending: QuotaUsage,
    /// Aggregate logical serialized bytes retained from the same operations.
    pub bytes: QuotaUsage,
    /// Rejection of a new original operation count.
    pub refused_pending: QuotaAmount,
    /// Rejection of a new serialized reservation against the shared bound.
    pub refused_bytes: QuotaAmount,
    /// Rejection during original per-operation serialization validation.
    pub refused_payload: QuotaAmount,
}

impl SouthwardConfigurationQuotaSnapshot {
    /// Confirm the actual constructor loaded the intended policy.
    pub fn has_policy(&self, policy: &SouthwardConfigurationQuotaLimits) -> bool {
        SouthwardConfigurationQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}
