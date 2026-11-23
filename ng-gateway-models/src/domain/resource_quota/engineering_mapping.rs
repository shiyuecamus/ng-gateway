//! Startup policy for original engineering mappings and publication preparation.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
};
use crate::domain::resource_quota::engineering_admission::EngineeringAdmissionQuotaSnapshot;
use crate::settings::{EngineeringMappingQuotaLimits, EngineeringSettings, Settings};
use ng_gateway_error::NGResult;
use serde::{Deserialize, Serialize};

/// Scalar bounds used by the existing mapping and publication preparation owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineeringMappingQuotaKey {
    /// Maximum point or report intents in one complete mapping.
    MaxMappingPoints,
    /// Maximum bytes reserved per mapping output or publication snapshot.
    MaxMappingBytes,
}

impl EngineeringMappingQuotaKey {
    /// Read the installed value from the original engineering service.
    pub fn running(self, sample: &EngineeringAdmissionQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxMappingPoints => sample.max_mapping_points,
            Self::MaxMappingBytes => sample.max_mapping_bytes,
        }
    }
}

impl GlobalQuotaKey for EngineeringMappingQuotaKey {
    type Values = EngineeringMappingQuotaLimits;
    const ALL: &'static [Self] = &[Self::MaxMappingPoints, Self::MaxMappingBytes];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxMappingPoints => "max_mapping_points",
            Self::MaxMappingBytes => "max_mapping_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxMappingPoints => QuotaUnit::Count,
            Self::MaxMappingBytes => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        match self {
            Self::MaxMappingPoints => (
                QuotaAmount(1),
                EngineeringMappingQuotaLimits::MAX_POINTS.into(),
            ),
            Self::MaxMappingBytes => (
                EngineeringMappingQuotaLimits::MIN_BYTES.into(),
                EngineeringMappingQuotaLimits::MAX_BYTES.into(),
            ),
        }
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxMappingPoints => policy.max_mapping_points.into(),
            Self::MaxMappingBytes => policy.max_mapping_bytes.into(),
        }
    }
}

/// Edit the original engineering mapping settings via the existing singleton writer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringMappingQuotaPatch {
    /// Desired point/report count bound per mapping.
    pub max_mapping_points: Option<QuotaAmount>,
    /// Desired byte reservation for a mapping output or publication snapshot.
    pub max_mapping_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for EngineeringMappingQuotaPatch {
    type Values = EngineeringMappingQuotaLimits;
    type Key = EngineeringMappingQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "engineering"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::EngineeringMapping;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        EngineeringMappingQuotaLimits::from(&settings.general.engineering)
    }

    fn defaults() -> Self::Values {
        EngineeringMappingQuotaLimits::from(&EngineeringSettings::default())
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [self.max_mapping_points, self.max_mapping_bytes]
            .into_iter()
            .zip(Self::Key::ALL.iter().copied())
            .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            let native = usize::try_from(amount.0)?;
            match key {
                EngineeringMappingQuotaKey::MaxMappingPoints => policy.max_mapping_points = native,
                EngineeringMappingQuotaKey::MaxMappingBytes => policy.max_mapping_bytes = native,
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

impl EngineeringAdmissionQuotaSnapshot {
    /// Confirm the mapping limits installed by the new engineering service.
    pub fn has_mapping_policy(&self, policy: &EngineeringMappingQuotaLimits) -> bool {
        EngineeringMappingQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}
