use ng_gateway_sdk::{error::NorthwardError, northward::model::QueuePolicy};
use serde::de::Error as DeserializeError;
use serde_json::{Error as JsonError, Value};
use std::error::Error as StdError;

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
fn obsolete_wire_policies_are_rejected() -> Result<(), JsonError> {
    let mut value = serde_json::to_value(QueuePolicy::default())?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| <JsonError as DeserializeError>::custom("policy must be an object"))?;
    object.remove("latestMaxBytes");
    assert!(serde_json::from_value::<QueuePolicy>(value).is_err());
    Ok(())
}

/// Existing stored policy fields keep their ordinary limits while gaining explicit reply reserves.
#[test]
fn reply_defaults_extend_stored_policy_without_reducing_ordinary_delivery_capacity(
) -> Result<(), Box<dyn StdError>> {
    let original = QueuePolicy::default();
    let mut value = serde_json::to_value(original)?;
    let object = value.as_object_mut().ok_or("expected policy object")?;
    for key in ["replyCapacity", "replyMaxBytes", "replyMaxInFlight"] {
        object.remove(key);
    }
    let decoded: QueuePolicy = serde_json::from_value(value)?;
    decoded.validate()?;
    assert_eq!(
        decoded.delivery_max_in_flight,
        original.delivery_max_in_flight
    );
    assert_eq!(decoded.latest_max_bytes, original.latest_max_bytes);
    assert_eq!(decoded.reply_capacity, original.reply_capacity);
    assert_eq!(
        serde_json::from_value::<QueuePolicy>(serde_json::to_value(decoded)?)?,
        decoded
    );
    Ok(())
}

/// Invalid independent windows/count/bytes refuse before actor/channel construction.
#[test]
fn reply_count_and_encoding_headroom_are_validated_independently() {
    for policy in [
        QueuePolicy {
            reply_capacity: 0,
            ..QueuePolicy::default()
        },
        QueuePolicy {
            reply_max_in_flight: 0,
            ..QueuePolicy::default()
        },
        QueuePolicy {
            reply_capacity: 1,
            reply_max_in_flight: 2,
            ..QueuePolicy::default()
        },
        QueuePolicy {
            reply_max_bytes: 0,
            ..QueuePolicy::default()
        },
        QueuePolicy {
            reply_max_bytes: 1024 * 1024 * 1024 + 1,
            ..QueuePolicy::default()
        },
        QueuePolicy {
            reply_max_bytes: 2 * 256 * 1024 * 16,
            ..QueuePolicy::default()
        },
    ] {
        assert!(matches!(
            policy.validate(),
            Err(NorthwardError::ConfigurationError { .. })
        ));
    }
}

/// Omitted reply settings inherit actual ordinary budgets, keeping previously valid large policies valid.
#[test]
fn omitted_reply_limits_follow_custom_ordinary_policy_and_preserve_native_sequence_input(
) -> Result<(), Box<dyn StdError>> {
    let mut value = serde_json::to_value(QueuePolicy::default())?;
    let object = value.as_object_mut().ok_or("policy object")?;
    for key in ["replyCapacity", "replyMaxBytes", "replyMaxInFlight"] {
        object.remove(key);
    }
    object.insert(
        "latestMaxBytes".into(),
        serde_json::json!(1024 * 1024 * 1024u64),
    );
    object.insert("deliveryMaxInFlight".into(), serde_json::json!(2));
    object.insert(
        "deliveryMaxPayloadBytes".into(),
        serde_json::json!(128 * 1024 * 1024u64),
    );
    let policy: QueuePolicy = serde_json::from_value(value)?;
    policy.validate()?;
    assert_eq!(policy.reply_max_bytes, policy.latest_max_bytes);
    assert_eq!(policy.reply_max_in_flight, 2);
    let native_sequence = serde_json::json!([
        1000, 0, 1000, true, 1000, 300000, 10000, 33554432, 16, 262144, 30000, 1000
    ]);
    let policy: QueuePolicy = serde_json::from_value(native_sequence)?;
    policy.validate()?;
    assert_eq!(policy.reply_max_bytes, policy.latest_max_bytes);
    Ok(())
}

/// Explicit null values cannot silently disable or inherit a supplied reply limit.
#[test]
fn explicit_null_reply_settings_preserve_native_numeric_type_errors(
) -> Result<(), Box<dyn StdError>> {
    for field in ["replyCapacity", "replyMaxBytes", "replyMaxInFlight"] {
        let mut value = serde_json::to_value(QueuePolicy::default())?;
        value[field] = Value::Null;
        assert!(serde_json::from_value::<QueuePolicy>(value).is_err());
    }
    Ok(())
}

/// Internal field decoding must retain the public native type name and receiver diagnostic bound.
#[test]
fn native_policy_errors_keep_public_type_name_and_sequence_length() -> Result<(), Box<dyn StdError>>
{
    let wrong = serde_json::from_value::<QueuePolicy>(serde_json::json!(false))
        .err()
        .ok_or("expected native type error")?
        .to_string();
    assert_eq!(
        wrong,
        "invalid type: boolean `false`, expected struct QueuePolicy"
    );
    let short = serde_json::from_value::<QueuePolicy>(serde_json::json!([]))
        .err()
        .ok_or("expected native sequence error")?
        .to_string();
    assert_eq!(
        short,
        "invalid length 6, expected struct QueuePolicy with 15 elements"
    );
    Ok(())
}
