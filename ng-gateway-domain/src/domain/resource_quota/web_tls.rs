//! Original Web TLS policy and observations of numeric application reservations.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::{
    error::NGResult,
    settings::{Settings, TlsPemLimits, TlsWorkLimits, WebTls},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The two original TLS limit tables are validated together before either can be saved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebTlsQuotaPolicy {
    /// Material limits resolved by the original TLS mode.
    pub pem: TlsPemLimits,
    /// Original material worker and native identity reservation limits.
    pub work: TlsWorkLimits,
}

impl From<&WebTls> for WebTlsQuotaPolicy {
    fn from(value: &WebTls) -> Self {
        match value {
            WebTls::Disabled => Self::default(),
            WebTls::Provided(policy) => Self {
                pem: policy.pem_limits,
                work: policy.work_limits,
            },
            WebTls::Managed(policy) => Self {
                pem: policy.pem_limits,
                work: policy.work_limits,
            },
        }
    }
}

impl WebTlsQuotaPolicy {
    fn validate(&self) -> NGResult<()> {
        self.pem.validate()?;
        self.work.validate(self.pem)
    }
}

/// Where the activated owner obtains the identity it currently serves.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebTlsQuotaMode {
    /// Uses operator-provided files without mutation.
    Provided,
    /// Owns and renews the committed authority and leaf records.
    Managed,
}

/// Numeric sizes from the actual successfully compiled TLS identity materials.
#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebTlsPemFootprint {
    /// Largest complete PEM input participating in this identity.
    pub encoded_bytes: QuotaAmount,
    /// Largest decoded block participating in this identity.
    pub der_block_bytes: QuotaAmount,
    /// Largest sum of decoded blocks in a complete input.
    pub der_total_bytes: QuotaAmount,
    /// Largest complete certificate-chain count.
    pub certificates: QuotaAmount,
}

impl WebTlsPemFootprint {
    /// Combine independently validated complete inputs without adding their per-file charges.
    pub fn merge(self, other: Self) -> Self {
        Self {
            encoded_bytes: QuotaAmount(self.encoded_bytes.0.max(other.encoded_bytes.0)),
            der_block_bytes: QuotaAmount(self.der_block_bytes.0.max(other.der_block_bytes.0)),
            der_total_bytes: QuotaAmount(self.der_total_bytes.0.max(other.der_total_bytes.0)),
            certificates: QuotaAmount(self.certificates.0.max(other.certificates.0)),
        }
    }

    /// Check whether the existing original numeric admissions still fit.
    pub fn fits(self, limits: TlsPemLimits) -> bool {
        self.encoded_bytes.0 <= limits.max_encoded_bytes as u64
            && self.der_block_bytes.0 <= limits.max_der_block_bytes as u64
            && self.der_total_bytes.0 <= limits.max_der_total_bytes as u64
            && self.certificates.0 <= limits.max_certificates as u64
    }
}

/// Original numeric TLS observations from the activated owner, without material.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebTlsPemQuotaSnapshot {
    /// Issuing process owner identity.
    pub owner_id: Uuid,
    /// The original immutable configured limits retain one revision per owner.
    pub policy_revision: QuotaAmount,
    /// UTC time of the sample.
    pub sampled_at: DateTime<Utc>,
    /// Whether the current valid identity and TLS owner are available.
    pub accepting: bool,
    /// Actual material source mode.
    pub mode: WebTlsQuotaMode,
    /// Largest numeric material charges of the currently published identity.
    pub footprint: WebTlsPemFootprint,
    /// Largest observed material charges across identities published by this owner.
    pub peak: WebTlsPemFootprint,
    /// Configured encoded bytes per complete input.
    pub max_encoded_bytes: QuotaAmount,
    /// Configured decoded bytes per block.
    pub max_der_block_bytes: QuotaAmount,
    /// Configured decoded bytes per complete input.
    pub max_der_total_bytes: QuotaAmount,
    /// Configured certificate-chain count.
    pub max_certificates: QuotaAmount,
    /// Original complete encoded input bound refusals.
    pub refused_encoded: QuotaAmount,
    /// Original public parser decoded input limit refusals.
    pub refused_decoded: QuotaAmount,
    /// Original public parser block-count or fixed key-count rule refusals.
    pub refused_block_policy: QuotaAmount,
}

