//! Native JSON and temporary aggregate ownership only; no database or control execution.

use super::*;
use std::error::Error;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

/// The native decoder supplies every value and diagnostic; the aggregate is only a receiver.
#[test]
fn aggregate_json_preserves_native_values_errors_and_existing_backing() -> TestResult {
    let cases = [
        "null",
        "true",
        "18446744073709551615",
        "-9223372036854775808",
        "1e300",
        r#"{"same":1,"same":2,"text":"\u754c\\\"\u007f","array":[{},[],false]}"#,
        " \n [1,]",
        r#"{"value":"\uD800"}"#,
        "1e9999",
        "{\"value\":[true,",
        "{} trailing",
    ];
    for text in cases {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let mut output = ByteLease::new(original.clone());
        assert!(output.grow("retained prefix".len()));
        let prefix = "retained prefix".to_owned();
        let before = output.bytes();
        let expected = serde_json::from_str::<Value>(text);
        let actual = parse_into(&receiving, text, &mut output);
        match (expected, actual) {
            (Ok(expected), Ok(actual)) => {
                assert_eq!(actual, expected);
                assert!(output.bytes() >= before);
                assert_eq!(receiving.bytes(), 0);
                let separate = parse(&receiving, text)?;
                assert_eq!(*separate, actual);
                assert_eq!(separate.retained().bytes(), output.bytes() - before);
                drop(separate);
                drop(actual);
            }
            (Err(expected), Err(CopyError::Json(actual))) => {
                assert_eq!(actual.classify(), expected.classify());
                assert_eq!(actual.line(), expected.line());
                assert_eq!(actual.column(), expected.column());
                assert_eq!(actual.to_string(), expected.to_string());
                assert_eq!(
                    output.bytes(),
                    before,
                    "partial native data must not join the aggregate"
                );
                assert!(receiving.bytes() > 0);
                drop(actual);
            }
            _ => return Err("aggregate JSON changed its native outcome".into()),
        }
        assert_eq!(prefix, "retained prefix");
        drop(prefix);
        drop(output);
        drop(receiving);
        assert_eq!(original.used_bytes(), baseline);
    }
    Ok(())
}

/// Refusal, same-domain transfer and actual final aliases share one original budget.
#[test]
fn aggregate_json_refuses_foreign_domains_recovers_and_transfers_without_recharging() -> TestResult
{
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let mut output = ByteLease::new(original.clone());
    let source = format!(r#"{{"payload":"{}"}}"#, "界".repeat(4096));
    let foreign = ByteBudget::try_new(original.limit())?;
    let foreign_before = foreign.used_bytes();
    let mut wrong = ByteLease::new(foreign.clone());
    assert!(matches!(
        parse_into(&receiving, &source, &mut wrong),
        Err(CopyError::Capacity)
    ));
    assert_eq!(wrong.bytes(), 0);
    assert_eq!(foreign.used_bytes(), foreign_before);
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("pressure admission")?;
    assert!(matches!(
        parse_into(&receiving, &source, &mut output),
        Err(CopyError::Capacity)
    ));
    assert_eq!(output.bytes(), 0);
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);
    let value = parse_into(&receiving, &source, &mut output)?;
    assert_eq!(value["payload"].as_str().map(str::len), Some(3 * 4096));
    assert!(output.bytes() >= 3 * 4096);
    assert_eq!(receiving.bytes(), 0);
    let retained = output.bytes();
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("transfer pressure admission")?;
    let full = original.used_bytes();
    let value = BackingOwner::new(value, output).transfer(&receiving)?;
    assert_eq!(
        original.used_bytes(),
        full,
        "transfer must not release and reacquire live storage"
    );
    assert_eq!(receiving.bytes(), retained);
    drop(pressure);
    let owned = BackingOwner::new(value, receiving.clone());
    let last = receiving.clone();
    drop(source);
    drop(receiving);
    assert_eq!(owned["payload"].as_str().map(str::len), Some(3 * 4096));
    drop(owned);
    assert!(original.used_bytes() > baseline);
    drop(last);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
