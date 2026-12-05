//! Differential native JSON and receipt lifetimes without a database or control execution.

use super::*;
use ng_gateway_runtime::admission::ByteBudget;
use std::{
    error::Error,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    mem,
};

type TestResult = Result<(), Box<dyn Error>>;

const AUTHORITY: &str = "11111111-1111-4111-8111-111111111111";
const CANCELLATION: &str = r#"{"requestId":"00000000-0000-0000-0000-000000000000","principal":"user:7","idempotencyKey":"key","reason":"reason","requestedAt":"2026-11-01T00:00:00Z"}"#;

/// The original native decoder remains the oracle for type, position and exact diagnostic text.
fn same_error(actual: ControlError, expected: ControlError) {
    assert_eq!(mem::discriminant(&actual), mem::discriminant(&expected));
    if let (ControlError::Encoding(actual), ControlError::Encoding(expected)) = (&actual, &expected)
    {
        assert_eq!(actual.classify(), expected.classify());
        assert_eq!(actual.line(), expected.line());
        assert_eq!(actual.column(), expected.column());
    }
    assert_eq!(actual.to_string(), expected.to_string());
}

/// Keep the original five-field map/sequence grammar, native UUID/time behavior and errors.
#[test]
fn cancellation_receiving_preserves_native_grammar_errors_and_actual_capacities() -> TestResult {
    let cases = [
        CANCELLATION.to_owned(),
        r#"["00000000-0000-0000-0000-000000000000","user:7","key","reason","2026-11-01T08:00:00+08:00"]"#.to_owned(),
        CANCELLATION.replace("2026-11-01T00:00:00Z", "+10000-01-01T00:00:00Z"),
        CANCELLATION.replace("2026-11-01T00:00:00Z", "2016-12-31T23:59:60Z"),
        CANCELLATION.replace(r#""principal":"user:7""#, r#""principal":"a","principal":"b""#),
        CANCELLATION.replace(r#""reason":"reason","#, r#""unknown":true,"#),
        CANCELLATION.replace(r#""principal":"user:7""#, r#""principal":false"#),
        CANCELLATION.replace("2026-11-01T00:00:00Z", "not a timestamp"),
        CANCELLATION.replace("00000000-0000-0000-0000-000000000000", "not a UUID"),
        "[]".into(),
        "null".into(),
        "1e300".into(),
        "1e-300".into(),
        format!("{CANCELLATION} trailing"),
        format!("\"{}\"", "\u{7f}".repeat(4096)),
    ];
    for text in cases {
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let mut output = ByteLease::new(original.clone());
        let expected =
            serde_json::from_str::<ControlCancellation>(&text).map_err(ControlError::from);
        let actual = HistoryJson::new(&text, &receiving).cancellation(&mut output);
        match (actual, expected) {
            (Ok(actual), Ok(expected)) => {
                assert_eq!(actual, expected);
                let retained = actual.principal.capacity()
                    + actual.idempotency_key.capacity()
                    + actual.reason.capacity();
                assert_eq!(output.bytes(), retained);
                assert_eq!(receiving.bytes(), 0);
                drop(actual);
            }
            (Err(actual), Err(expected)) => {
                assert_eq!(output.bytes(), 0);
                same_error(actual, expected);
            }
            _ => return Err("native cancellation outcome changed".into()),
        }
    }
    Ok(())
}

/// Internal-tag buffering, discarded payloads and native sequence forms remain native behavior.
#[test]
fn binding_receiving_preserves_native_tagged_content_and_range_address_grammar() -> TestResult {
    let discarded = format!(
        r#"[{{"ignored":[{{"nested":"{}"}}],"kind":"wholeAuthority"}}]"#,
        "\\u007f".repeat(2048)
    );
    let mut footprints = vec![
        r#"[{"kind":"object","space":"x","key":"y"}]"#.to_owned(),
        r#"[["object","x","y"],["range","x","0","5"]]"#.to_owned(),
        r#"[["wholeAuthority",[true,{"ignored":42}]]]"#.to_owned(),
        discarded,
        r#"[{"kind":"object","space":"a","space":"b","key":"x"}]"#.to_owned(),
        r#"[{"kind":"object","key":"x","unknown":[true]}]"#.to_owned(),
        r#"[{"kind":"range","space":"x","start":"01","endExclusive":"5"}]"#.to_owned(),
        r#"[{"kind":"range","space":"x","start":"0","endExclusive":"18446744073709551615"}]"#
            .to_owned(),
        r#"[{"kind":"range","space":"x","start":"18446744073709551616","endExclusive":"5"}]"#
            .to_owned(),
        r#"[{"kind":"wholeAuthority","kind":"object","bad":tru}]"#.to_owned(),
        format!(r#"[{{"kind":"{}"}}]"#, "\u{7f}".repeat(4096)),
        "[]".into(),
        "1e300".into(),
        "1e-300".into(),
        r#"[{"kind":"object","space":1e300,"key":"x"}]"#.into(),
        r#"[{"kind":"object","space":1e-300,"key":"x"}]"#.into(),
    ];
    for count in [1, 4, 5, 8, 9] {
        let objects = (0..count)
            .map(|index| format!(r#"{{"kind":"object","space":"x","key":"{index}"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        footprints.push(format!("[{objects}]"));
        let ignored = (0..count)
            .map(|index| format!(r#""key{index}":[0,1,2,3,4,5,6,7,8]"#))
            .collect::<Vec<_>>()
            .join(",");
        footprints.push(format!(
            r#"[{{"kind":"wholeAuthority","ignored":{{{ignored}}}}}]"#
        ));
    }
    let mut inputs = footprints.into_iter().map(|footprints| format!(
        r#"{{"authorityId":"{AUTHORITY}","footprints":{footprints},"requiresTermination":false,"requiresRelease":false}}"#
    )).collect::<Vec<_>>();
    inputs.extend(["1e300".into(), "1e-300".into()]);
    for text in inputs {
        let original = ByteBudget::try_new(8 * 1024 * 1024)?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let mut output = ByteLease::new(original.clone());
        let expected = serde_json::from_str::<ControlBinding>(&text)
            .map_err(ControlError::from)
            .and_then(|binding| {
                binding
                    .normalize(128, 1024 * 1024)
                    .map_err(ControlError::from)
            });
        let actual = HistoryJson::new(&text, &receiving)
            .binding()
            .and_then(|binding| binding.normalize(128, 1024 * 1024, &mut output));
        match (actual, expected) {
            (Ok(actual), Ok(expected)) => {
                assert_eq!(actual, expected);
                assert_eq!(serde_json::to_vec(&actual)?, serde_json::to_vec(&expected)?);
                assert_eq!(output.bytes(), binding_bytes(&actual)?);
                assert_eq!(receiving.bytes(), 0);
                drop(actual);
            }
            (Err(actual), Err(expected)) => {
                assert_eq!(output.bytes(), 0);
                same_error(actual, expected);
            }
            _ => return Err("native binding outcome changed".into()),
        }
    }
    Ok(())
}

/// The unchanged normalizer still owns limits, byte counting, validation and union order.
#[test]
fn received_binding_keeps_normalize_first_error_and_native_union() -> TestResult {
    struct Case {
        footprints: &'static str,
        count: usize,
        bytes: usize,
    }
    let cases = [
        Case {
            footprints: "[]",
            count: 0,
            bytes: 0,
        },
        Case {
            footprints: "[]",
            count: 4,
            bytes: 4096,
        },
        Case {
            footprints: r#"[{"kind":"object","space":"","key":""}]"#,
            count: 0,
            bytes: 4096,
        },
        Case {
            footprints: r#"[{"kind":"object","space":"","key":""}]"#,
            count: 4,
            bytes: 1,
        },
        Case {
            footprints: r#"[{"kind":"object","space":"","key":""}]"#,
            count: 4,
            bytes: 4096,
        },
        Case {
            footprints: r#"[{"kind":"range","space":"x","start":"5","endExclusive":"4"}]"#,
            count: 4,
            bytes: 4096,
        },
        Case {
            footprints: r#"[{"kind":"object","space":"x","key":"a"},{"kind":"object","space":"x","key":"a"}]"#,
            count: 1,
            bytes: 4096,
        },
        Case {
            footprints: r#"[{"kind":"object","space":"x","key":"a"},{"kind":"object","space":"x","key":"a"}]"#,
            count: 4,
            bytes: 4096,
        },
        Case {
            footprints: r#"[{"kind":"range","space":"x","start":"0","endExclusive":"3"},{"kind":"range","space":"x","start":"2","endExclusive":"5"},{"kind":"range","space":"x","start":"5","endExclusive":"8"}]"#,
            count: 4,
            bytes: 4096,
        },
        Case {
            footprints: r#"[{"kind":"object","space":"x","key":"a"},{"kind":"wholeAuthority"}]"#,
            count: 4,
            bytes: 4096,
        },
    ];
    for case in cases {
        let text = format!(
            r#"{{"authorityId":"{AUTHORITY}","footprints":{},"requiresTermination":false,"requiresRelease":false}}"#,
            case.footprints
        );
        let original = ByteBudget::try_new(1024 * 1024)?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let mut output = ByteLease::new(original.clone());
        let expected = serde_json::from_str::<ControlBinding>(&text)?
            .normalize(case.count, case.bytes)
            .map_err(ControlError::from);
        let parsed = HistoryJson::new(&text, &receiving).binding()?;
        assert_eq!(output.bytes(), 0);
        let actual = parsed.normalize(case.count, case.bytes, &mut output);
        match (actual, expected) {
            (Ok(actual), Ok(expected)) => {
                assert_eq!(actual, expected);
                assert_eq!(output.bytes(), binding_bytes(&actual)?);
                drop(actual);
            }
            (Err(actual), Err(expected)) => {
                assert_eq!(output.bytes(), 0);
                same_error(actual, expected);
            }
            _ => return Err("native normalize outcome changed".into()),
        }
    }
    Ok(())
}

/// Actual results and errors keep the same domain through refusal, handoff and final aliases.
#[test]
fn typed_history_receipts_refuse_recover_transfer_and_retire_without_work_accumulation(
) -> TestResult {
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let root_only = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let baseline = original.used_bytes();
    let text = format!(
        r#"{{"authorityId":"{AUTHORITY}","footprints":[{{"kind":"wholeAuthority","unused":["{}"]}}],"requiresTermination":false,"requiresRelease":false}}"#,
        "\\u007f".repeat(2048)
    );
    let mut output = ByteLease::new(original.clone());
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    assert!(matches!(
        HistoryJson::new(&text, &receiving).binding(),
        Err(ControlError::ReceivingCapacity)
    ));
    assert!(matches!(
        HistoryJson::new(CANCELLATION, &receiving).cancellation(&mut output),
        Err(ControlError::ReceivingCapacity)
    ));
    assert_eq!(receiving.bytes(), 0);
    assert_eq!(output.bytes(), 0);
    drop(pressure);
    assert_eq!(original.used_bytes(), baseline);

    let parsed = HistoryJson::new(&text, &receiving).binding()?;
    assert!(original.used_bytes() < baseline + text.len());
    let value = parsed.normalize(8, 4096, &mut output)?;
    assert_eq!(value.footprints, [ControlFootprint::WholeAuthority]);
    assert_eq!(receiving.bytes(), 0);
    assert_eq!(original.used_bytes(), baseline + output.bytes());
    drop(value);
    drop(output);
    assert_eq!(original.used_bytes(), baseline);

    let foreign = ByteBudget::try_new(1024 * 1024)?;
    let foreign_baseline = foreign.used_bytes();
    let mut wrong_output = ByteLease::new(foreign.clone());
    assert!(matches!(
        HistoryJson::new(CANCELLATION, &receiving).cancellation(&mut wrong_output),
        Err(ControlError::ReceivingCapacity)
    ));
    assert!(matches!(
        HistoryJson::new(&text, &receiving)
            .binding()?
            .normalize(8, 4096, &mut wrong_output),
        Err(ControlError::ReceivingCapacity)
    ));
    assert_eq!(original.used_bytes(), baseline);
    assert_eq!(foreign.used_bytes(), foreign_baseline);

    let invalid = format!("\"{}\"", "\u{7f}".repeat(2048));
    let error = match HistoryJson::new(&invalid, &receiving)
        .cancellation(&mut ByteLease::new(original.clone()))
    {
        Err(error) => error,
        Ok(_) => return Err("native invalid root String was accepted".into()),
    };
    assert!(matches!(error, ControlError::Encoding(_)));
    assert!(receiving.bytes() > 0);
    let alias = receiving.clone();
    drop(receiving);
    assert!(original.used_bytes() > baseline);
    drop(error);
    assert!(original.used_bytes() > baseline);
    drop(alias);
    assert_eq!(original.used_bytes(), root_only);
    Ok(())
}