/// Charged original TLS work and retained budgets. Opaque native memory has no readback.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebTlsWorkQuotaSnapshot {
    /// Issuing process owner identity.
    pub owner_id: Uuid,
    /// Original startup policy revision.
    pub policy_revision: QuotaAmount,
    /// UTC time of the sample.
    pub sampled_at: DateTime<Utc>,
    /// Whether the active TLS owner still accepts new work.
    pub accepting: bool,
    /// Bytes charged to the actual worker backing domain, including standing owner overhead.
    pub work_backing: QuotaUsage,
    /// Bytes charged to the shared native identity and handshake signer domain.
    pub retained_backing: QuotaUsage,
    /// Standing root charge of the same retained budget used for policy validation.
    pub retained_control_bytes: QuotaAmount,
    /// Configured reservation per material worker.
    pub max_work_bytes: QuotaAmount,
    /// Configured reservation per native identity generation.
    pub identity_bytes: QuotaAmount,
    /// Configured minimum reservation per native handshake signer.
    pub signer_bytes: QuotaAmount,
    /// Actual admission charge for one signer of the installed generation.
    pub effective_signer_bytes: QuotaAmount,
    /// Original material work budget refusals.
    pub refused_work: QuotaAmount,
    /// Original native identity budget refusals.
    pub refused_identity: QuotaAmount,
    /// Original native signer budget refusals.
    pub refused_signer: QuotaAmount,
}

/// One consistent observation of the two scopes from the same TLS owner.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebTlsQuotaSnapshot {
    /// Original material numerical policy and currently serving identity charges.
    pub pem: WebTlsPemQuotaSnapshot,
    /// Charged worker and retained identity/signer bytes.
    pub work: WebTlsWorkQuotaSnapshot,
}

impl WebTlsQuotaSnapshot {
    /// Verify both numeric TLS tables before acknowledging boot activation.
    pub fn has_policy(&self, policy: &WebTlsQuotaPolicy) -> bool {
        WebTlsPemQuotaKey::ALL
            .iter()
            .all(|&key| key.running(&self.pem) == key.configured(policy))
            && WebTlsWorkQuotaKey::ALL
                .iter()
                .all(|&key| key.running(&self.work) == key.configured(policy))
    }
}

/// Backpointer-free projection of the activated original TLS owner.
pub trait WebTlsQuotaSource: Send + Sync {
    /// Obtain exact logical quota observations without retaining TLS material.
    fn sample_tls(&self) -> Option<WebTlsQuotaSnapshot>;
}

/// Editable complete PEM material fields of the original Web TLS owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebTlsPemQuotaKey {
    /// Complete encoded bytes per original input.
    MaxEncodedBytes,
    /// Decoded bytes in an individual block.
    MaxDerBlockBytes,
    /// Total decoded bytes in a complete file.
    MaxDerTotalBytes,
    /// Certificate count of a complete chain.
    MaxCertificates,
}

impl WebTlsPemQuotaKey {
    /// Read the corresponding value sampled from the installed owner.
    pub fn running(self, sample: &WebTlsPemQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxEncodedBytes => sample.max_encoded_bytes,
            Self::MaxDerBlockBytes => sample.max_der_block_bytes,
            Self::MaxDerTotalBytes => sample.max_der_total_bytes,
            Self::MaxCertificates => sample.max_certificates,
        }
    }
}

impl GlobalQuotaKey for WebTlsPemQuotaKey {
    type Values = WebTlsQuotaPolicy;
    const ALL: &'static [Self] = &[
        Self::MaxEncodedBytes,
        Self::MaxDerBlockBytes,
        Self::MaxDerTotalBytes,
        Self::MaxCertificates,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxEncodedBytes => "max_encoded_bytes",
            Self::MaxDerBlockBytes => "max_der_block_bytes",
            Self::MaxDerTotalBytes => "max_der_total_bytes",
            Self::MaxCertificates => "max_certificates",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxCertificates => QuotaUnit::Count,
            _ => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let (minimum, maximum) = match self {
            Self::MaxEncodedBytes => (1024, 1024 * 1024),
            Self::MaxDerBlockBytes => (64, 1024 * 1024),
            Self::MaxDerTotalBytes => (64, 1024 * 1024),
            Self::MaxCertificates => (1, 64),
        };
        (QuotaAmount(minimum), QuotaAmount(maximum))
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxEncodedBytes => policy.pem.max_encoded_bytes.into(),
            Self::MaxDerBlockBytes => policy.pem.max_der_block_bytes.into(),
            Self::MaxDerTotalBytes => policy.pem.max_der_total_bytes.into(),
            Self::MaxCertificates => policy.pem.max_certificates.into(),
        }
    }
}

