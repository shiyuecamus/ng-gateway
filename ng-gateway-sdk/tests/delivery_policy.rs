use ng_gateway_sdk::{error::NorthwardError, northward::model::QueuePolicy};

#[test]
fn delivery_reserves_a_control_slot_and_bounded_bytes() {
    let mut policy = QueuePolicy::default();
    assert!(policy.validate().is_ok());
    policy.delivery_max_in_flight = 1;
    assert!(matches!(
        policy.validate(),
        Err(NorthwardError::ConfigurationError { .. })
    ));
    policy.delivery_max_in_flight = 16;
    policy.delivery_max_payload_bytes = u64::MAX;
    assert!(matches!(
        policy.validate(),
        Err(NorthwardError::ConfigurationError { .. })
    ));
}

#[test]
fn obsolete_wire_policies_are_rejected() -> Result<(), serde_json::Error> {
    let mut value = serde_json::to_value(QueuePolicy::default())?;
    let object = value.as_object_mut().ok_or_else(|| {
        <serde_json::Error as serde::de::Error>::custom("policy must be an object")
    })?;
    object.remove("latestMaxBytes");
    assert!(serde_json::from_value::<QueuePolicy>(value).is_err());
    Ok(())
}
