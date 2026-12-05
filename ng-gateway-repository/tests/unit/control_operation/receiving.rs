//! Actual receiving copies keep the old error text and classification.

use super::*;
use crate::control_operation;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{BackingOwner, Shared},
};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{ConnectionTrait, DbErr};
use std::{
    error::Error,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem::discriminant,
};

type TestResult = Result<(), Box<dyn Error>>;

#[tokio::test]
async fn sqlite_write_retry_classification() -> TestResult {
    let installation = InstalledSqlite::new().await?;
    let config = InstalledSqlite::config(installation.path())?;
    let writer_db = InstalledSqlite::fixture_connection(&config).await?;
    let contender_db = InstalledSqlite::fixture_connection(&config).await?;
    contender_db
        .execute_unprepared("PRAGMA busy_timeout=0")
        .await?;

    let transaction = control_operation::begin_write(&writer_db).await?;
    let busy = contender_db
        .execute_unprepared("UPDATE auth_policy_state SET revision=revision WHERE id=1")
        .await
        .err()
        .ok_or("the second pool wrote through an occupied SQLite writer")?;
    assert!(ControlError::from(busy).is_write_retryable());
    transaction.rollback().await?;

    let constraint = contender_db
        .execute_unprepared("UPDATE auth_policy_state SET revision=NULL WHERE id=1")
        .await
        .err()
        .ok_or("SQLite accepted an absent policy revision")?;
    assert!(!ControlError::from(constraint).is_write_retryable());
    assert!(!ControlError::ReceivingCapacity.is_write_retryable());
    contender_db.close().await?;
    writer_db.close().await?;
    Ok(())
}

fn original() -> StdResult<(ByteBudget, Shared<DataLease>)> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    Ok((original, receiving))
}

fn failure(kind: usize) -> ControlError {
    match kind {
        0 => ControlError::InvalidInput("字段 \u{7f} metadata".repeat(256)),
        1 => ControlError::Database(DbErr::Custom("native backend diagnostic ".repeat(256))),
        2 => ControlError::EngineeringConflict {
            expected: 1,
            actual: 2,
        },
        _ => ControlError::CapacityExhausted,
    }
}

/// Contextual copies preserve every existing selected gateway category and diagnostic byte.
#[test]
fn received_gateway_diagnostics_match_the_original_conversion_and_hold_the_copy() -> TestResult {
    for kind in 0..4 {
        let (original, receiving) = original()?;
        let baseline = original.used_bytes();
        let expected = NGError::from(failure(kind));
        let actual = failure(kind).into_received_error(&receiving);
        assert_eq!(discriminant(&actual), discriminant(&expected));
        assert_eq!(actual.to_string(), expected.to_string());
        assert!(receiving.bytes() > 0);
        let held = original.used_bytes();
        let reply = BackingOwner::new(actual, receiving);
        assert!(held > baseline);
        drop(reply);
        assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    }
    Ok(())
}

/// A native progress error itself keeps its independent same-domain text after context retirement.
#[test]
fn sdk_progress_error_keeps_its_text_owner_after_the_input_receipt_is_gone() -> TestResult {
    let (original, receiving) = original()?;
    let expected = format!(
        "Execution error: Durable control progress failed: {}",
        failure(0)
    );
    let error = failure(0).into_received_driver_error(&receiving);
    let bytes = match &error {
        DriverError::ReceivedExecutionError(message) => message.as_ref().len(),
        _ => return Err(IoError::other("missing native progress text owner").into()),
    };
    assert_eq!(error.to_string(), expected);
    assert_eq!(receiving.bytes(), 0);
    drop(receiving);
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()? + bytes);
    drop(error);
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}

/// Exhausted original storage produces a fixed typed refusal and recovers without a fresh counter.
#[test]
fn error_copy_quota_refuses_without_message_allocation_then_recovers() -> TestResult {
    let (original, receiving) = original()?;
    let baseline = original.used_bytes();
    let pressure = original
        .reserve(original.limit() - baseline)
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    assert!(matches!(
        failure(0).into_received_error(&receiving),
        NGError::DataAdmission
    ));
    assert!(matches!(
        failure(0).into_received_driver_error(&receiving),
        DriverError::DataAdmission
    ));
    assert_eq!(receiving.bytes(), 0);
    drop(pressure);
    let result = failure(0).into_received_error(&receiving);
    assert!(matches!(result, NGError::ConfigurationError(_)));
    drop(result);
    drop(receiving);
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}