/// Edit only original TLS complete PEM material values within the existing startup table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebTlsPemQuotaPatch {
    /// Complete encoded bytes per original input.
    pub max_encoded_bytes: Option<QuotaAmount>,
    /// Decoded bytes in an individual block.
    pub max_der_block_bytes: Option<QuotaAmount>,
    /// Total decoded bytes in a complete file.
    pub max_der_total_bytes: Option<QuotaAmount>,
    /// Certificate count of a complete chain.
    pub max_certificates: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for WebTlsPemQuotaPatch {
    type Values = WebTlsQuotaPolicy;
    type Key = WebTlsPemQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["web", "tls", "pem_limits"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::WebTlsPem;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        (&settings.web.tls).into()
    }

    fn defaults() -> Self::Values {
        WebTlsQuotaPolicy::default()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.max_encoded_bytes,
            self.max_der_block_bytes,
            self.max_der_total_bytes,
            self.max_certificates,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            let amount = usize::try_from(amount.0)?;
            match key {
                WebTlsPemQuotaKey::MaxEncodedBytes => policy.pem.max_encoded_bytes = amount,
                WebTlsPemQuotaKey::MaxDerBlockBytes => policy.pem.max_der_block_bytes = amount,
                WebTlsPemQuotaKey::MaxDerTotalBytes => policy.pem.max_der_total_bytes = amount,
                WebTlsPemQuotaKey::MaxCertificates => policy.pem.max_certificates = amount,
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

/// Editable original work and retention fields of the original Web TLS owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebTlsWorkQuotaKey {
    /// Reservation for a material worker, excluding standing overhead.
    MaxWorkBytes,
    /// Reservation for one native identity generation.
    IdentityBytes,
    /// Reservation for one native handshake signer.
    SignerBytes,
    /// Aggregate retained identity and signer budget.
    MaxRetainedBytes,
}

impl WebTlsWorkQuotaKey {
    /// Read the corresponding value sampled from the installed owner.
    pub fn running(self, sample: &WebTlsWorkQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxWorkBytes => sample.max_work_bytes,
            Self::IdentityBytes => sample.identity_bytes,
            Self::SignerBytes => sample.signer_bytes,
            Self::MaxRetainedBytes => sample.retained_backing.limit,
        }
    }
}

impl GlobalQuotaKey for WebTlsWorkQuotaKey {
    type Values = WebTlsQuotaPolicy;
    const ALL: &'static [Self] = &[
        Self::MaxWorkBytes,
        Self::IdentityBytes,
        Self::SignerBytes,
        Self::MaxRetainedBytes,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxWorkBytes => "max_work_bytes",
            Self::IdentityBytes => "identity_bytes",
            Self::SignerBytes => "signer_bytes",
            Self::MaxRetainedBytes => "max_retained_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        QuotaUnit::Bytes
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let (minimum, maximum) = match self {
            Self::MaxWorkBytes => (4 * 1024 * 1024 + 16 * 1024, 1024 * 1024 * 1024),
            Self::IdentityBytes => (256 * 1024, 64 * 1024 * 1024),
            Self::SignerBytes => (4096, 1024 * 1024),
            Self::MaxRetainedBytes => (2 * 256 * 1024, 1024 * 1024 * 1024),
        };
        (QuotaAmount(minimum), QuotaAmount(maximum))
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxWorkBytes => policy.work.max_work_bytes.into(),
            Self::IdentityBytes => policy.work.identity_bytes.into(),
            Self::SignerBytes => policy.work.signer_bytes.into(),
            Self::MaxRetainedBytes => policy.work.max_retained_bytes.into(),
        }
    }
}

/// Edit only original TLS original work and retention values within the existing startup table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebTlsWorkQuotaPatch {
    /// Reservation for a material worker, excluding standing overhead.
    pub max_work_bytes: Option<QuotaAmount>,
    /// Reservation for one native identity generation.
    pub identity_bytes: Option<QuotaAmount>,
    /// Reservation for one native handshake signer.
    pub signer_bytes: Option<QuotaAmount>,
    /// Aggregate retained identity and signer budget.
    pub max_retained_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for WebTlsWorkQuotaPatch {
    type Values = WebTlsQuotaPolicy;
    type Key = WebTlsWorkQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["web", "tls", "work_limits"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::WebTlsWork;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        (&settings.web.tls).into()
    }

    fn defaults() -> Self::Values {
        WebTlsQuotaPolicy::default()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.max_work_bytes,
            self.identity_bytes,
            self.signer_bytes,
            self.max_retained_bytes,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            let amount = usize::try_from(amount.0)?;
            match key {
                WebTlsWorkQuotaKey::MaxWorkBytes => policy.work.max_work_bytes = amount,
                WebTlsWorkQuotaKey::IdentityBytes => policy.work.identity_bytes = amount,
                WebTlsWorkQuotaKey::SignerBytes => policy.work.signer_bytes = amount,
                WebTlsWorkQuotaKey::MaxRetainedBytes => policy.work.max_retained_bytes = amount,
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::NGError;
    use ng_gateway_runtime::admission::ByteBudget;
    use std::error::Error as StdError;

    #[test]
    fn work_quota_patch_counts_the_retained_budget_root() -> Result<(), Box<dyn StdError>> {
        let current = WebTlsQuotaPolicy::default();
        let root = ByteBudget::category_control_bytes()?;
        let minimum = current.work.identity_bytes * 2 + root;
        let change = |limit: usize| {
            WebTlsWorkQuotaPatch {
                max_work_bytes: None,
                identity_bytes: None,
                signer_bytes: None,
                max_retained_bytes: Some(limit.into()),
            }
            .desired(current)
        };
        assert!(matches!(
            change(minimum - 1),
            Err(NGError::ConfigurationError(reason))
                if reason.contains(&minimum.to_string())
        ));
        assert_eq!(change(minimum)?.work.max_retained_bytes, minimum);
        Ok(())
    }
}
