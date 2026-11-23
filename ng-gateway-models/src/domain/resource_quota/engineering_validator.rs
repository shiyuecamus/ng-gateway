//! Managed startup limits of the original engineering XML validator.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
};
use crate::settings::{EngineeringSettings, EngineeringValidatorQuotaLimits, Settings};
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The original engineering deadline and native validator bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineeringValidatorQuotaKey {
    /// Absolute lifetime covering the complete engineering request.
    RequestTimeoutMs,
    /// Ceiling on the native validator child lifetime.
    ValidatorTimeoutMs,
    /// Combined limit on captured validator diagnostics.
    MaxDiagnosticBytes,
    /// Allocation limit passed to the native validator.
    ValidatorHeapBytes,
    /// Address-space limit applied by the Linux launcher.
    #[cfg(target_os = "linux")]
    ValidatorAddressSpaceBytes,
}

impl EngineeringValidatorQuotaKey {
    /// Read the policy installed in the current engineering owner.
    pub fn running(self, sample: &EngineeringValidatorQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::RequestTimeoutMs => sample.request_timeout_ms,
            Self::ValidatorTimeoutMs => sample.validator_timeout_ms,
            Self::MaxDiagnosticBytes => sample.max_diagnostic_bytes,
            Self::ValidatorHeapBytes => sample.validator_heap_bytes,
            #[cfg(target_os = "linux")]
            Self::ValidatorAddressSpaceBytes => sample.validator_address_space_bytes,
        }
    }
}

impl GlobalQuotaKey for EngineeringValidatorQuotaKey {
    type Values = EngineeringValidatorQuotaLimits;
    const ALL: &'static [Self] = &[
        Self::RequestTimeoutMs,
        Self::ValidatorTimeoutMs,
        Self::MaxDiagnosticBytes,
        Self::ValidatorHeapBytes,
        #[cfg(target_os = "linux")]
        Self::ValidatorAddressSpaceBytes,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::RequestTimeoutMs => "request_timeout_ms",
            Self::ValidatorTimeoutMs => "validator_timeout_ms",
            Self::MaxDiagnosticBytes => "max_diagnostic_bytes",
            Self::ValidatorHeapBytes => "validator_heap_bytes",
            #[cfg(target_os = "linux")]
            Self::ValidatorAddressSpaceBytes => "validator_address_space_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::RequestTimeoutMs | Self::ValidatorTimeoutMs => QuotaUnit::Milliseconds,
            _ => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let maximum = match self {
            Self::RequestTimeoutMs | Self::ValidatorTimeoutMs => {
                QuotaAmount(EngineeringValidatorQuotaLimits::MAX_TIMEOUT_MS)
            }
            Self::MaxDiagnosticBytes => {
                EngineeringValidatorQuotaLimits::MAX_DIAGNOSTIC_BYTES.into()
            }
            Self::ValidatorHeapBytes => {
                QuotaAmount(EngineeringValidatorQuotaLimits::MAX_EDITABLE_HEAP_BYTES)
            }
            #[cfg(target_os = "linux")]
            Self::ValidatorAddressSpaceBytes => QuotaAmount(i64::MAX as u64),
        };
        (QuotaAmount(1), maximum)
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::RequestTimeoutMs => QuotaAmount(policy.request_timeout_ms),
            Self::ValidatorTimeoutMs => QuotaAmount(policy.validator_timeout_ms),
            Self::MaxDiagnosticBytes => policy.max_diagnostic_bytes.into(),
            Self::ValidatorHeapBytes => QuotaAmount(policy.validator_heap_bytes),
            #[cfg(target_os = "linux")]
            Self::ValidatorAddressSpaceBytes => QuotaAmount(policy.validator_address_space_bytes),
        }
    }
}

