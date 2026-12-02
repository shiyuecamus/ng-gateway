//! Confirm the driver codec preserves exact shared Int128 values.
use ng_gateway_models::value::{data_type::DataType, NGValue};
use ng_gateway_sdk::{error::DriverError, southward::codec::ValueCodec, transform::Transform};

#[test]
fn int128_identity_is_exact_and_transforms_are_rejected() -> Result<(), DriverError> {
    let value = NGValue::Int128(i128::MAX);
    assert_eq!(
        ValueCodec::wire_to_logical_value(
            &value,
            DataType::Int128,
            DataType::Int128,
            &Transform::default()
        )?,
        value
    );
    assert_eq!(
        ValueCodec::coerce_u64_to_value(u64::MAX, DataType::Int128, &Transform::default()),
        Some(NGValue::Int128(i128::from(u64::MAX)))
    );
    let transform = Transform {
        transform_scale: Some(2.0),
        ..Transform::default()
    };
    assert!(ValueCodec::wire_to_logical_value(
        &value,
        DataType::Int128,
        DataType::Int128,
        &transform
    )
    .is_err());
    assert!(ValueCodec::logical_to_wire_value(
        &value,
        DataType::Int128,
        DataType::Float64,
        &Transform::default()
    )
    .is_err());
    assert!(
        ValueCodec::coerce_f64_to_value(1.0, DataType::Int128, &Transform::default()).is_none()
    );
    Ok(())
}
