//! Bounded, monotonic login admission before expensive password verification.
use chrono::Utc;
use ng_gateway_error::auth::AuthError;
use ng_gateway_models::{
    domain::resource_quota::{
        login_admission::LoginAdmissionQuotaSnapshot, QuotaAmount, QuotaUsage,
    },
    settings::LoginAdmissionQuotaLimits,
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Clone, Copy)]
struct Bucket {
    tokens: usize,
    updated: Instant,
}

impl Bucket {
    fn refill(&mut self, now: Instant, capacity: usize, period: Duration) {
        let periods = now.saturating_duration_since(self.updated).as_nanos() / period.as_nanos();
        if periods == 0 {
            return;
        }
        let added = usize::try_from(periods).unwrap_or(usize::MAX);
        self.tokens = self.tokens.saturating_add(added).min(capacity);
        // Preserve the fractional refill interval rather than making busy clients starve.
        let remainder = now.saturating_duration_since(self.updated).as_nanos() % period.as_nanos();
        self.updated = now - Duration::from_nanos(u64::try_from(remainder).unwrap_or(u64::MAX));
    }
}

pub(super) struct LoginAdmission {
    policy: LoginAdmissionQuotaLimits,
    global: Bucket,
    accounts: HashMap<String, Bucket>,
    peak_accounts: usize,
    refused_global_tokens: u64,
    refused_account_tokens: u64,
    refused_account_slots: u64,
}

impl LoginAdmission {
    pub fn new(policy: LoginAdmissionQuotaLimits, now: Instant) -> Self {
        Self {
            policy,
            global: Bucket {
                tokens: policy.login_burst,
                updated: now,
            },
            accounts: HashMap::new(),
            peak_accounts: 0,
            refused_global_tokens: 0,
            refused_account_tokens: 0,
            refused_account_slots: 0,
        }
    }

    pub fn admit(&mut self, username: &str, now: Instant) -> Result<(), AuthError> {
        if username.is_empty() || username.len() > 512 || username.chars().count() > 128 {
            return Err(AuthError::InvalidRequest);
        }
        self.global.refill(
            now,
            self.policy.login_burst,
            Duration::from_millis(self.policy.login_refill_ms),
        );
        if self.global.tokens == 0 {
            self.refused_global_tokens = self.refused_global_tokens.saturating_add(1);
            return Err(AuthError::Capacity);
        }
        let period = Duration::from_millis(self.policy.login_account_refill_ms);
        self.accounts.retain(|_, bucket| {
            bucket.refill(now, self.policy.login_account_burst, period);
            bucket.tokens < self.policy.login_account_burst
        });
        if !self.accounts.contains_key(username)
            && self.accounts.len() >= self.policy.max_login_accounts
        {
            self.refused_account_slots = self.refused_account_slots.saturating_add(1);
            return Err(AuthError::Capacity);
        }
        self.global.tokens -= 1;
        let bucket = self.accounts.entry(username.into()).or_insert(Bucket {
            tokens: self.policy.login_account_burst,
            updated: now,
        });
        if bucket.tokens == 0 {
            self.refused_account_tokens = self.refused_account_tokens.saturating_add(1);
            return Err(AuthError::Capacity);
        }
        bucket.tokens -= 1;
        self.peak_accounts = self.peak_accounts.max(self.accounts.len());
        Ok(())
    }

    /// Observe the original limits and derive current tokens without mutating the limiter.
    pub fn sample(
        &self,
        owner_id: Uuid,
        accepting: bool,
        now: Instant,
    ) -> LoginAdmissionQuotaSnapshot {
        let mut global = self.global;
        global.refill(
            now,
            self.policy.login_burst,
            Duration::from_millis(self.policy.login_refill_ms),
        );
        let accounts = self.accounts.len();
        LoginAdmissionQuotaSnapshot {
            owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: Utc::now(),
            accepting,
            accounts: QuotaUsage {
                limit: self.policy.max_login_accounts.into(),
                used: accounts.into(),
                peak: self.peak_accounts.into(),
                available: self
                    .policy
                    .max_login_accounts
                    .saturating_sub(accounts)
                    .into(),
            },
            global_token_capacity: self.policy.login_burst.into(),
            global_tokens_available: global.tokens.into(),
            global_refill_ms: QuotaAmount(self.policy.login_refill_ms),
            account_token_capacity: self.policy.login_account_burst.into(),
            account_refill_ms: QuotaAmount(self.policy.login_account_refill_ms),
            refused_global_tokens: QuotaAmount(self.refused_global_tokens),
            refused_account_tokens: QuotaAmount(self.refused_account_tokens),
            refused_account_slots: QuotaAmount(self.refused_account_slots),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_and_global_floods_are_bounded_and_refill_without_wall_time() {
        let policy = LoginAdmissionQuotaLimits {
            login_burst: 3,
            login_refill_ms: 1000,
            login_account_burst: 1,
            login_account_refill_ms: 10_000,
            max_login_accounts: 2,
        };
        let start = Instant::now();
        let owner = Uuid::new_v4();
        let mut limit = LoginAdmission::new(policy, start);
        assert!(limit.admit("one", start).is_ok());
        assert!(limit.admit("one", start).is_err());
        assert!(limit.admit("two", start).is_ok());
        assert!(limit.admit("two", start).is_err());
        assert!(limit
            .admit("three", start + Duration::from_secs(1))
            .is_err());
        let later = start + Duration::from_secs(10);
        let retained = limit.sample(owner, true, later);
        assert!(retained.has_policy(&policy));
        assert_eq!(retained.accounts.used, QuotaAmount(2));
        assert_eq!(retained.accounts.available, QuotaAmount(0));
        assert_eq!(retained.global_tokens_available, QuotaAmount(3));
        assert_eq!(retained.refused_global_tokens, QuotaAmount(1));
        assert_eq!(retained.refused_account_tokens, QuotaAmount(1));
        assert_eq!(retained.refused_account_slots, QuotaAmount(1));
        assert!(limit.admit("one", later).is_ok());
        let retired = limit.sample(owner, true, later);
        assert_eq!(retired.accounts.used, QuotaAmount(1));
        assert_eq!(retired.accounts.peak, QuotaAmount(2));
        assert_eq!(retired.global_tokens_available, QuotaAmount(2));
    }
}
