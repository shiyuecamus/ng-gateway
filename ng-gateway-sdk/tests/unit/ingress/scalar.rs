//! Original scalar conversion and actual new payload ownership only.
use super::*;
use std::{error::Error as StdError, io::ErrorKind as StdErrorKind};

type TestResult = Result<(), Box<dyn StdError + Send + Sync>>;

#[test]
fn received_scalars_match_native_values_and_release_actual_variable_storage() -> TestResult {
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let initial = original.used_bytes();
    for (kind, input) in [
        (DataType::String, serde_json::json!("界\0".repeat(4096))),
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
