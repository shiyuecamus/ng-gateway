//! Confirm the driver codec preserves exact shared Int128 values.
use ng_gateway_models::value::{data_type::DataType, NGValue};
use ng_gateway_sdk::{error::DriverError, southward::codec::ValueCodec, transform::Transform};

#[test]
fn wide_numeric_endpoints_never_saturate_or_silently_lose_control_bits() -> Result<(), DriverError>
{
    let identity = Transform::default();
    for (input, target) in [
        (
            NGValue::Float64(9_223_372_036_854_775_808.0),
            DataType::Int64,
        ),
        (
            NGValue::Float64(18_446_744_073_709_551_616.0),
            DataType::UInt64,
        ),
        (
            NGValue::Float32(9_223_372_036_854_775_808.0),
            DataType::Int64,
        ),
        (
            NGValue::Float32(18_446_744_073_709_551_616.0),
            DataType::UInt64,
        ),
        (NGValue::UInt64(9_007_199_254_740_993), DataType::Float64),
        (NGValue::Int64(-9_007_199_254_740_993), DataType::Float64),
        (NGValue::UInt32(16_777_217), DataType::Float32),
        (NGValue::Int64(i64::MAX), DataType::Float64),
        (NGValue::UInt64(u64::MAX), DataType::Float64),
        (NGValue::Float64(1.000_000_000_000_000_2), DataType::Float32),
    ] {
        assert!(
            ValueCodec::logical_to_wire_value(&input, input.data_type(), target, &identity)
                .is_err(),
            "control {input:?} cannot be represented by {target:?}"
        );
        assert!(
            ValueCodec::wire_to_logical_value(&input, input.data_type(), target, &identity)
                .is_err(),
            "identity acquisition {input:?} cannot be represented by {target:?}"
        );
    }
    for (input, expected) in [
        (
            NGValue::Float64(-9_223_372_036_854_775_808.0),
            NGValue::Int64(i64::MIN),
        ),
        (
            NGValue::Float64(9_223_372_036_854_774_784.0),
            NGValue::Int64(9_223_372_036_854_774_784),
        ),
        (
            NGValue::Float64(18_446_744_073_709_549_568.0),
            NGValue::UInt64(18_446_744_073_709_549_568),
        ),
        (
            NGValue::UInt64(9_007_199_254_740_994),
            NGValue::Float64(9_007_199_254_740_994.0),
        ),
        (
            NGValue::UInt64(1 << 63),
            NGValue::Float32(9_223_372_036_854_775_808.0),
        ),
    ] {
        assert_eq!(
            ValueCodec::logical_to_wire_value(
                &input,
                input.data_type(),
                expected.data_type(),
                &identity
            )?,
            expected
        );
        assert_eq!(
            ValueCodec::wire_to_logical_value(
                &input,
                input.data_type(),
                expected.data_type(),
                &identity
            )?,
            expected
        );
    }
    Ok(())
}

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
        ValueCodec::project_scalar(
            &NGValue::UInt64(u64::MAX),
            DataType::Int128,
            &Transform::default()
        ),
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
    assert!(ValueCodec::project_scalar(
        &NGValue::Float64(1.0),
        DataType::Int128,
        &Transform::default()
    )
    .is_none());
    Ok(())
}

#[test]
fn integer_calibration_preserves_fractional_coefficients_and_high_bits() -> Result<(), DriverError>
{
    let transform = Transform {
        transform_data_type: Some(DataType::UInt64),
        transform_scale: Some(0.5),
        transform_offset: Some(0.5),
        transform_negate: false,
    };
    let raw = NGValue::UInt64(u64::MAX);
    let expected = NGValue::UInt64(1 << 63);
    assert_eq!(
        ValueCodec::logical_to_wire_value(
            &expected,
            DataType::UInt64,
            DataType::UInt64,
            &transform
        )?,
        raw
    );
    assert_eq!(
        ValueCodec::wire_to_logical_value(&raw, DataType::UInt64, DataType::UInt64, &transform)?,
        expected
    );
    assert!(ValueCodec::wire_to_logical_value(
        &NGValue::UInt64(u64::MAX - 1),
        DataType::UInt64,
        DataType::UInt64,
        &transform
    )
    .is_err());
    let scale = Transform {
        transform_scale: Some(0.1),
        ..Default::default()
    };
    assert_eq!(
        ValueCodec::wire_to_logical_value(
            &NGValue::Int32(30),
            DataType::Int32,
            DataType::Int32,
            &scale
        )?,
        NGValue::Int32(3)
    );
    assert_eq!(
        ValueCodec::logical_to_wire_value(
            &NGValue::Int32(3),
            DataType::Int32,
            DataType::Int32,
            &scale
        )?,
        NGValue::Int32(30)
    );
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(ValueCodec::logical_to_wire_value(
            &NGValue::Float64(value),
            DataType::Float64,
            DataType::Float64,
            &Transform::default()
        )
        .is_err());
    }
    Ok(())
}
