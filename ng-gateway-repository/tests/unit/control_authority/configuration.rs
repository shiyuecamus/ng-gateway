//! Inert complete route receiving and identifier storage only; no writer guard or mutation runs.
use super::{
    super::{
        read::fixture::{Fixture, TestResult},
        route_from_row,
    },
    *,
};
use ng_gateway_runtime::admission::ByteBudget;
use std::{
    io::{Error as IoError, Result as StdResult},
    mem::discriminant,
};
use uuid::Uuid;

/// Construct only a receiving owner, never an authority or route workflow.
fn receiving(original: &ByteBudget) -> StdResult<Shared<DataLease>> {
    Shared::try_new(original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })
}

/// Compare the complete native initializer without calling a configuration writer.
#[tokio::test]
async fn complete_configuration_routes_preserve_native_fields_and_first_errors() -> TestResult {
    for changes in [
        vec![],
        vec![("route_snapshot", "'bad'")],
        vec![("device_id", "NULL"), ("channel_id", "'bad'")],
        vec![("state", "'bad'"), ("route_snapshot", "'bad'")],
        vec![("verified_by", "'engineer'"), ("verified_at", "'bad-date'")],
        vec![("verification_evidence", "'null'")],
    ] {
        let fixture = Fixture::new().await?;
        fixture.route(&changes, &[]).await?;
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let receipt = receiving(&original)?;
        let mut received = ConfigurationRoutes::new(&receipt);
        let expected = route_from_row(fixture.row(false).await?);
        let row = fixture.row(false).await?;
        let actual = received.receive(&row, &receipt);
        match (expected, actual) {
            (Ok(expected), Ok(actual)) => {
                assert_eq!(
                    serde_json::to_value(expected)?,
                    serde_json::to_value(&actual)?
                );
                received.push(actual)?;
                assert_eq!(received.len(), 1);
            }
            (Err(expected), Err(actual)) => {
                assert_eq!(discriminant(&actual), discriminant(&expected));
                assert_eq!(actual.to_string(), expected.to_string());
            }
            _ => {
                return Err(
                    IoError::other("configuration route differs from original decoder").into(),
                )
            }
        }
        drop(row);
        drop(received);
        fixture.close().await?;
    }
    Ok(())
}

/// Verify quota recovery and the last actual collection alias after native rows retire.
#[tokio::test]
async fn configuration_collection_refuses_recovers_and_last_alias_keeps_data() -> TestResult {
    let fixture = Fixture::new().await?;
    let payload = format!("'{{\"payload\":\"{}\"}}'", "x".repeat(64 * 1024));
    fixture.route(&[("route_snapshot", &payload)], &[]).await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receipt = receiving(&original)?;
    let mut result = ConfigurationRoutes::new(&receipt);
    let row = fixture.row(false).await?;
    let occupied = Buffer::try_new(&original, original.limit() - original.used_bytes(), |_| {
        0_u8
    })?;
    // The actual legacy decoder admits this copy even with no caller credit left.
    // Only its inert metadata codec is called; the writer guard is never executed.
    let legacy = route_from_row(fixture.row(false).await?)?;
    assert_eq!(
        legacy.route_snapshot["payload"].as_str().map(str::len),
        Some(64 * 1024)
    );
    drop(legacy);
    assert!(matches!(
        result.receive(&row, &receipt),
        Err(ControlError::ReceivingCapacity)
    ));
    drop(occupied);
    let value = result.receive(&row, &receipt)?;
    result.push(value)?;
    assert_eq!(receipt.bytes(), 0);
    drop(row);
    drop(receipt);
    fixture.close().await?;
    let owned = Shared::try_new(&original, || result)?;
    let alias = owned.clone();
    drop(owned);
    assert_eq!(
        alias[0].route_snapshot["payload"].as_str().map(str::len),
        Some(64 * 1024)
    );
    assert!(original.used_bytes() > baseline);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Preserve logarithmic tree order while refusing each new key before its allocation.
#[test]
fn distinct_authority_keys_keep_tree_order_and_only_one_payload_charge() -> TestResult {
    let original = ByteBudget::try_new(4096)?;
    let receipt = receiving(&original)?;
    let baseline = original.used_bytes();
    let mut authorities = Authorities::new(&receipt);
    let first: PhysicalAuthorityId = Uuid::from_u128(1).try_into()?;
    let second: PhysicalAuthorityId = Uuid::from_u128(2).try_into()?;
    let third: PhysicalAuthorityId = Uuid::from_u128(3).try_into()?;
    assert!(authorities.insert(second)?);
    assert!(authorities.insert(first)?);
    assert!(!authorities.insert(second)?);
    assert_eq!(
        authorities.backing.bytes(),
        2 * size_of::<PhysicalAuthorityId>()
    );
    assert_eq!(
        authorities.keys.iter().copied().collect::<Vec<_>>(),
        vec![first, second]
    );
    let occupied = Buffer::try_new(&original, original.limit() - original.used_bytes(), |_| {
        0_u8
    })?;
    assert!(matches!(
        authorities.insert(third),
        Err(ControlError::ReceivingCapacity)
    ));
    assert_eq!(authorities.keys.len(), 2);
    assert!(!authorities.insert(first)?);
    drop(occupied);
    assert!(authorities.insert(third)?);
    drop(authorities);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
