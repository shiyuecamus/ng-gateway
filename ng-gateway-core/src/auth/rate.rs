//! Bounded, monotonic login admission before expensive password verification.
use ng_gateway_error::auth::AuthError;
use ng_gateway_models::settings::Authentication;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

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
    global: Bucket,
    accounts: HashMap<String, Bucket>,
}
impl LoginAdmission {
    pub fn new(settings: &Authentication, now: Instant) -> Self {
        Self {
            global: Bucket {
                tokens: settings.login_burst,
                updated: now,
            },
            accounts: HashMap::new(),
        }
    }
    pub fn admit(
        &mut self,
        username: &str,
        settings: &Authentication,
        now: Instant,
    ) -> Result<(), AuthError> {
        if username.is_empty() || username.len() > 512 || username.chars().count() > 128 {
            return Err(AuthError::InvalidRequest);
        }
        self.global.refill(
            now,
            settings.login_burst,
            Duration::from_millis(settings.login_refill_ms),
        );
        if self.global.tokens == 0 {
            return Err(AuthError::Capacity);
        }
        let period = Duration::from_millis(settings.login_account_refill_ms);
        self.accounts.retain(|_, bucket| {
            bucket.refill(now, settings.login_account_burst, period);
            bucket.tokens < settings.login_account_burst
        });
        if !self.accounts.contains_key(username)
            && self.accounts.len() >= settings.max_login_accounts
        {
            return Err(AuthError::Capacity);
        }
        self.global.tokens -= 1;
        let bucket = self.accounts.entry(username.into()).or_insert(Bucket {
            tokens: settings.login_account_burst,
            updated: now,
        });
        if bucket.tokens == 0 {
            return Err(AuthError::Capacity);
        }
        bucket.tokens -= 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn account_and_global_floods_are_bounded_and_refill_without_wall_time() {
        let settings = Authentication {
            login_burst: 3,
            login_refill_ms: 1000,
            login_account_burst: 1,
            login_account_refill_ms: 10_000,
            max_login_accounts: 2,
            ..Authentication::default()
        };
        let start = Instant::now();
        let mut limit = LoginAdmission::new(&settings, start);
        assert!(limit.admit("one", &settings, start).is_ok());
        assert!(limit.admit("one", &settings, start).is_err());
        assert!(limit.admit("two", &settings, start).is_ok());
        assert!(limit
            .admit("three", &settings, start + Duration::from_secs(1))
            .is_err());
        assert_eq!(limit.accounts.len(), 2);
        assert!(limit
            .admit("one", &settings, start + Duration::from_secs(10))
            .is_ok());
        assert!(limit
            .admit("two", &settings, start + Duration::from_secs(10))
            .is_ok());
    }
}
