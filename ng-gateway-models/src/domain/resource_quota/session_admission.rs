//! Original durable session issuance and in-process session lease quotas.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::settings::{Authentication, SessionAdmissionQuotaLimits, Settings};
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Installed fields used by the original session and lease consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionAdmissionQuotaKey {
    /// Live sessions across the gateway.
    MaxSessions,
    /// Live sessions for one authorized user.
    MaxSessionsPerUser,
}

impl SessionAdmissionQuotaKey {
    /// Read the installed field directly from the authentication owner.
    pub fn running(self, sample: &SessionAdmissionQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxSessions => sample.max_sessions,
            Self::MaxSessionsPerUser => sample.max_sessions_per_user,
        }
    }
}

impl GlobalQuotaKey for SessionAdmissionQuotaKey {
    type Values = SessionAdmissionQuotaLimits;
    const ALL: &'static [Self] = &[Self::MaxSessions, Self::MaxSessionsPerUser];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxSessions => "max_sessions",
            Self::MaxSessionsPerUser => "max_sessions_per_user",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        QuotaUnit::Count
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        (
            QuotaAmount(1),
            QuotaAmount((usize::MAX as u64).min(i64::MAX as u64)),
        )
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxSessions => policy.max_sessions.into(),
            Self::MaxSessionsPerUser => policy.max_sessions_per_user.into(),
        }
    }
}

/// Apply only through the original Web authentication startup table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionAdmissionQuotaPatch {
    /// New gateway-wide live session limit.
    pub max_sessions: Option<QuotaAmount>,
    /// New maximum live sessions for one user.
    pub max_sessions_per_user: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for SessionAdmissionQuotaPatch {
    type Values = SessionAdmissionQuotaLimits;
    type Key = SessionAdmissionQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["web", "authentication"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::SessionAdmission;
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
        [self.max_sessions, self.max_sessions_per_user]
            .into_iter()
            .zip(Self::Key::ALL.iter().copied())
            .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            match key {
                SessionAdmissionQuotaKey::MaxSessions => {
                    policy.max_sessions = usize::try_from(amount.0)?;
                }
                SessionAdmissionQuotaKey::MaxSessionsPerUser => {
                    policy.max_sessions_per_user = usize::try_from(amount.0)?;
                }
            }
        }
        Self::validate(&policy)?;
        Ok(policy)
    }
}

/// Live session counts from a bounded read of the original SQLite store.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveSessionQuotaSample {
    /// Observation time used for the original expiry predicate.
    pub sampled_at: DateTime<Utc>,
    /// Original charged rows, including sessions surviving an ordinary process restart.
    pub usage: QuotaUsage,
}

/// The original authentication limits, stored session counts and actual lease registry.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionAdmissionQuotaSnapshot {
    /// Identity of this process's real authentication owner.
    pub owner_id: Uuid,
    /// Installed startup policy revision.
    pub policy_revision: QuotaAmount,
    /// UTC time of policy and in-process lease observation.
    pub sampled_at: DateTime<Utc>,
    /// Whether the authentication owner is accepting work.
    pub accepting: bool,
    /// Installed maximum live sessions used by both original consumers.
    pub max_sessions: QuotaAmount,
    /// Installed per-user issuance bound.
    pub max_sessions_per_user: QuotaAmount,
    /// SQLite occupancy, independently unavailable when its bounded read cannot complete.
    pub active_sessions: Option<ActiveSessionQuotaSample>,
    /// Original weak lease registry entries, including entries awaiting their next sweep.
    pub session_leases: Option<QuotaUsage>,
    /// SQLite rejected a new issuance at the gateway-wide bound.
    pub refused_total_slots: QuotaAmount,
    /// SQLite rejected a new issuance at the per-user bound.
    pub refused_user_slots: QuotaAmount,
    /// The original lease registry refused another tracked entry.
    pub refused_lease_slots: QuotaAmount,
    /// The original lease cancellation root could not reserve backing.
    pub refused_lease_backing: QuotaAmount,
}

impl SessionAdmissionQuotaSnapshot {
    /// Confirm the desired file policy with the actual startup authority.
    pub fn has_policy(&self, policy: &SessionAdmissionQuotaLimits) -> bool {
        SessionAdmissionQuotaKey::ALL
            .iter()
            .all(|&key| key.running(self) == key.configured(policy))
    }
}
