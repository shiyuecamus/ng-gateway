//! Startup quota policy of the original HTTP authentication and crypto owner.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::settings::{AuthAdmissionQuotaLimits, Authentication, Settings};
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Actual authentication job, crypto and deadline fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthAdmissionQuotaKey {
    /// Shared authenticated work and login slots.
    MaxPending,
    /// Independent original password hash/verification slots.
    MaxCryptoWorkers,
    /// Absolute typed authentication request deadline.
    RequestTimeoutMs,
}

impl AuthAdmissionQuotaKey {
    /// Read this key on the actual authentication owner.
    pub fn running(self, sample: &AuthAdmissionQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxPending => sample.requests.limit,
            Self::MaxCryptoWorkers => sample.crypto.limit,
            Self::RequestTimeoutMs => sample.request_timeout_ms,
        }
    }
}

impl GlobalQuotaKey for AuthAdmissionQuotaKey {
    type Values = AuthAdmissionQuotaLimits;
    const ALL: &'static [Self] = &[
        Self::MaxPending,
        Self::MaxCryptoWorkers,
        Self::RequestTimeoutMs,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxPending => "max_pending",
            Self::MaxCryptoWorkers => "max_crypto_workers",
            Self::RequestTimeoutMs => "request_timeout_ms",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::RequestTimeoutMs => QuotaUnit::Milliseconds,
            Self::MaxPending | Self::MaxCryptoWorkers => QuotaUnit::Count,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let max = match self {
            Self::MaxPending | Self::MaxCryptoWorkers => {
                AuthAdmissionQuotaLimits::MAX_PENDING as u64
            }
            Self::RequestTimeoutMs => i64::MAX as u64,
        };
        (QuotaAmount(1), QuotaAmount(max))
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxPending => policy.max_pending.into(),
            Self::MaxCryptoWorkers => policy.max_crypto_workers.into(),
            Self::RequestTimeoutMs => QuotaAmount(policy.request_timeout_ms),
        }
    }
}

/// Desired startup authentication job policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthAdmissionQuotaPatch {
    /// New number of original authentication worker reservations.
    pub max_pending: Option<QuotaAmount>,
    /// New number of native password CPU slots.
    pub max_crypto_workers: Option<QuotaAmount>,
    /// New original typed request lifetime.
    pub request_timeout_ms: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for AuthAdmissionQuotaPatch {
    type Values = AuthAdmissionQuotaLimits;
    type Key = AuthAdmissionQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["web", "authentication"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::AuthAdmission;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        (&settings.web.authentication).into()
    }

    fn defaults() -> Self::Values {
        (&Authentication::default()).into()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy
            .validate()
            .map_err(|error| NGError::ConfigurationError(error.to_string()))
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.max_pending,
            self.max_crypto_workers,
            self.request_timeout_ms,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            match key {
                AuthAdmissionQuotaKey::MaxPending => {
                    policy.max_pending = usize::try_from(amount.0)?
                }
                AuthAdmissionQuotaKey::MaxCryptoWorkers => {
                    policy.max_crypto_workers = usize::try_from(amount.0)?
                }
                AuthAdmissionQuotaKey::RequestTimeoutMs => policy.request_timeout_ms = amount.0,
            }
        }
        Self::validate(&policy)?;
        Ok(policy)
    }
}

/// Original admitted work and native credential slots.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthAdmissionQuotaSnapshot {
    /// Actual authentication worker incarnation.
    pub owner_id: Uuid,
    /// Startup policy revision of that owner.
    pub policy_revision: QuotaAmount,
    /// UTC time of the original work observation.
    pub sampled_at: DateTime<Utc>,
    /// Whether the original owner accepts authentication work.
    pub accepting: bool,
    /// Owned accepted auth requests, including unobserved tasks.
    pub requests: QuotaUsage,
    /// Active actual password CPU leases.
    pub crypto: QuotaUsage,
    /// Original request lifetime in milliseconds.
    pub request_timeout_ms: QuotaAmount,
    /// Work refused before an original request slot was granted.
    pub refused_requests: QuotaAmount,
    /// Actual deadline expirations while waiting for an original crypto slot.
    pub refused_crypto_waits: QuotaAmount,
}

impl AuthAdmissionQuotaSnapshot {
    /// Compare all fields to the original boot's actual authentication configuration.
    pub fn has_policy(&self, policy: &AuthAdmissionQuotaLimits) -> bool {
        AuthAdmissionQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}
