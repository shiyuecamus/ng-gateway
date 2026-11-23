//! Original startup policy and durable accounting for reviewed publications.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
};
use crate::settings::{EngineeringPublicationQuotaLimits, EngineeringSettings, Settings};
use chrono::{DateTime, Utc};
use ng_gateway_error::NGResult;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The two original durable limits owned by the publication writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineeringPublicationQuotaKey {
    /// Maximum number of retained publication revisions.
    MaxPublications,
    /// Maximum stored logical byte charge.
    MaxPublicationBytes,
}

impl EngineeringPublicationQuotaKey {
    /// Read the installed limit from the writer that uses it.
    pub fn running(self, sample: &EngineeringPublicationQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxPublications => sample.max_publications,
            Self::MaxPublicationBytes => sample.max_publication_bytes,
        }
    }
}

impl GlobalQuotaKey for EngineeringPublicationQuotaKey {
    type Values = EngineeringPublicationQuotaLimits;
    const ALL: &'static [Self] = &[Self::MaxPublications, Self::MaxPublicationBytes];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxPublications => "max_publications",
            Self::MaxPublicationBytes => "max_publication_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxPublications => QuotaUnit::Count,
            Self::MaxPublicationBytes => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        match self {
            Self::MaxPublications => (
                QuotaAmount(1),
                EngineeringPublicationQuotaLimits::MAX_PUBLICATIONS.into(),
            ),
            Self::MaxPublicationBytes => (
                QuotaAmount(EngineeringPublicationQuotaLimits::MIN_BYTES),
                QuotaAmount(EngineeringPublicationQuotaLimits::MAX_BYTES),
            ),
        }
    }

    fn configured(self, limits: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxPublications => limits.max_publications.into(),
            Self::MaxPublicationBytes => QuotaAmount(limits.max_publication_bytes),
        }
    }
}

/// Update the original two TOML leaves using the singleton settings writer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringPublicationQuotaPatch {
    /// Desired retained revision count.
    pub max_publications: Option<QuotaAmount>,
    /// Desired total logical storage charge.
    pub max_publication_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for EngineeringPublicationQuotaPatch {
    type Values = EngineeringPublicationQuotaLimits;
    type Key = EngineeringPublicationQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "engineering"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::EngineeringPublication;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        EngineeringPublicationQuotaLimits::from(&settings.general.engineering)
    }

    fn defaults() -> Self::Values {
        EngineeringPublicationQuotaLimits::from(&EngineeringSettings::default())
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [self.max_publications, self.max_publication_bytes]
            .into_iter()
            .zip(Self::Key::ALL.iter().copied())
            .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            match key {
                EngineeringPublicationQuotaKey::MaxPublications => {
                    policy.max_publications = usize::try_from(amount.0)?
                }
                EngineeringPublicationQuotaKey::MaxPublicationBytes => {
                    policy.max_publication_bytes = amount.0
                }
            }
        }
        policy.validate()?;
        Ok(policy)
    }
}

/// One coherent read of the authoritative SQLite singleton charge.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineeringPublicationUsage {
    /// Timestamp of the persistent charge read.
    pub sampled_at: DateTime<Utc>,
    /// Retained reviewed publication revisions.
    pub used_count: QuotaAmount,
    /// Logical byte charge including reviewed records and retained references.
    pub used_bytes: QuotaAmount,
}

/// Runtime policy witness and per-process denial reasons of the original writer.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineeringPublicationQuotaSnapshot {
    /// Original configuration writer identity.
    pub owner_id: Uuid,
    /// Installed startup policy revision.
    pub policy_revision: QuotaAmount,
    /// Installed policy observation time.
    pub sampled_at: DateTime<Utc>,
    /// Original configuration writer is accepting operations.
    pub accepting: bool,
    /// Installed durable record limit.
    pub max_publications: QuotaAmount,
    /// Installed logical byte limit.
    pub max_publication_bytes: QuotaAmount,
    /// Actual SQLite usage, absent when its bounded read is unavailable.
    pub storage: Option<EngineeringPublicationUsage>,
    /// New records refused by the original count predicate.
    pub refused_publication_count: QuotaAmount,
    /// New records refused by the original byte predicate.
    pub refused_publication_bytes: QuotaAmount,
}

impl EngineeringPublicationQuotaSnapshot {
    /// Reconcile the installed startup limits with their durable operation.
    pub fn has_policy(&self, policy: &EngineeringPublicationQuotaLimits) -> bool {
        EngineeringPublicationQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}
