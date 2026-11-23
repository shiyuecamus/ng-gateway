//! The original bounded authorization graph and its restart-only configuration.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::settings::{Authentication, AuthorizationPolicyQuotaLimits, Settings};
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Original startup bounds on authorization graph inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizationPolicyQuotaKey {
    /// Enabled identity, role, membership and policy inputs.
    MaxPolicyEntries,
    /// Logical bytes charged for those source inputs.
    MaxPolicyBytes,
}

impl AuthorizationPolicyQuotaKey {
    /// Read the current installed graph limit.
    pub fn running(self, sample: &AuthorizationPolicyQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxPolicyEntries => sample.entries.limit,
            Self::MaxPolicyBytes => sample.input_bytes.limit,
        }
    }
}

impl GlobalQuotaKey for AuthorizationPolicyQuotaKey {
    type Values = AuthorizationPolicyQuotaLimits;
    const ALL: &'static [Self] = &[Self::MaxPolicyEntries, Self::MaxPolicyBytes];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxPolicyEntries => "max_policy_entries",
            Self::MaxPolicyBytes => "max_policy_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::MaxPolicyEntries => QuotaUnit::Count,
            Self::MaxPolicyBytes => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let maximum = match self {
            Self::MaxPolicyEntries => AuthorizationPolicyQuotaLimits::MAX_ENTRIES,
            Self::MaxPolicyBytes => AuthorizationPolicyQuotaLimits::MAX_BYTES,
        };
        (QuotaAmount(1), maximum.into())
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxPolicyEntries => policy.max_policy_entries.into(),
            Self::MaxPolicyBytes => policy.max_policy_bytes.into(),
        }
    }
}

/// Desired limits written through the original authentication startup table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorizationPolicyQuotaPatch {
    /// Proposed count of charged graph inputs.
    pub max_policy_entries: Option<QuotaAmount>,
    /// Proposed logical input bytes.
    pub max_policy_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for AuthorizationPolicyQuotaPatch {
    type Values = AuthorizationPolicyQuotaLimits;
    type Key = AuthorizationPolicyQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["web", "authentication"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::AuthorizationPolicy;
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
        [self.max_policy_entries, self.max_policy_bytes]
            .into_iter()
            .zip(Self::Key::ALL.iter().copied())
            .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            let next = usize::try_from(amount.0)?;
            match key {
                AuthorizationPolicyQuotaKey::MaxPolicyEntries => policy.max_policy_entries = next,
                AuthorizationPolicyQuotaKey::MaxPolicyBytes => policy.max_policy_bytes = next,
            }
        }
        Self::validate(&policy)?;
        Ok(policy)
    }
}

/// Original committed graph inputs and the installed limits of their authority.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorizationPolicyQuotaSnapshot {
    /// This process's actual authentication owner.
    pub owner_id: Uuid,
    /// Live authorization graph revision shared with the SQLite write fence.
    pub policy_revision: QuotaAmount,
    /// Time when the immutable graph was observed.
    pub sampled_at: DateTime<Utc>,
    /// Whether the original authority is active.
    pub accepting: bool,
    /// Logical count of enabled identity, role, membership and grant inputs.
    pub entries: QuotaUsage,
    /// Logical bytes charged by the source loader.
    pub input_bytes: QuotaUsage,
    /// Mutation inputs refused by the original authorization capacity checks.
    pub refused_input: QuotaAmount,
    /// Candidate graphs refused in the original identity transaction.
    pub refused_graph_write: QuotaAmount,
    /// Graph load refused by an installed logical capacity.
    pub refused_graph_load: QuotaAmount,
}

impl AuthorizationPolicyQuotaSnapshot {
    /// Verify the actual installed bounds of an active authorization generation.
    pub fn has_policy(&self, policy: &AuthorizationPolicyQuotaLimits) -> bool {
        AuthorizationPolicyQuotaKey::ALL
            .iter()
            .all(|&key| key.running(self) == key.configured(policy))
    }
}
