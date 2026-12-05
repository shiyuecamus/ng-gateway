use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_sdk::admission::ByteBudget;
use std::io::{ErrorKind as StdErrorKind, Result as StdResult};

#[test]
fn clone_transfers_credit_and_new_account_refuses_credit_transfer() -> StdResult<()> {
    let original = ByteBudget::try_new(16 * 1024)?;
    let base = original.used_bytes();
    let private = native_budget(&original)?;
    let own_charge = original.used_bytes();
    assert!(own_charge > base);
    let cloned = private.clone();
    assert!(private.is_same_domain(&cloned));
    let mut here = private.reserve(128).ok_or(StdErrorKind::OutOfMemory)?;
    let mut there = cloned.reserve(64).ok_or(StdErrorKind::OutOfMemory)?;
    assert!(here.merge(&mut there));
    assert_eq!(original.used_bytes(), own_charge + 192);

    let separate = native_budget(&original)?;
    assert!(!private.is_same_domain(&separate));
    let both_charges = original.used_bytes();
    let mut foreign = separate.reserve(256).ok_or(StdErrorKind::OutOfMemory)?;
    assert!(!here.merge(&mut foreign));
    assert_eq!(original.used_bytes(), both_charges + 256);
    assert!(here.shrink_to(16));
    assert_eq!(private.used_bytes(), both_charges + 256 - 176);
    drop((foreign, separate, there, here, cloned, private));
    assert_eq!(original.used_bytes(), base);
    Ok(())
}

#[test]
fn account_backing_requires_capacity() -> StdResult<()> {
    let original = ByteBudget::try_new(2048)?;
    let base = original.used_bytes();
    let occupied = original
        .reserve(original.limit() - base)
        .ok_or(StdErrorKind::OutOfMemory)?;
    assert!(matches!(
        native_budget(&original),
        Err(error) if error.kind() == StdErrorKind::OutOfMemory
    ));
    assert_eq!(original.used_bytes(), original.limit());
    drop(occupied);
    let account = native_budget(&original)?;
    drop(account);
    assert_eq!(original.used_bytes(), base);
    Ok(())
}
