use crate::{
    error::{DriverError, DriverResult},
    supervision::state::RetryBudgetSnapshot,
};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Unified retry policy configuration with exponential backoff and max attempts.
///
/// This struct combines backoff parameters with attempt limits to provide
/// a comprehensive retry strategy for both drivers and northward plugins.
///
/// # Design Philosophy
/// - Unified: Single config type for all retry scenarios (drivers, northward, etc.)
/// - Flexible: Supports both time-based (max_elapsed_time) and count-based (max_attempts) limits
/// - Safe defaults: Reasonable values that work for most use cases
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RetryPolicy {
    /// Maximum number of retry attempts.
    ///
    /// Semantics (MUST be consistent across southward/northward):
    /// - `Some(0)`: no retries (fail immediately after the first failure)
    /// - `Some(n)`: retry at most `n` times
    /// - `None`: unlimited retries (use with caution)
    #[serde(default = "RetryPolicy::default_max_attempts")]
    pub max_attempts: Option<u32>,

    /// Initial retry interval in milliseconds
    #[serde(default = "RetryPolicy::default_initial_interval_ms")]
    pub initial_interval_ms: u64,

    /// Maximum retry interval cap in milliseconds
    #[serde(default = "RetryPolicy::default_max_interval_ms")]
    pub max_interval_ms: u64,

    /// Randomization factor in range [0.0, 1.0]. Example: 0.2 means ±20% jitter
    #[serde(default = "RetryPolicy::default_randomization_factor")]
    pub randomization_factor: f64,

    /// Multiplicative factor for each retry step. Typically 2.0 for exponential backoff
    #[serde(default = "RetryPolicy::default_multiplier")]
    pub multiplier: f64,

    /// Optional maximum total elapsed time in milliseconds (None = no time limit)
    ///
    /// Note: If both max_attempts and max_elapsed_time are set, whichever is reached first stops retries
    #[serde(default = "RetryPolicy::default_max_elapsed_time_ms")]
    pub max_elapsed_time_ms: Option<u64>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: Self::default_max_attempts(),
            initial_interval_ms: Self::default_initial_interval_ms(),
            max_interval_ms: Self::default_max_interval_ms(),
            randomization_factor: Self::default_randomization_factor(),
            multiplier: Self::default_multiplier(),
            max_elapsed_time_ms: Self::default_max_elapsed_time_ms(),
        }
    }
}

impl RetryPolicy {
    /// Reject invalid timing parameters before starting a retry owner.
    pub fn validate(&self) -> DriverResult<()> {
        if self.initial_interval_ms == 0 || self.max_interval_ms < self.initial_interval_ms {
            return Err(DriverError::ConfigurationError(
                "Retry intervals must be positive and ordered".into(),
            ));
        }
        if !self.randomization_factor.is_finite()
            || !(0.0..=1.0).contains(&self.randomization_factor)
            || !self.multiplier.is_finite()
            || self.multiplier < 1.0
        {
            return Err(DriverError::ConfigurationError(
                "Retry jitter must be finite within [0, 1] and multiplier finite and at least 1"
                    .into(),
            ));
        }
        if Instant::now()
            .checked_add(Duration::from_millis(self.max_interval_ms))
            .is_none()
        {
            return Err(DriverError::ConfigurationError(
                "Maximum retry interval exceeds the monotonic timer range".into(),
            ));
        }
        Ok(())
    }

    fn default_max_attempts() -> Option<u32> {
        None // Default to unlimited retries (explicit budgets are opt-in)
    }

    fn default_initial_interval_ms() -> u64 {
        1_000 // 1 second
    }

    fn default_max_interval_ms() -> u64 {
        30_000 // 30 seconds
    }

    fn default_randomization_factor() -> f64 {
        0.2 // ±20% jitter
    }

    fn default_multiplier() -> f64 {
        2.0 // Exponential backoff
    }

    fn default_max_elapsed_time_ms() -> Option<u64> {
        None // No time limit by default
    }

    /// Create a retry policy with no retries (fail immediately)
    pub fn no_retry() -> Self {
        Self {
            max_attempts: Some(0),
            ..Default::default()
        }
    }

