//! Preserve canonical decimal strings and optional framing at the real JSON writer.
use super::decimal_revision;
use ng_gateway_models::identity::{AuthorityRevision, BindingRevision};
use serde::Serialize;
use serde_json::{Error as JsonError, Value};
use std::iter;

#[derive(Serialize)]
struct RevisionWire {
    #[serde(serialize_with = "decimal_revision")]
    required: u64,
    optional: Option<AuthorityRevision>,
}

#[test]
fn revision_wire_preserves_exact_required_and_optional_decimal_values() -> Result<(), JsonError> {
    for value in [0, 1, 9_007_199_254_740_993, i64::MAX as u64, u64::MAX] {
        let authority = AuthorityRevision::try_from(value);
        assert_eq!(authority.is_ok(), (1..=i64::MAX as u64).contains(&value));
        assert_eq!(BindingRevision::try_from(value).is_ok(), authority.is_ok());
        for optional in iter::once(None).chain(authority.ok().map(Some)) {
            let wire = RevisionWire {
                required: value,
                optional,
            };
            let expected = serde_json::json!({
                "required": value.to_string(),
                "optional": optional.map(|_| value.to_string()),
            });
            let mut bytes = Vec::new();
            serde_json::to_writer(&mut bytes, &wire)?;
            assert_eq!(serde_json::from_slice::<Value>(&bytes)?, expected);
            assert_eq!(serde_json::to_value(&wire)?, expected);
        }
    }
    Ok(())
}
