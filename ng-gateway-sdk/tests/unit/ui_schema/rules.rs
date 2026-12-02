use super::{RuleValue, Rules};
use std::error::Error;

#[test]
fn numeric_rules_keep_shape() -> Result<(), Box<dyn Error>> {
    let wire = r#"{"required":{"value":true,"message":null},"min":-0.0,"max":{"value":12.5,"message":null},"min_length":2,"max_length":5,"pattern":{"value":"^[a-z]+$","message":null}}"#;
    let rules = serde_json::from_str::<Rules>(wire)?;
    assert!(
        matches!(&rules.min, Some(RuleValue::Value(value)) if value.to_bits() == (-0.0_f64).to_bits())
    );
    assert!(
        matches!(&rules.max, Some(RuleValue::WithMessage { value, message: None }) if *value == 12.5)
    );
    assert_eq!(serde_json::to_string(&rules)?, wire);
    let absent = serde_json::from_str::<Rules>(r#"{"min":null}"#)?;
    assert!(absent.min.is_none() && absent.max.is_none());
    Ok(())
}

#[test]
fn numeric_rules_reject_invalid() {
    for wire in [
        r#"{"min":"1.0"}"#,
        r#"{"max":{"value":"1.0","message":null}}"#,
        r#"{"min":1e999}"#,
        r#"{"max":{"value":1e999,"message":null}}"#,
        r#"{"min":{"message":null}}"#,
        r#"{"max":{"value":1.0,"value":2.0}}"#,
    ] {
        assert!(serde_json::from_str::<Rules>(wire).is_err(), "{wire}");
    }
}
