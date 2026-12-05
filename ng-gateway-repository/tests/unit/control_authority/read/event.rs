//! Inert event/creator codecs only; authority creation and verification are never invoked.
use super::{
    fixture::{Fixture, TestResult},
    *,
};
use crate::{
    control_authority::{self, event_baseline},
    control_operation,
};
use ng_gateway_runtime::admission::ByteBudget;
use sea_orm::ConnectionTrait;
use std::{
    io::{Error as IoError, Result as StdResult},
    mem::discriminant,
};

/// Construct one test data owner in its actual original domain.
fn receiving(original: &ByteBudget) -> StdResult<Shared<DataLease>> {
    Shared::try_new(original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })
}

/// Complete native events keep original field and first-error semantics.
#[tokio::test]
async fn events_match_original_fields_json_and_native_error_order() -> TestResult {
    for overrides in [
        vec![],
        vec![("snapshot", "'bad'")],
        vec![("id", "0"), ("snapshot", "'bad'")],
        vec![("kind", "NULL"), ("reason", "42")],
        vec![("evidence", "'null'")],
        vec![("recorded_at", "'bad-date'")],
    ] {
        let fixture = Fixture::new().await?;
        fixture.events(&overrides).await?;
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let receipt = receiving(&original)?;
        let row = fixture
            .db
            .query_one_raw(control_operation::statement(
                "SELECT * FROM control_authority_event",
                vec![],
            ))
            .await?
            .ok_or("event")?;
        let expected = event_baseline::event(row);
        let actual =
            ControlAuthorityRepository::read_events(&fixture.db, Fixture::id()?, &receipt).await;
        match (expected, actual) {
            (Ok(a), Ok(b)) => {
                assert_eq!(b.len(), 1);
                assert_eq!(serde_json::to_value(a)?, serde_json::to_value(&b[0])?);
            }
            (Err(a), Err(b)) => {
                assert_eq!(discriminant(&a), discriminant(&b));
                assert_eq!(a.to_string(), b.to_string());
            }
            _ => {
                return Err(
                    IoError::other("event receiving differs from native initializer").into(),
                )
            }
        }
        fixture.close().await?;
    }
    Ok(())
}

/// Large complete events refuse before allocation, recover and keep their final actual alias.
#[tokio::test]
async fn event_result_refuses_recovers_and_last_alias_owns_backing() -> TestResult {
    let fixture = Fixture::new().await?;
    let payload = format!("'{{\"data\":\"{}\"}}'", "x".repeat(64 * 1024));
    fixture.events(&[("snapshot", &payload)]).await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let receipt = receiving(&original)?;
    let occupied = Buffer::try_new(&original, original.limit() - original.used_bytes(), |_| {
        0_u8
    })?;
    assert!(matches!(
        ControlAuthorityRepository::read_events(&fixture.db, Fixture::id()?, &receipt).await,
        Err(ControlError::ReceivingCapacity)
    ));
    drop(occupied);
    let events =
        ControlAuthorityRepository::read_events(&fixture.db, Fixture::id()?, &receipt).await?;
    assert_eq!(receipt.bytes(), 0);
    drop(receipt);
    fixture.close().await?;
    let events = Shared::try_new(&original, || events)?;
    let alias = events.clone();
    drop(events);
    assert_eq!(
        alias[0].snapshot["data"].as_str().map(str::len),
        Some(64 * 1024)
    );
    assert!(original.used_bytes() > baseline);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// The native creator principal is decoded only when the original label comparison succeeds.
#[tokio::test]
async fn creator_match_keeps_original_short_circuit_and_borrowed_text_errors() -> TestResult {
    let fixture = Fixture::new().await?;
    let original = ByteBudget::try_new(64 * 1024)?;
    let receipt = receiving(&original)?;
    for expression in ["'engineer'", "NULL", "42"] {
        let sql = format!("SELECT {expression} AS principal");
        let row = fixture
            .db
            .query_one_raw(control_operation::statement(&sql, vec![]))
            .await?
            .ok_or("creator")?;
        assert!(!control_authority::same_creation_intent(
            "a", "b", &row, "engineer", &receipt
        )?);
        let expected = (|| -> Result<bool, ControlError> {
            Ok(row.try_get::<String>("", "principal")? == "engineer")
        })();
        let actual = control_authority::same_creation_intent("a", "a", &row, "engineer", &receipt);
        match (expected, actual) {
            (Ok(a), Ok(b)) => assert_eq!(a, b),
            (Err(a), Err(b)) => {
                assert_eq!(discriminant(&a), discriminant(&b));
                assert_eq!(a.to_string(), b.to_string());
            }
            _ => return Err(IoError::other("creator comparison differs").into()),
        }
    }
    fixture.close().await?;
    Ok(())
}
