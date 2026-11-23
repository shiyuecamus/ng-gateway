//! Startup policy of the original login limiter.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::settings::{Authentication, LoginAdmissionQuotaLimits, Settings};
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Original login token and account table startup fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginAdmissionQuotaKey {
    /// Global token capacity.
    LoginBurst,
    /// Interval for adding one global token.
    LoginRefillMs,
    /// Account token capacity.
    LoginAccountBurst,
    /// Interval for adding one account token.
    LoginAccountRefillMs,
    /// Retained account table slots.
    MaxLoginAccounts,
}

impl LoginAdmissionQuotaKey {
    /// Read the installed value from the actual login limiter.
    pub fn running(self, sample: &LoginAdmissionQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::LoginBurst => sample.global_token_capacity,
            Self::LoginRefillMs => sample.global_refill_ms,
            Self::LoginAccountBurst => sample.account_token_capacity,
            Self::LoginAccountRefillMs => sample.account_refill_ms,
            Self::MaxLoginAccounts => sample.accounts.limit,
        }
    }
}

impl GlobalQuotaKey for LoginAdmissionQuotaKey {
    type Values = LoginAdmissionQuotaLimits;
    const ALL: &'static [Self] = &[
        Self::LoginBurst,
        Self::LoginRefillMs,
        Self::LoginAccountBurst,
        Self::LoginAccountRefillMs,
        Self::MaxLoginAccounts,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::LoginBurst => "login_burst",
            Self::LoginRefillMs => "login_refill_ms",
            Self::LoginAccountBurst => "login_account_burst",
            Self::LoginAccountRefillMs => "login_account_refill_ms",
            Self::MaxLoginAccounts => "max_login_accounts",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::LoginRefillMs | Self::LoginAccountRefillMs => QuotaUnit::Milliseconds,
            Self::LoginBurst | Self::LoginAccountBurst | Self::MaxLoginAccounts => QuotaUnit::Count,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let maximum = match self.unit() {
            QuotaUnit::Count => (usize::MAX as u64).min(i64::MAX as u64),
            _ => i64::MAX as u64,
        };
        (QuotaAmount(1), QuotaAmount(maximum))
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::LoginBurst => policy.login_burst.into(),
            Self::LoginRefillMs => QuotaAmount(policy.login_refill_ms),
            Self::LoginAccountBurst => policy.login_account_burst.into(),
            Self::LoginAccountRefillMs => QuotaAmount(policy.login_account_refill_ms),
            Self::MaxLoginAccounts => policy.max_login_accounts.into(),
        }
    }
}

/// Desired startup policy changes using the original authentication table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LoginAdmissionQuotaPatch {
    /// New global token capacity.
    pub login_burst: Option<QuotaAmount>,
    /// New interval for adding a global token.
    pub login_refill_ms: Option<QuotaAmount>,
    /// New token capacity per account.
    pub login_account_burst: Option<QuotaAmount>,
    /// New interval for adding a token per account.
    pub login_account_refill_ms: Option<QuotaAmount>,
    /// New retained account table capacity.
    pub max_login_accounts: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for LoginAdmissionQuotaPatch {
    type Values = LoginAdmissionQuotaLimits;
    type Key = LoginAdmissionQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["web", "authentication"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::LoginAdmission;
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
            self.login_burst,
            self.login_refill_ms,
            self.login_account_burst,
            self.login_account_refill_ms,
            self.max_login_accounts,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            match key {
                LoginAdmissionQuotaKey::LoginBurst => {
                    policy.login_burst = usize::try_from(amount.0)?
                }
                LoginAdmissionQuotaKey::LoginRefillMs => policy.login_refill_ms = amount.0,
                LoginAdmissionQuotaKey::LoginAccountBurst => {
                    policy.login_account_burst = usize::try_from(amount.0)?;
                }
                LoginAdmissionQuotaKey::LoginAccountRefillMs => {
                    policy.login_account_refill_ms = amount.0;
                }
                LoginAdmissionQuotaKey::MaxLoginAccounts => {
                    policy.max_login_accounts = usize::try_from(amount.0)?;
                }
            }
        }
        Self::validate(&policy)?;
        Ok(policy)
    }
}

/// The original token limit and actual retained account table, without identities.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginAdmissionQuotaSnapshot {
    /// Stable authentication owner identity over this process lifetime.
    pub owner_id: Uuid,
    /// Installed startup policy revision.
    pub policy_revision: QuotaAmount,
    /// UTC time of the original limiter sample.
    pub sampled_at: DateTime<Utc>,
    /// Whether the original authentication service is accepting work.
    pub accepting: bool,
    /// Current physical account bucket entries and their observed high-water count.
    pub accounts: QuotaUsage,
    /// Maximum number of tokens held by the original global bucket.
    pub global_token_capacity: QuotaAmount,
    /// Tokens available from that bucket at the sampled monotonic instant.
    pub global_tokens_available: QuotaAmount,
    /// Milliseconds between global token refills.
    pub global_refill_ms: QuotaAmount,
    /// Maximum token capacity per account.
    pub account_token_capacity: QuotaAmount,
    /// Milliseconds between account token refills.
    pub account_refill_ms: QuotaAmount,
    /// Global tokens were unavailable when the original limiter rejected a login.
    pub refused_global_tokens: QuotaAmount,
    /// An existing account exhausted its tokens.
    pub refused_account_tokens: QuotaAmount,
    /// A new account could not enter the retained account table.
    pub refused_account_slots: QuotaAmount,
}

impl LoginAdmissionQuotaSnapshot {
    /// Confirm every field from the actual process's original limiter.
    pub fn has_policy(&self, policy: &LoginAdmissionQuotaLimits) -> bool {
        LoginAdmissionQuotaKey::ALL
            .iter()
            .all(|&key| key.running(self) == key.configured(policy))
    }
}
