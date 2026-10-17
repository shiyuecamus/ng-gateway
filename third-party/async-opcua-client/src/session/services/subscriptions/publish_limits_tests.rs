//! Publish demand must remain finite even below millisecond resolution.

use super::PublishLimits;
use std::time::Duration;

#[test]
fn fractional_interval_has_a_finite_publish_pipeline() {
    let mut limits = PublishLimits::new(PublishLimits::DEFAULT_MAX_PENDING_REQUESTS);
    limits.update_subscriptions(1, Duration::from_micros(100));
    limits.update_message_roundtrip(Duration::from_millis(10));
    assert!(
        limits.max_publish_requests <= 16,
        "sub-millisecond interval expanded the native Publish pipeline to {}",
        limits.max_publish_requests
    );
    assert!(limits.min_publish_requests > 0);
}

#[test]
fn subscription_demand_cannot_overflow_or_exceed_the_configured_pipeline() {
    let mut limits = PublishLimits::new(PublishLimits::DEFAULT_MAX_PENDING_REQUESTS);
    limits.update_subscriptions(usize::MAX, Duration::from_millis(1));
    assert!(limits.min_publish_requests <= 16);
    assert!(limits.max_publish_requests <= 16);
}

#[test]
fn sub_millisecond_demand_uses_exact_integer_time_before_the_local_ceiling(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut limits =
        PublishLimits::new(std::num::NonZeroUsize::new(1024).ok_or("nonzero test capacity")?);
    limits.update_subscriptions(1, Duration::from_micros(100));
    limits.update_message_roundtrip(Duration::from_millis(10));
    assert_eq!(limits.min_publish_requests, 2);
    assert_eq!(limits.max_publish_requests, 200);
    limits.update_subscriptions(1, Duration::ZERO);
    assert_eq!(limits.max_publish_requests, 2);
    limits.update_subscriptions(0, Duration::ZERO);
    assert_eq!(limits.max_publish_requests, 0);
    Ok(())
}
