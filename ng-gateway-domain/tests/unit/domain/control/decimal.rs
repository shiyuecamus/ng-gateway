//! Preserve canonical decimal strings and optional framing at the real JSON writer.
use super::{decimal_revision, optional_decimal_revision};
use serde::Serialize;

#[derive(Serialize)]
struct RevisionWire {
    #[serde(serialize_with = "decimal_revision")]
    required: u64,
    #[serde(serialize_with = "optional_decimal_revision")]
    optional: Option<u64>,
}

#[test]
fn revision_wire_preserves_exact_required_and_optional_decimal_values(
) -> Result<(), serde_json::Error> {
    for value in [0, 1, 9_007_199_254_740_993, i64::MAX as u64, u64::MAX] {
        for optional in [None, Some(value)] {
            let wire = RevisionWire {
                required: value,
                optional,
            };
            let expected = serde_json::json!({
                "required": value.to_string(),
                "optional": optional.map(|number| number.to_string()),
            });
            let mut bytes = Vec::new();
            serde_json::to_writer(&mut bytes, &wire)?;
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&bytes)?,
                expected
            );
            assert_eq!(serde_json::to_value(&wire)?, expected);
        }
    }
    Ok(())
}
