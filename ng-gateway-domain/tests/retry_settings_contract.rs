use config::{Config, File, FileFormat};
use ng_gateway_domain::{
    domain::{app::AppPolicies, system_settings::PatchCollectorSettingsRequest},
    error::PolicyError,
    settings::Collector,
};
use ng_gateway_sdk::{
    northward::model::QueuePolicy,
    retry::{RetryController, RetryDecision, RetryPolicy},
};
use serde_json::json;
use std::{error::Error, time::Duration};
use validator::Validate;

fn collector() -> Result<Collector, Box<dyn Error>> {
    Ok(Config::builder()
        .add_source(File::from_str(
            "[retry_policy]\nmax_attempts=3\ninitial_interval_ms=7\nmax_interval_ms=30\nrandomization_factor=0.0\nmax_elapsed_time_ms=5000\n",
            FileFormat::Toml,
        ))
        .build()?
        .try_deserialize()?)
}

#[test]
fn snake_case_configuration_and_canonical_sdk_json_reach_the_same_checked_owner(
) -> Result<(), Box<dyn Error>> {
    let configured = collector()?.retry_policy();
    let mut retry = RetryController::try_from(&configured)?;
    assert_eq!(
        retry.on_failure(),
        RetryDecision::RetryAfter(Duration::from_millis(7))
    );
    let wire = serde_json::to_value(configured)?;
    assert_eq!(wire["initialIntervalMs"], 7);
    assert!(wire.get("initial_interval_ms").is_none());
    let decoded: RetryPolicy = serde_json::from_value(wire)?;
    assert_eq!(decoded, configured);
    assert!(serde_json::from_value::<RetryPolicy>(json!({"initial_interval_ms": 7})).is_err());
    Ok(())
}

#[test]
fn explicit_null_clears_retry_limits_and_zero_selects_no_retries() -> Result<(), Box<dyn Error>> {
    let settings = collector()?;
    let clear: PatchCollectorSettingsRequest = serde_json::from_value(json!({
        "retryPolicy": {"maxAttempts": null, "maxElapsedTimeMs": null}
    }))?;
    clear.validate()?;
    assert_eq!(settings.apply_runtime_patch(&clear)?.len(), 2);
    assert_eq!(settings.retry_policy().max_attempts, None);
    assert_eq!(settings.retry_policy().max_elapsed_time_ms, None);
    let disable: PatchCollectorSettingsRequest = serde_json::from_value(json!({
        "retryPolicy": {"maxAttempts": 0}
    }))?;
    disable.validate()?;
    settings.apply_runtime_patch(&disable)?;
    let mut retry = RetryController::try_from(&settings.retry_policy())?;
    assert_eq!(retry.on_failure(), RetryDecision::Exhausted);
    Ok(())
}

#[test]
fn invalid_partial_retry_edits_cannot_apply_other_collector_fields() -> Result<(), Box<dyn Error>> {
    let settings = collector()?;
    let before_timeout = settings.collection_timeout_ms();
    let before_policy = settings.retry_policy();
    for max in [6, u64::MAX] {
        let edit: PatchCollectorSettingsRequest = serde_json::from_value(json!({
            "collectionTimeoutMs": 1234,
            "retryPolicy": {"maxIntervalMs": max}
        }))?;
        assert!(settings.apply_runtime_patch(&edit).is_err());
        assert_eq!(settings.collection_timeout_ms(), before_timeout);
        assert_eq!(settings.retry_policy(), before_policy);
    }
    Ok(())
}

#[test]
fn app_policy_precedence() -> Result<(), Box<dyn Error>> {
    let retry = json!({"initialIntervalMs": 0});
    let invalid_queue = QueuePolicy {
        latest_capacity: 0,
        ..QueuePolicy::default()
    };
    let queue = serde_json::to_value(invalid_queue)?;
    let mut malformed = queue.clone();
    malformed["latestCapacity"] = json!("bad-queue");
    let result = AppPolicies::decode(&retry, &malformed);
    assert!(matches!(result, Err(PolicyError::Json(cause))
        if cause.is_data() && cause.to_string().contains("bad-queue")));

    let expected = serde_json::from_value::<RetryPolicy>(retry.clone())?
        .validate()
        .expect_err("the retry fixture must fail validation");
    assert!(
        matches!(AppPolicies::decode(&retry, &queue), Err(PolicyError::Invalid(message))
        if message == expected.to_string())
    );
    let expected = invalid_queue
        .validate()
        .expect_err("the queue fixture must fail validation");
    assert!(
        matches!(AppPolicies::decode(&json!({}), &queue), Err(PolicyError::Invalid(message))
        if message == expected.to_string())
    );
    Ok(())
}
