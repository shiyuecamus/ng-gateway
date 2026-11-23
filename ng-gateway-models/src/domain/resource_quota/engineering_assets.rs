//! Original engineering file and durable asset startup policy.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
};
use crate::domain::resource_quota::engineering_admission::EngineeringAdmissionQuotaSnapshot;
use crate::settings::{EngineeringAssetQuotaLimits, EngineeringSettings, Settings};
use ng_gateway_error::NGResult;
use serde::{Deserialize, Serialize};

/// Existing file and durable asset quota leaves under general.engineering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineeringAssetQuotaKey {
    /// Bytes admitted for one new original.
    MaxInputBytes,
    /// Count of distinct catalog entries.
    MaxAssets,
    /// Charge of all recorded source lengths.
    MaxAssetBytes,
}

impl EngineeringAssetQuotaKey {
    /// Read the installed policy of the original asset owner.
    pub fn running(self, sample: &EngineeringAdmissionQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxInputBytes => sample.max_input_bytes,
            Self::MaxAssets => sample.max_assets,
            Self::MaxAssetBytes => sample.max_asset_bytes,
        }
    }
}

impl GlobalQuotaKey for EngineeringAssetQuotaKey {
    type Values = EngineeringAssetQuotaLimits;
    const ALL: &'static [Self] = &[Self::MaxInputBytes, Self::MaxAssets, Self::MaxAssetBytes];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxInputBytes => "max_input_bytes",
            Self::MaxAssets => "max_assets",
            Self::MaxAssetBytes => "max_asset_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxAssets => QuotaUnit::Count,
            Self::MaxInputBytes | Self::MaxAssetBytes => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let maximum = match self {
            Self::MaxInputBytes => EngineeringAssetQuotaLimits::MAX_INPUT_BYTES.into(),
            Self::MaxAssets => EngineeringAssetQuotaLimits::MAX_ASSETS.into(),
            Self::MaxAssetBytes => QuotaAmount(i64::MAX as u64),
        };
        (QuotaAmount(1), maximum)
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxInputBytes => policy.max_input_bytes.into(),
            Self::MaxAssets => policy.max_assets.into(),
            Self::MaxAssetBytes => QuotaAmount(policy.max_asset_bytes),
        }
    }
}

/// The existing singleton writer persists one exact asset policy intent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringAssetQuotaPatch {
    /// Desired per-input byte limit.
    pub max_input_bytes: Option<QuotaAmount>,
    /// Desired durable count.
    pub max_assets: Option<QuotaAmount>,
    /// Desired durable logical bytes.
    pub max_asset_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for EngineeringAssetQuotaPatch {
    type Values = EngineeringAssetQuotaLimits;
    type Key = EngineeringAssetQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "engineering"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::EngineeringAssets;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        EngineeringAssetQuotaLimits::from(&settings.general.engineering)
    }

    fn defaults() -> Self::Values {
        EngineeringAssetQuotaLimits::from(&EngineeringSettings::default())
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [self.max_input_bytes, self.max_assets, self.max_asset_bytes]
            .into_iter()
            .zip(Self::Key::ALL.iter().copied())
            .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            match key {
                EngineeringAssetQuotaKey::MaxInputBytes => {
                    policy.max_input_bytes = usize::try_from(amount.0)?;
                }
                EngineeringAssetQuotaKey::MaxAssets => {
                    policy.max_assets = usize::try_from(amount.0)?;
                }
                EngineeringAssetQuotaKey::MaxAssetBytes => policy.max_asset_bytes = amount.0,
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

impl EngineeringAdmissionQuotaSnapshot {
    /// Verify the original asset limits through the real startup owner.
    pub fn has_asset_policy(&self, policy: &EngineeringAssetQuotaLimits) -> bool {
        EngineeringAssetQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}