/// Update the actual validation and request policy through its singleton TOML writer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringValidatorQuotaPatch {
    /// Desired lifetime of a complete engineering request.
    pub request_timeout_ms: Option<QuotaAmount>,
    /// Desired validator child lifetime.
    pub validator_timeout_ms: Option<QuotaAmount>,
    /// Desired bound on combined subprocess diagnostics.
    pub max_diagnostic_bytes: Option<QuotaAmount>,
    /// Desired native validator heap ceiling.
    pub validator_heap_bytes: Option<QuotaAmount>,
    /// Desired Linux subprocess address-space ceiling.
    #[cfg(target_os = "linux")]
    pub validator_address_space_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for EngineeringValidatorQuotaPatch {
    type Values = EngineeringValidatorQuotaLimits;
    type Key = EngineeringValidatorQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "engineering"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::EngineeringValidator;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        EngineeringValidatorQuotaLimits::from(&settings.general.engineering)
    }

    fn defaults() -> Self::Values {
        EngineeringValidatorQuotaLimits::from(&EngineeringSettings::default())
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.request_timeout_ms,
            self.validator_timeout_ms,
            self.max_diagnostic_bytes,
            self.validator_heap_bytes,
            #[cfg(target_os = "linux")]
            self.validator_address_space_bytes,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            let (minimum, maximum) = key.bounds();
            if !(minimum.0..=maximum.0).contains(&amount.0) {
                return Err(NGError::ConfigurationError(format!(
                    "engineering validator limit out of range: {}",
                    key.as_str()
                )));
            }
            match key {
                EngineeringValidatorQuotaKey::RequestTimeoutMs => {
                    policy.request_timeout_ms = amount.0
                }
                EngineeringValidatorQuotaKey::ValidatorTimeoutMs => {
                    policy.validator_timeout_ms = amount.0
                }
                EngineeringValidatorQuotaKey::MaxDiagnosticBytes => {
                    policy.max_diagnostic_bytes = usize::try_from(amount.0)?;
                }
                EngineeringValidatorQuotaKey::ValidatorHeapBytes => {
                    policy.validator_heap_bytes = amount.0
                }
                #[cfg(target_os = "linux")]
                EngineeringValidatorQuotaKey::ValidatorAddressSpaceBytes => {
                    policy.validator_address_space_bytes = amount.0;
                }
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

/// Startup quota witness and observed outcomes of the actual native validator.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineeringValidatorQuotaSnapshot {
    /// Original engineering owner identity.
    pub owner_id: Uuid,
    /// Installed startup policy revision.
    pub policy_revision: QuotaAmount,
    /// Time at which the owner was sampled.
    pub sampled_at: DateTime<Utc>,
    /// The engineering owner remains open for configuration recovery.
    pub accepting: bool,
    /// Native schema probes accepted the configured validator.
    pub validator_ready: bool,
    /// Installed engineering request lifetime.
    pub request_timeout_ms: QuotaAmount,
    /// Installed validator lifetime ceiling.
    pub validator_timeout_ms: QuotaAmount,
    /// Installed diagnostic capture ceiling.
    pub max_diagnostic_bytes: QuotaAmount,
    /// Configured native heap ceiling.
    pub validator_heap_bytes: QuotaAmount,
    /// Installed Linux process address-space limit.
    #[cfg(target_os = "linux")]
    pub validator_address_space_bytes: QuotaAmount,
    /// Unavailable on platforms that do not apply the process address-space limit.
    #[cfg(not(target_os = "linux"))]
    pub validator_address_space_bytes: Option<QuotaAmount>,
    /// Native allocator reported the configured heap ceiling.
    pub refused_validator_heap: QuotaAmount,
    /// Native allocation failed without an exact configured-heap diagnostic.
    pub refused_validator_native_memory: QuotaAmount,
    /// Actual captured diagnostics exhausted their shared byte bound.
    pub refused_validator_diagnostics: QuotaAmount,
    /// The validator or originating engineering request reached its deadline.
    pub refused_validator_deadlines: QuotaAmount,
}

impl EngineeringValidatorQuotaSnapshot {
    /// Confirm the policy passed to the owner independently of probe readiness.
    pub fn has_policy(&self, policy: &EngineeringValidatorQuotaLimits) -> bool {
        EngineeringValidatorQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validator_policy_preserves_legacy_recovery_and_checks_native_bounds() -> NGResult<()> {
        let defaults = EngineeringValidatorQuotaPatch::defaults();
        let previous = EngineeringValidatorQuotaLimits {
            validator_heap_bytes: 2 * 1024 * 1024 * 1024,
            validator_address_space_bytes: 2 * 1024 * 1024 * 1024,
            ..defaults
        };
        previous.validate()?;
        assert!(EngineeringValidatorQuotaPatch {
            validator_heap_bytes: Some(QuotaAmount(previous.validator_heap_bytes)),
            ..Default::default()
        }
        .desired(previous)
        .is_err());
        assert!(EngineeringValidatorQuotaPatch {
            request_timeout_ms: Some(QuotaAmount(30)),
            validator_timeout_ms: Some(QuotaAmount(31)),
            ..Default::default()
        }
        .desired(previous)
        .is_err());
        let repaired = EngineeringValidatorQuotaPatch {
            validator_heap_bytes: Some(QuotaAmount(defaults.validator_heap_bytes)),
            request_timeout_ms: Some(QuotaAmount(20_000)),
            ..Default::default()
        }
        .desired(previous)?;
        assert_eq!(repaired.validator_heap_bytes, defaults.validator_heap_bytes);
        assert_eq!(repaired.request_timeout_ms, 20_000);
        #[cfg(not(target_os = "linux"))]
        assert!(serde_json::from_str::<EngineeringValidatorQuotaPatch>(
            r#"{"validator_address_space_bytes":"134217728"}"#
        )
        .is_err());
        Ok(())
    }
}
