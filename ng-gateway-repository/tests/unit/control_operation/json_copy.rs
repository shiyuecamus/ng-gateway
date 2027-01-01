//! Inspect actual retained JSON and diagnostics without any production observer.

use super::{canonical_json, CompletionReport, ControlError};
use crate::control_authority::JsonLimits;
use ng_gateway_domain::json_copy;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use serde_json::{json, Value};
use std::error::Error;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

fn invalid_text(error: &ControlError) -> TestResult<&String> {
    match error {
        ControlError::InvalidInput(text) => Ok(text),
        _ => Err(format!("expected original canonical InvalidInput, got {error}").into()),
    }
}

#[test]
fn canonical_small_inputs_cover_native_diagnostic_overlap_and_keep_first_error_receipt(
) -> TestResult {
    // This is the original Counter::write IO error literal. It remains live in
    // serde_json::Error while encoded_size's map_err constructs the final String.
    // Its byte length plus that actual String capacity is a necessary overlap
    // lower bound, not a reimplementation of the production peak formula.
    const COUNTER_MESSAGE: &str = "control encoded payload limit exceeded";
    const ENCODED_ERROR: &str =
        "control encoded payload rejected: control encoded payload limit exceeded";
    const WORK_ERROR: &str = "control JSON exceeds depth or node-work budget";
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    for (label, value) in [
        ("null", Value::Null),
        ("empty object", json!({})),
        ("empty string", Value::String(String::new())),
        ("zero", json!(0)),
    ] {
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let credit = json_copy::canonical_credit(&original, &value)?;
        let native = canonical_json(&value, 0, 16, 64)
            .err()
            .ok_or("zero encoded maximum unexpectedly accepted a JSON value")?;
        let text = invalid_text(&native)?;
        assert_eq!(text, ENCODED_ERROR, "{label}");
        let overlap = text
            .capacity()
            .checked_add(COUNTER_MESSAGE.len())
            .ok_or("diagnostic lower bound overflow")?;
        assert!(credit.bytes() >= overlap, "{label}: reserved {} is below observed final String capacity plus live native IO text {overlap}", credit.bytes());
        drop(native);
        drop(credit);

        let limits = JsonLimits {
            max_bytes: 0,
            max_depth: 16,
            max_nodes: 64,
        };
        let actual = limits
            .canonical(&value, &receiving)
            .err()
            .ok_or("admitted canonical wrapper changed the encoded-size rejection")?;
        let capacity = invalid_text(&actual)?.capacity();
        assert_eq!(invalid_text(&actual)?, ENCODED_ERROR, "{label}");
        assert!(
            receiving.bytes() >= capacity,
            "{label}: returned diagnostic escaped its receipt"
        );

        // Original validate_work precedes encoded_size, even when both limits fail.
        let native_first = canonical_json(&value, 0, 0, 64)
            .err()
            .ok_or("zero canonical depth unexpectedly accepted a value")?;
        assert_eq!(invalid_text(&native_first)?, WORK_ERROR, "{label}");
        let first = JsonLimits {
            max_bytes: 0,
            max_depth: 0,
            max_nodes: 64,
        }
        .canonical(&value, &receiving)
        .err()
        .ok_or("admitted wrapper skipped original first work rejection")?;
        assert_eq!(
            invalid_text(&first)?,
            invalid_text(&native_first)?,
            "{label}"
        );
        let first_capacity = invalid_text(&first)?.capacity();
        assert!(receiving.bytes() >= capacity + first_capacity);
        drop(native_first);

        let alias = receiving.clone();
        let last = alias.clone();
        drop(receiving);
        drop(alias);
        assert_eq!(invalid_text(&actual)?, ENCODED_ERROR);
        assert_eq!(invalid_text(&first)?, WORK_ERROR);
        assert!(last.is_admitted_by(&original));
        assert!(last.bytes() >= capacity + first_capacity);
        drop(actual);
        drop(first);
        drop(last);
        assert_eq!(original.used_bytes(), baseline, "{label}");
    }
    Ok(())
}

impl CompletionReport {
    /// Inspect the retained canonical allocation while the tested report still owns it.
    pub(crate) fn sealed_evidence(&self) -> Option<&str> {
        self.input
            .encoding
            .get()
            .map(|encoded| encoded.canonical.as_str())
    }
}
