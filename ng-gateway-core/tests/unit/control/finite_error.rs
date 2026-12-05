//! Only diagnostic projections and cancelled inert tasks, never a control/progress workflow.
use super::*;
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use std::{error::Error, future, io::Error as IoError};
use tokio::task::JoinError;

/// Produce the real Tokio cancellation error without a native or business operation.
async fn cancelled() -> Result<JoinError, Box<dyn Error>> {
    let task = tokio::spawn(future::pending::<()>());
    task.abort();
    task.await
        .err()
        .ok_or_else(|| IoError::other("cancelled task completed").into())
}

/// All eight fixed callers retain the original text and last diagnostic backing owner.
#[tokio::test]
async fn progress_join_error_labels_and_final_backing_match_original() -> Result<(), Box<dyn Error>>
{
    let original = ByteBudget::try_new(128 * 1024)?;
    let baseline = original.used_bytes();
    let receipt = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    for label in [
        "audit preflight",
        "dispatch journal",
        "selection journal",
        "acceptance journal",
        "termination journal",
        "retained-result",
        "selection-release",
        "selection-cancel",
    ] {
        let error = cancelled().await?;
        let expected = DriverError::ExecutionError(format!("Host {label} task failed: {error}"));
        let actual = HostControlProgress::task_error(&receipt, label, error);
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(receipt.bytes(), 0);
    }
    let error = HostControlProgress::task_error(&receipt, "dispatch journal", cancelled().await?);
    drop(receipt);
    let owned = Shared::try_new(&original, || error)?;
    let alias = owned.clone();
    drop(owned);
    assert!(alias
        .to_string()
        .contains("Host dispatch journal task failed:"));
    assert!(original.used_bytes() > baseline);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Resource refusal is explicit and the same existing domain recovers after actual data retirement.
#[tokio::test]
async fn progress_join_error_refusal_recovers_without_control_execution(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(4096)?;
    let receipt = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let occupied = Buffer::try_new(&original, original.limit() - original.used_bytes(), |_| {
        0_u8
    })?;
    assert!(matches!(
        HostControlProgress::task_error(&receipt, "dispatch journal", cancelled().await?),
        DriverError::DataAdmission
    ));
    drop(occupied);
    assert!(matches!(
        HostControlProgress::task_error(&receipt, "dispatch journal", cancelled().await?),
        DriverError::ReceivedExecutionError(_)
    ));
    Ok(())
}
