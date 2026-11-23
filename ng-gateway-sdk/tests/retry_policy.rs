use ng_gateway_sdk::retry::{RetryController, RetryDecision, RetryPolicy};
use std::{error::Error, time::Duration};

#[test]
fn first_retry_uses_the_configured_initial_interval() -> Result<(), Box<dyn Error>> {
    for initial in [1, 1_000, 7_000] {
        let policy = RetryPolicy {
            initial_interval_ms: initial,
            max_interval_ms: 7_000,
            randomization_factor: 0.0,
            multiplier: 2.0,
            max_attempts: Some(2),
            max_elapsed_time_ms: None,
        };
        let mut retry = RetryController::try_from(&policy)?;
        assert_eq!(
            retry.on_failure(),
            RetryDecision::RetryAfter(Duration::from_millis(initial)),
            "the first failure must use the same policy as later failures"
        );
    }
    Ok(())
}

#[test]
fn elapsed_budget_refusal_is_visible_in_the_budget_snapshot() -> Result<(), Box<dyn Error>> {
    let policy = RetryPolicy {
        max_attempts: None,
        max_elapsed_time_ms: Some(0),
        ..RetryPolicy::default()
    };
    let mut retry = RetryController::try_from(&policy)?;
    assert_eq!(retry.on_failure(), RetryDecision::Exhausted);
    assert!(retry.budget_snapshot().exhausted);
    Ok(())
}

#[test]
fn retry_slots_reset_only_after_explicit_recovery() -> Result<(), Box<dyn Error>> {
    let policy = RetryPolicy {
        max_attempts: Some(2),
        initial_interval_ms: 4,
        max_interval_ms: 7,
        randomization_factor: 0.0,
        ..RetryPolicy::default()
    };
    let mut retry = RetryController::try_from(&policy)?;
    assert_eq!(
        retry.on_failure(),
        RetryDecision::RetryAfter(Duration::from_millis(4))
    );
    assert_eq!(
        retry.on_failure(),
        RetryDecision::RetryAfter(Duration::from_millis(7))
    );
    assert_eq!(retry.on_failure(), RetryDecision::Exhausted);
    assert_eq!(retry.retries_used(), 2);
    assert!(retry.budget_snapshot().exhausted);
    retry.reset();
    assert_eq!(
        retry.on_failure(),
        RetryDecision::RetryAfter(Duration::from_millis(4))
    );
    assert_eq!(retry.retries_used(), 1);
    Ok(())
}

#[test]
fn a_wait_that_cannot_fit_elapsed_credit_never_consumes_a_retry_slot() -> Result<(), Box<dyn Error>>
{
    let policy = RetryPolicy {
        max_attempts: Some(3),
        max_elapsed_time_ms: Some(1),
        randomization_factor: 0.0,
        ..RetryPolicy::default()
    };
    let mut retry = RetryController::try_from(&policy)?;
    assert_eq!(retry.on_failure(), RetryDecision::Exhausted);
    assert_eq!(retry.retries_used(), 0);
    assert!(retry.budget_snapshot().exhausted);
    Ok(())
}

#[test]
fn randomized_waits_respect_the_complete_delay_cap() -> Result<(), Box<dyn Error>> {
    let policy = RetryPolicy {
        max_attempts: None,
        initial_interval_ms: 1_000,
        max_interval_ms: 1_000,
        randomization_factor: 0.2,
        ..RetryPolicy::default()
    };
    let mut retry = RetryController::try_from(&policy)?;
    for _ in 0..256 {
        let RetryDecision::RetryAfter(delay) = retry.on_failure() else {
            return Err("an unlimited valid policy was exhausted".into());
        };
        assert!(delay >= Duration::from_millis(800));
        assert!(delay <= Duration::from_millis(1_000));
    }
    Ok(())
}

#[test]
fn invalid_numeric_policies_are_refused_without_normalization() {
    let mut invalid = Vec::new();
    for jitter in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
        invalid.push(RetryPolicy {
            randomization_factor: jitter,
            ..RetryPolicy::default()
        });
    }
    for multiplier in [0.5, f64::NAN, f64::INFINITY] {
        invalid.push(RetryPolicy {
            multiplier,
            ..RetryPolicy::default()
        });
    }
    invalid.push(RetryPolicy {
        initial_interval_ms: 0,
        ..RetryPolicy::default()
    });
    invalid.push(RetryPolicy {
        max_interval_ms: 1,
        ..RetryPolicy::default()
    });
    for policy in invalid {
        assert!(matches!(
            RetryController::try_from(&policy),
            Err(ng_gateway_sdk::error::DriverError::ConfigurationError(_))
        ));
    }
}
