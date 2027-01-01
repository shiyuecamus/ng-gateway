//! Original scalar conversion and actual new payload ownership only.
use super::*;
use crate::{southward::codec::ValueCodec, transform::Transform};
use ng_gateway_models::value::range::TypedRange;
use serde_json::Value;
use std::{error::Error as StdError, io::ErrorKind as StdErrorKind};

type TestResult = Result<(), Box<dyn StdError + Send + Sync>>;

#[test]
fn received_scalars_match_native_values_and_release_actual_variable_storage() -> TestResult {
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let initial = original.used_bytes();
    for (kind, input) in [
        (DataType::String, serde_json::json!("界\0".repeat(4096))),
        (DataType::Binary, serde_json::json!("00ff0100")),
        (DataType::Binary, serde_json::json!("abcd")),
        (DataType::Binary, serde_json::json!("")),
        (DataType::Binary, serde_json::json!("0x00ff0100")),
        (DataType::Binary, serde_json::json!("  AAEC/w==  ")),
        (DataType::Binary, serde_json::json!("0x0")),
        (DataType::Binary, serde_json::json!("not-base64?")),
        (DataType::Binary, serde_json::json!("0x")),
        (DataType::Float32, serde_json::json!(0.1)),
        (DataType::UInt64, serde_json::json!(u64::MAX.to_string())),
        (DataType::Int128, serde_json::json!(i128::MIN.to_string())),
        (DataType::Boolean, serde_json::json!(7)),
    ] {
        let expected = NGValue::try_from_json_scalar(kind, &input);
        let actual = JsonScalar::new(kind, &input).receive(&original)?;
        match (expected, actual) {
            (Some(expected), Some(actual)) => {
                assert_eq!(*actual, expected);
                drop(actual);
            }
            (None, None) => {}
            _ => return Err("received scalar changed native conversion".into()),
        }
        assert_eq!(original.used_bytes(), initial);
    }
    Ok(())
}

#[test]
fn scalar_refusal_recovers_and_into_receiver_never_accepts_equal_but_foreign_budget() -> TestResult
{
    let original = ByteBudget::try_new(1024 * 1024)?;
    let initial = original.used_bytes();
    let input = serde_json::json!("z".repeat(32768));
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("pressure")?;
    assert!(JsonScalar::new(DataType::String, &input)
        .receive(&original)
        .is_err());
    drop(pressure);
    let value = JsonScalar::new(DataType::String, &input)
        .receive(&original)?
        .ok_or("native string")?;
    assert!(original.used_bytes() >= initial + 32768);
    drop(value);
    assert_eq!(original.used_bytes(), initial);
    let foreign = ByteBudget::try_new(original.limit())?;
    let mut output = ByteLease::new(foreign.clone());
    assert_eq!(
        JsonScalar::new(DataType::String, &input)
            .receive_into(&original, &mut output)
            .err()
            .ok_or("foreign accepted")?
            .kind(),
        StdErrorKind::InvalidInput
    );
    assert_eq!(original.used_bytes(), initial);
    assert_eq!(output.bytes(), 0);
    Ok(())
}

fn decimal_to_wire(token: &str, kind: DataType) -> Option<NGValue> {
    let json: Value = serde_json::from_str(token).ok()?;
    let value = JsonScalar::new(kind, &json)
        .receive_with(|_| Ok(()), |_, _| true)
        .ok()??;
    TypedRange::new(kind, None, None).ok()?.check(&value).ok()?;
    ValueCodec::logical_to_wire_value(&value, kind, kind, &Transform::default()).ok()
}

#[test]
fn original_decimal_token_must_survive_typed_control_projection() {
    let mut accepted = Vec::new();
    for (kind, tokens) in [
        (
            DataType::Float32,
            &[
                "16777217",
                "16777217.0",
                "1.6777217e7",
                "-16777217.0",
                "1e-50",
                "-1e-50",
                "3.4028236e38",
                "1e400",
                "0.10000000001",
            ][..],
        ),
        (
            DataType::Float64,
            &[
                "9007199254740993",
                "9007199254740993.0",
                "9.007199254740993e15",
                "-9007199254740993.0",
                "1e-500",
                "-1e-500",
                "1.7976931348623159e308",
                "1e400",
                "0.10000000000000000000001",
            ][..],
        ),
    ] {
        for token in tokens {
            if let Some(value) = decimal_to_wire(token, kind) {
                accepted.push((*token, value));
            }
        }
    }
    for token in ["16777216", "16777216.0", "1.6777216e7"] {
        assert_eq!(
            decimal_to_wire(token, DataType::Float32),
            Some(NGValue::Float32(16_777_216.0))
        );
    }
    assert_eq!(
        decimal_to_wire("0.5", DataType::Float32),
        Some(NGValue::Float32(0.5))
    );
    assert_eq!(
        decimal_to_wire("0.1", DataType::Float32),
        Some(NGValue::Float32(0.1))
    );
    assert_eq!(
        decimal_to_wire("1.2500e-1", DataType::Float64),
        Some(NGValue::Float64(0.125))
    );
    assert_eq!(
        decimal_to_wire("9007199254740992.0", DataType::Float64),
        Some(NGValue::Float64(9_007_199_254_740_992.0))
    );
    for token in ["0", "-0", "0.0", "-0.00", "-0e42"] {
        let Some(NGValue::Float32(value)) = decimal_to_wire(token, DataType::Float32) else {
            panic!("valid zero {token} refused")
        };
        assert_eq!(
            value.to_bits(),
            if token.starts_with('-') {
                (-0.0_f32).to_bits()
            } else {
                0
            }
        );
        let Some(NGValue::Float64(value)) = decimal_to_wire(token, DataType::Float64) else {
            panic!("valid zero {token} refused")
        };
        assert_eq!(
            value.to_bits(),
            if token.starts_with('-') {
                (-0.0_f64).to_bits()
            } else {
                0
            }
        );
    }
    assert!(
        accepted.is_empty(),
        "lossy decimal controls reached wire conversion: {accepted:?}"
    );
}
