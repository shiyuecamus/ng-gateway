use super::{ByteBudget, HostBudgetProvider};
use std::io::{ErrorKind as StdErrorKind, Result as StdResult};

#[test]
fn sdk_budget_stays_open_until_the_last_live_charge_and_handle_retire() -> StdResult<()> {
    let original = ByteBudget::try_new(16 * 1024)?;
    let baseline = original.used_bytes();
    let sdk = HostBudgetProvider::retained_sdk(&original)?;
    let account = original.used_bytes();
    assert!(account > baseline);

    let first = sdk.reserve(128).ok_or(StdErrorKind::OutOfMemory)?;
    drop(sdk);
    let second = first
        .budget()
        .reserve(256)
        .ok_or(StdErrorKind::OutOfMemory)?;
    assert_eq!(original.used_bytes(), account + 384);
    drop(first);
    assert_eq!(original.used_bytes(), account + 256);
    drop(second);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[test]
fn failed_sdk_control_admission_retires_the_unpublished_host_account() -> StdResult<()> {
    let calibration = ByteBudget::try_new(16 * 1024)?;
    let baseline = calibration.used_bytes();
    let provider = HostBudgetProvider::new(&calibration)?;
    let control = calibration.used_bytes() - baseline;
    drop(provider);
    assert_eq!(calibration.used_bytes(), baseline);

    let original = ByteBudget::try_new(baseline + control + 1)?;
    assert!(matches!(
        HostBudgetProvider::retained_sdk(&original),
        Err(error) if error.kind() == StdErrorKind::OutOfMemory
    ));
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