    /// Create a retry policy with unlimited attempts (use with caution!)
    pub fn unlimited() -> Self {
        Self {
            max_attempts: None,
            max_elapsed_time_ms: None,
            ..Default::default()
        }
    }

    /// Create a retry policy with specific max attempts
    pub fn with_max_attempts(max_attempts: u32) -> Self {
        Self {
            max_attempts: Some(max_attempts),
            ..Default::default()
        }
    }
}

/// One checked retry owner for connection, read or consumer recovery.
/// Count and monotonic elapsed budgets apply before scheduling each delay.
#[derive(Debug)]
pub struct RetryController {
    policy: RetryPolicy,
    interval: Duration,
    started: Instant,
    retries_used: u32,
    exhausted: bool,
}

/// The next admitted retry, or a terminal exhausted budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    RetryAfter(Duration),
    Exhausted,
}

impl TryFrom<&RetryPolicy> for RetryController {
    type Error = DriverError;

    fn try_from(policy: &RetryPolicy) -> DriverResult<Self> {
        policy.validate()?;
        Ok(Self {
            policy: *policy,
            interval: Duration::from_millis(policy.initial_interval_ms),
            started: Instant::now(),
            retries_used: 0,
            exhausted: false,
        })
    }
}

impl RetryController {
    /// Reset consecutive-failure credit after an actual healthy connection.
    pub fn reset(&mut self) {
        self.interval = Duration::from_millis(self.policy.initial_interval_ms);
        self.started = Instant::now();
        self.retries_used = 0;
        self.exhausted = false;
    }

    /// Admit one wait without exceeding the count, elapsed or complete delay cap.
    pub fn on_failure(&mut self) -> RetryDecision {
        if self.budget_snapshot().exhausted {
            self.exhausted = true;
            return RetryDecision::Exhausted;
        }
        let maximum = Duration::from_millis(self.policy.max_interval_ms);
        let delay = if self.policy.randomization_factor == 0.0 {
            self.interval
        } else {
            let jitter = self.policy.randomization_factor;
            let factor = rand::random_range((1.0 - jitter)..=(1.0 + jitter));
            let seconds = (self.interval.as_secs_f64() * factor).min(maximum.as_secs_f64());
            match Duration::try_from_secs_f64(seconds) {
                Ok(value) => value.min(maximum),
                Err(_) => {
                    self.exhausted = true;
                    return RetryDecision::Exhausted;
                }
            }
        };
        let now = Instant::now();
        if now.checked_add(delay).is_none()
            || self.policy.max_elapsed_time_ms.is_some_and(|limit| {
                now.saturating_duration_since(self.started)
                    .checked_add(delay)
                    .is_none_or(|elapsed| elapsed > Duration::from_millis(limit))
            })
        {
            self.exhausted = true;
            return RetryDecision::Exhausted;
        }
        let seconds =
            (self.interval.as_secs_f64() * self.policy.multiplier).min(maximum.as_secs_f64());
        let next = match Duration::try_from_secs_f64(seconds) {
            Ok(value) => value.min(maximum),
            Err(_) => {
                self.exhausted = true;
                return RetryDecision::Exhausted;
            }
        };
        self.interval = next;
        self.retries_used = self.retries_used.saturating_add(1);
        RetryDecision::RetryAfter(delay)
    }

    /// Consumed retry slots since reset; observability saturates for unlimited policies.
    pub fn retries_used(&self) -> u32 {
        self.retries_used
    }

    /// Report terminal refusal, count exhaustion and the live monotonic time budget.
    pub fn budget_snapshot(&self) -> RetryBudgetSnapshot {
        let remaining_hint = self
            .policy
            .max_attempts
            .map(|limit| limit.saturating_sub(self.retries_used));
        let elapsed = self
            .policy
            .max_elapsed_time_ms
            .is_some_and(|limit| self.started.elapsed() >= Duration::from_millis(limit));
        RetryBudgetSnapshot {
            exhausted: self.exhausted || remaining_hint == Some(0) || elapsed,
            remaining_hint,
        }
    }
}
