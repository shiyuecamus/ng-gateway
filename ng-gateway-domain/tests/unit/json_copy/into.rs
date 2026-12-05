//! Native into-receivers keep the actual original-domain backing without a second charge.
use super::*;
use std::error::Error as StdError;

#[test]
fn native_into_receivers_match_original_values_and_reject_foreign_domains(
) -> Result<(), Box<dyn StdError + Send + Sync>> {
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let initial = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let stable = original.used_bytes();
    let mut output = ByteLease::new(original.clone());
    let input = br#"{"same":1,"same":2,"wide":18446744073709551615,"array":[null,true]}"#;
    let actual = parse_slice_into(&receiving, input, &mut output)?;
    assert_eq!(actual, serde_json::from_slice::<Value>(input)?);
    assert!(output.bytes() > 0);
    assert_eq!(receiving.bytes(), 0);
    drop(actual);
    drop(output);
    assert_eq!(original.used_bytes(), stable);
    let foreign = ByteBudget::try_new(original.limit())?;
    let mut output = ByteLease::new(foreign);
    assert!(matches!(
        parse_slice_into(&receiving, input, &mut output),
        Err(CopyError::Capacity)
    ));
    assert!(matches!(
        to_value_into(&receiving, Source::Text("text"), &mut output),
        Err(CopyError::Capacity)
    ));
    assert_eq!(original.used_bytes(), stable);
    let mut output = ByteLease::new(original.clone());
    let actual = to_value_into(&receiving, Source::Text("界"), &mut output)?;
    assert_eq!(actual, Value::String("界".into()));
    assert_eq!(receiving.bytes(), 0);
    drop(actual);
    drop(output);
    drop(receiving);
    assert_eq!(original.used_bytes(), initial);
    Ok(())
}
