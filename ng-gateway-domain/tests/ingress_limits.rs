use ng_gateway_domain::settings::{Collector, Southward};
use serde_json::Error as JsonError;

#[test]
fn reject_invalid_ingress_limits() -> Result<(), JsonError> {
    for value in [
        serde_json::json!({"ingress_max_sample_bytes": 0}),
        serde_json::json!({"ingress_max_sample_bytes": 2000, "ingress_max_channel_bytes": 1000}),
        serde_json::json!({"ingress_max_channel_bytes": 400000000, "ingress_max_state_bytes": 1000}),
        serde_json::json!({"ingress_retry_interval_ms": 0}),
    ] {
        let settings: Southward = serde_json::from_value(value)?;
        assert!(settings.validate_ingress_limits().is_err());
    }
    assert!(Southward::default().validate_ingress_limits().is_ok());
    Ok(())
}

#[test]
fn obsolete_lossy_queue_and_value_eviction_settings_are_rejected() {
    assert!(serde_json::from_value::<Southward>(serde_json::json!({
        "device_change_cache_ttl_ms": 1000,
    }))
    .is_err());
    assert!(serde_json::from_value::<Collector>(serde_json::json!({
        "outbound_queue_capacity": 1000,
    }))
    .is_err());
}
