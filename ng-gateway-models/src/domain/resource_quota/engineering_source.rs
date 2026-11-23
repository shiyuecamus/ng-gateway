//! Startup-only bounds used by the original engineering source owner.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
};
use crate::domain::resource_quota::engineering_admission::EngineeringAdmissionQuotaSnapshot;
use crate::settings::{EngineeringSettings, EngineeringSourceQuotaLimits, Settings};
use ng_gateway_error::NGResult;
use serde::{Deserialize, Serialize};

/// The installed independent per-job source limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineeringSourceQuotaKey {
    /// Cumulative original source semantic work.
    MaxSourceWork,
    /// Scratch and retained-output bytes of a complete preflight.
    MaxSourceBytes,
}

impl EngineeringSourceQuotaKey {
    /// Read the limits of the same service that owns source jobs.
    pub fn running(self, sample: &EngineeringAdmissionQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxSourceWork => sample.max_source_work,
            Self::MaxSourceBytes => sample.max_source_bytes,
        }
    }
}

impl GlobalQuotaKey for EngineeringSourceQuotaKey {
    type Values = EngineeringSourceQuotaLimits;
    const ALL: &'static [Self] = &[Self::MaxSourceWork, Self::MaxSourceBytes];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxSourceWork => "max_source_work",
            Self::MaxSourceBytes => "max_source_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxSourceWork => QuotaUnit::Work,
            Self::MaxSourceBytes => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        match self {
            Self::MaxSourceWork => (
                QuotaAmount(1),
                EngineeringSourceQuotaLimits::MAX_WORK.into(),
            ),
            Self::MaxSourceBytes => (
                EngineeringSourceQuotaLimits::MIN_BYTES.into(),
                EngineeringSourceQuotaLimits::MAX_BYTES.into(),
            ),
        }
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxSourceWork => policy.max_source_work.into(),
            Self::MaxSourceBytes => policy.max_source_bytes.into(),
        }
    }
}

/// Edit source bounds within the existing engineering TOML table and singleton writer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringSourceQuotaPatch {
    /// New maximum cumulative source work.
    pub max_source_work: Option<QuotaAmount>,
    /// New maximum scratch and retained-output bytes of a preflight.
    pub max_source_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for EngineeringSourceQuotaPatch {
    type Values = EngineeringSourceQuotaLimits;
    type Key = EngineeringSourceQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "engineering"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::EngineeringSource;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        EngineeringSourceQuotaLimits::from(&settings.general.engineering)
    }

    fn defaults() -> Self::Values {
        EngineeringSourceQuotaLimits::from(&EngineeringSettings::default())
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [self.max_source_work, self.max_source_bytes]
            .into_iter()
            .zip(Self::Key::ALL.iter().copied())
            .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            let native = usize::try_from(amount.0)?;
            match key {
                EngineeringSourceQuotaKey::MaxSourceWork => policy.max_source_work = native,
                EngineeringSourceQuotaKey::MaxSourceBytes => policy.max_source_bytes = native,
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

impl EngineeringAdmissionQuotaSnapshot {
    /// Verify both source limits on the installed original service after startup.
    pub fn has_source_policy(&self, policy: &EngineeringSourceQuotaLimits) -> bool {
        EngineeringSourceQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}
