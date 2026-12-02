//! Native byte parsing and original-domain lifetime only; no control execution.

use super::*;
use std::error::Error;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

/// Slice input retains native UTF-8, recursion, number and full-input diagnostics.
#[test]
fn native_slice_matches_values_errors_and_unchanged_text_entry() -> TestResult {
    let mut cases = vec![
        b"null".to_vec(),
        b"true".to_vec(),
        b"18446744073709551615".to_vec(),
        b"-9223372036854775808".to_vec(),
        b"0.1".to_vec(),
        b"-0.0".to_vec(),
        b"1e300".to_vec(),
        br#"{"same":1,"same":2,"text":"\u754c\\\"\u007f","array":[{},[],false]}"#.to_vec(),
        b" \n [1,]".to_vec(),
        br#"{"value":"\uD800"}"#.to_vec(),
        b"1e9999".to_vec(),
        b"{\"value\":[true,".to_vec(),
        b"{} trailing".to_vec(),
        vec![0xff],
        vec![b'"', 0xff, b'"'],
        vec![b'"', 0xed, 0xa0, 0x80, b'"'],
        vec![b'"', 0xf0, 0x9f, b'"'],
        Vec::new(),
    ];
    for depth in [126, 127, 128, 129] {
        let mut input = vec![b'['; depth];
        input.extend_from_slice(b"null");
        input.extend(std::iter::repeat_n(b']', depth));
        cases.push(input);
    }
    for input in cases {
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let baseline = original.used_bytes();
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let expected = serde_json::from_slice::<Value>(&input);
        let actual = parse_slice(&receiving, &input);
        match (expected, actual) {
            (Ok(expected), Ok(actual)) => {
                assert_eq!(*actual, expected);
                assert_eq!(receiving.bytes(), 0);
                if let Ok(text) = std::str::from_utf8(&input) {
                    let prior = parse(&receiving, text)?;
                    assert_eq!(*prior, *actual);
                    assert_eq!(prior.retained().bytes(), actual.retained().bytes());
                    drop(prior);
                }
                drop(actual);
            }
            (Err(expected), Err(CopyError::Json(actual))) => {
                assert_eq!(actual.classify(), expected.classify());
                assert_eq!(actual.line(), expected.line());
                assert_eq!(actual.column(), expected.column());
                assert_eq!(actual.to_string(), expected.to_string());
                assert!(receiving.bytes() > 0);
                if let Ok(text) = std::str::from_utf8(&input) {
                    let expected_text = serde_json::from_str::<Value>(text)
                        .err()
                        .ok_or("text oracle unexpectedly succeeded")?;
                    let prior = parse(&receiving, text)
                        .err()
                        .ok_or("text entry unexpectedly succeeded")?;
                    let CopyError::Json(prior) = prior else {
                        return Err("text entry changed native classification".into());
                    };
                    assert_eq!(prior.classify(), expected_text.classify());
                    assert_eq!(prior.line(), expected_text.line());
                    assert_eq!(prior.column(), expected_text.column());
                    assert_eq!(prior.to_string(), expected_text.to_string());
                }
                drop(actual);
            }
            _ => return Err("slice receiving changed the native outcome".into()),
        }
        drop(receiving);
        assert_eq!(original.used_bytes(), baseline);
    }
    Ok(())
}

/// Copies stay temporary until a real transfer and the last retained alias retires.
#[test]
fn native_slice_refusal_recovery_temporary_retirement_and_last_alias() -> TestResult {
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let received_base = original.used_bytes();
    let input = format!(r#"{{"payload":"{}","items":[1,2,3]}}"#, "界".repeat(4096));
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("slice pressure admission")?;
    assert!(matches!(
        parse_slice(&receiving, input.as_bytes()),
        Err(CopyError::Capacity)
    ));
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);
    for _ in 0..3 {
        let value = parse_slice(&receiving, input.as_bytes())?;
        assert_eq!(value["payload"].as_str().map(str::len), Some(3 * 4096));
        assert_eq!(receiving.bytes(), 0);
        assert!(value.retained().bytes() >= 3 * 4096);
        drop(value);
        assert_eq!(original.used_bytes(), received_base);
    }
    let value = parse_slice(&receiving, input.as_bytes())?;
    let retained = value.retained().bytes();
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("slice transfer pressure admission")?;
    let full = original.used_bytes();
    let value = value.transfer(&receiving)?;
    assert_eq!(original.used_bytes(), full);
    assert_eq!(receiving.bytes(), retained);
    drop(pressure);
    let owned = BackingOwner::new(value, receiving.clone());
    let last = receiving.clone();
    drop(receiving);
    assert_eq!(owned["payload"].as_str().map(str::len), Some(3 * 4096));
    drop(owned);
    assert!(original.used_bytes() > baseline);
    drop(last);
    assert_eq!(original.used_bytes(), baseline);

    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let error = parse_slice(&receiving, b"{\"broken\":[true,")
        .err()
        .ok_or("native error missing")?;
    assert!(matches!(error, CopyError::Json(_)));
    assert!(receiving.bytes() > 0);
    let owned = BackingOwner::new(error, receiving.clone());
    let last = receiving.clone();
    drop(receiving);
    assert!(!owned.to_string().is_empty());
    drop(owned);
    assert!(original.used_bytes() > baseline);
    drop(last);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
