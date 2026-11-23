//! Original Southward material delimiters and their active owner observations.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::settings::{Settings, Southward, SouthwardMaterialQuotaLimits};
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Editable startup fields of the original preparation and retained-resource owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SouthwardMaterialQuotaKey {
    /// Maximum running compile or verify work.
    MaterialMaxCompiling,
    /// Maximum reserved logical bytes.
    MaterialMaxBytes,
    /// Absolute configuration preparation allowance.
    MaterialPrepareTimeoutMs,
}

impl SouthwardMaterialQuotaKey {
    /// The effective limit of the actual material owner.
    pub fn running(self, sample: &SouthwardMaterialQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaterialMaxCompiling => sample.compilations.limit,
            Self::MaterialMaxBytes => sample.bytes.limit,
            Self::MaterialPrepareTimeoutMs => sample.prepare_timeout_ms,
        }
    }
}

impl GlobalQuotaKey for SouthwardMaterialQuotaKey {
    type Values = SouthwardMaterialQuotaLimits;
    const ALL: &'static [Self] = &[
        Self::MaterialMaxCompiling,
        Self::MaterialMaxBytes,
        Self::MaterialPrepareTimeoutMs,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaterialMaxCompiling => "material_max_compiling",
            Self::MaterialMaxBytes => "material_max_bytes",
            Self::MaterialPrepareTimeoutMs => "material_prepare_timeout_ms",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaterialMaxCompiling => QuotaUnit::Count,
            Self::MaterialMaxBytes => QuotaUnit::Bytes,
            Self::MaterialPrepareTimeoutMs => QuotaUnit::Milliseconds,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        match self {
            Self::MaterialMaxCompiling => (
                QuotaAmount(1),
                SouthwardMaterialQuotaLimits::MAX_COMPILING.into(),
            ),
            Self::MaterialMaxBytes => (
                SouthwardMaterialQuotaLimits::MIN_BYTES.into(),
                SouthwardMaterialQuotaLimits::MAX_BYTES.into(),
            ),
            Self::MaterialPrepareTimeoutMs => (
                QuotaAmount(SouthwardMaterialQuotaLimits::MIN_TIMEOUT_MS),
                QuotaAmount(SouthwardMaterialQuotaLimits::MAX_TIMEOUT_MS),
            ),
        }
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaterialMaxCompiling => policy.max_compiling.into(),
            Self::MaterialMaxBytes => policy.max_bytes.into(),
            Self::MaterialPrepareTimeoutMs => QuotaAmount(policy.prepare_timeout_ms),
        }
    }
}

/// Material policy intent, activated by the original verified boot constructor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SouthwardMaterialQuotaPatch {
    /// Desired compilation and verification count.
    pub material_max_compiling: Option<QuotaAmount>,
    /// Desired total staged or retained logical byte reservations.
    pub material_max_bytes: Option<QuotaAmount>,
    /// Desired original pre-transaction configuration preparation allowance.
    pub material_prepare_timeout_ms: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for SouthwardMaterialQuotaPatch {
    type Values = SouthwardMaterialQuotaLimits;
    type Key = SouthwardMaterialQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "southward"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::SouthwardMaterials;
    const REQUIRES_PROCESS_RESTART: bool = true;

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
        [
            self.material_max_compiling,
            self.material_max_bytes,
            self.material_prepare_timeout_ms,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut previous: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            let (min, max) = key.bounds();
            if !(min.0..=max.0).contains(&amount.0) {
                return Err(NGError::ConfigurationError(format!(
                    "{} is outside the supported range",
                    key.as_str()
                )));
            }
            match key {
                SouthwardMaterialQuotaKey::MaterialMaxCompiling => {
                    previous.max_compiling = usize::try_from(amount.0)?
                }
                SouthwardMaterialQuotaKey::MaterialMaxBytes => {
                    previous.max_bytes = usize::try_from(amount.0)?
                }
                SouthwardMaterialQuotaKey::MaterialPrepareTimeoutMs => {
                    previous.prepare_timeout_ms = amount.0
                }
            }
        }
        previous.validate()?;
        Ok(previous)
    }
}

/// Actual original compile/verify slots and reservations retained through native ownership.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SouthwardMaterialQuotaSnapshot {
    /// Identity of this process's original material owner.
    pub owner_id: Uuid,
    /// Startup policy revision in the same owner incarnation.
    pub policy_revision: QuotaAmount,
    /// UTC time of this coherent sample.
    pub sampled_at: DateTime<Utc>,
    /// Whether the gateway remains available for new material work.
    pub accepting: bool,
    /// Actual shared compile and verification leases.
    pub compilations: QuotaUsage,
    /// Actual logical reservation for staging and immutable material holders.
    pub bytes: QuotaUsage,
    /// Absolute configuration preparation limit in milliseconds.
    pub prepare_timeout_ms: QuotaAmount,
    /// Refused original compile slots.
    pub refused_compilation: QuotaAmount,
    /// Refused original verification slots.
    pub refused_verification: QuotaAmount,
    /// Refused original byte reservations.
    pub refused_bytes: QuotaAmount,
}

impl SouthwardMaterialQuotaSnapshot {
    /// Verify startup activation using all running policy fields.
    pub fn has_policy(&self, policy: &SouthwardMaterialQuotaLimits) -> bool {
        SouthwardMaterialQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}
