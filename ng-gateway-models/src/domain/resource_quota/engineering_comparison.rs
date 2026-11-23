//! Startup-only limits consumed by the original SCL and MMS comparison.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
};
use crate::domain::resource_quota::engineering_admission::EngineeringAdmissionQuotaSnapshot;
use crate::settings::{EngineeringComparisonQuotaLimits, EngineeringSettings, Settings};
use ng_gateway_error::NGResult;
use serde::{Deserialize, Serialize};

/// The original TOML settings for one complete comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineeringComparisonQuotaKey {
    /// Descriptor count ceiling.
    MaxComparisonItems,
    /// Scratch byte ceiling.
    MaxComparisonBytes,
    /// Semantic work ceiling.
    MaxComparisonWork,
}

impl EngineeringComparisonQuotaKey {
    /// Read the installed allowance from the service that runs comparisons.
    pub fn running(self, sample: &EngineeringAdmissionQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxComparisonItems => sample.max_comparison_items,
            Self::MaxComparisonBytes => sample.max_comparison_bytes,
            Self::MaxComparisonWork => sample.max_comparison_work,
        }
    }
}

impl GlobalQuotaKey for EngineeringComparisonQuotaKey {
    type Values = EngineeringComparisonQuotaLimits;
    const ALL: &'static [Self] = &[
        Self::MaxComparisonItems,
        Self::MaxComparisonBytes,
        Self::MaxComparisonWork,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxComparisonItems => "max_comparison_items",
            Self::MaxComparisonBytes => "max_comparison_bytes",
            Self::MaxComparisonWork => "max_comparison_work",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxComparisonItems => QuotaUnit::Count,
            Self::MaxComparisonBytes => QuotaUnit::Bytes,
            Self::MaxComparisonWork => QuotaUnit::Work,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        match self {
            Self::MaxComparisonItems => (
                QuotaAmount(1),
                EngineeringComparisonQuotaLimits::MAX_ITEMS.into(),
            ),
            Self::MaxComparisonBytes => (
                EngineeringComparisonQuotaLimits::MIN_BYTES.into(),
                EngineeringComparisonQuotaLimits::MAX_BYTES.into(),
            ),
            Self::MaxComparisonWork => (
                QuotaAmount(1),
                EngineeringComparisonQuotaLimits::MAX_WORK.into(),
            ),
        }
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxComparisonItems => policy.max_comparison_items.into(),
            Self::MaxComparisonBytes => policy.max_comparison_bytes.into(),
            Self::MaxComparisonWork => policy.max_comparison_work.into(),
        }
    }
}

/// Persist a comparison change through the existing singleton quota writer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringComparisonQuotaPatch {
    /// Desired maximum descriptor count.
    pub max_comparison_items: Option<QuotaAmount>,
    /// Desired scratch bound.
    pub max_comparison_bytes: Option<QuotaAmount>,
    /// Desired cumulative work bound.
    pub max_comparison_work: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for EngineeringComparisonQuotaPatch {
    type Values = EngineeringComparisonQuotaLimits;
    type Key = EngineeringComparisonQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "engineering"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::EngineeringComparison;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        EngineeringComparisonQuotaLimits::from(&settings.general.engineering)
    }

    fn defaults() -> Self::Values {
        EngineeringComparisonQuotaLimits::from(&EngineeringSettings::default())
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.max_comparison_items,
            self.max_comparison_bytes,
            self.max_comparison_work,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            let native = usize::try_from(amount.0)?;
            match key {
                EngineeringComparisonQuotaKey::MaxComparisonItems => {
                    policy.max_comparison_items = native;
                }
                EngineeringComparisonQuotaKey::MaxComparisonBytes => {
                    policy.max_comparison_bytes = native;
                }
                EngineeringComparisonQuotaKey::MaxComparisonWork => {
                    policy.max_comparison_work = native;
                }
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

impl EngineeringAdmissionQuotaSnapshot {
    /// Verify a startup operation against all three installed comparison bounds.
    pub fn has_comparison_policy(&self, policy: &EngineeringComparisonQuotaLimits) -> bool {
        EngineeringComparisonQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}
