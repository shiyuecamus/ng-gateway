//! Verify the original host charge through the actual SDK budget callbacks.

use ng_gateway_native::budget::HostBudgetProvider;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    admission::ByteBudget as PluginBudget,
    allocation::{PreparedShared, Shared},
    ffi::budget::{BudgetError, HostBudget},
};
use std::{
    cell::Cell,
    error::Error,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    sync::{Arc, Barrier},
    thread,
};

#[test]
fn native_credit_stays_original() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(16 * 1024)?;
    let provider = HostBudgetProvider::new(&original)?;
    let base = original.used_bytes();
    // SAFETY: The provider stays live until both retained SDK budget handles retire.
    let budget = unsafe { HostBudget::from_abi(provider.callbacks()) }?;
    let mut primary = budget.reserve(4096)?;
    assert_eq!(original.used_bytes(), base + 4096);
    let capacity = original.limit() - original.used_bytes();
    assert!(matches!(
        budget.reserve(capacity as u64 + 1),
        Err(BudgetError::Capacity)
    ));
    assert_eq!(original.used_bytes(), base + 4096);

    let portion = primary.split(1024)?;
    assert_eq!(primary.bytes(), 3072);
    assert_eq!(original.used_bytes(), base + 4096);
    let mut portion = thread::scope(|scope| {
        scope
            .spawn(move || {
                let mut portion = portion;
                portion.grow(128)?;
                Ok::<_, BudgetError>(portion)
            })
            .join()
    })
    .map_err(|_| "native budget thread panicked")??;
    assert_eq!(portion.bytes(), 1152);
    assert_eq!(original.used_bytes(), base + 4224);

    primary.merge(&mut portion)?;
    drop(portion);
    assert_eq!(original.used_bytes(), base + 4224);
    primary.shrink_to(1024)?;
    assert_eq!(original.used_bytes(), base + 1024);
    drop(primary);
    drop(budget);
    assert!(provider.drained());
    assert_eq!(original.used_bytes(), base);
    Ok(())
}

#[test]
fn closure_allows_credit_return() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(16 * 1024)?;
    let provider = HostBudgetProvider::new(&original)?;
    let other = HostBudgetProvider::new(&original)?;
    let base = original.used_bytes();
    // SAFETY: Both providers are retained until every local handle is dropped.
    let budget = unsafe { HostBudget::from_abi(provider.callbacks()) }?;
    // SAFETY: The independent provider stays live until its foreign credit has been returned.
    let foreign = unsafe { HostBudget::from_abi(other.callbacks()) }?;
    let mut here = budget.reserve(128)?;
    let mut there = foreign.reserve(256)?;
    assert!(matches!(here.merge(&mut there), Err(BudgetError::Invalid)));
    assert_eq!(original.used_bytes(), base + 384);

    provider.close();
    assert!(!provider.drained());
    assert!(matches!(budget.try_clone(), Err(BudgetError::Retired)));
    assert!(matches!(here.grow(1), Err(BudgetError::Retired)));
    assert!(matches!(
        // SAFETY: The closed provider still owns the callback table when retention is refused.
        unsafe { HostBudget::from_abi(provider.callbacks()) },
        Err(BudgetError::Retired)
    ));
    drop(here);
    drop(budget);
    assert!(provider.drained());
    assert!(!other.drained());
    assert_eq!(original.used_bytes(), base + 256);
    drop(there);
    drop(foreign);
    assert!(other.drained());
    assert_eq!(original.used_bytes(), base);
    Ok(())
}

/// Ordinary local allocation machinery charges the live Gateway owner through C.
#[test]
fn delegated_owners_use_host_credit() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(16 * 1024)?;
    let provider = HostBudgetProvider::new(&original)?;
    let baseline = original.used_bytes();
    // SAFETY: This host provider remains alive through the last projected owner.
    let budget = PluginBudget::from_host(unsafe { HostBudget::from_abi(provider.callbacks()) }?)?;
    assert_eq!(budget.limit(), original.limit());
    assert_eq!(budget.used_bytes(), original.used_bytes());
    let control = original.used_bytes();
    assert!(control > baseline);

    let pressure = original
        .reserve(original.limit() - control)
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    // SAFETY: This second retention uses the same active original account.
    let another = unsafe { HostBudget::from_abi(provider.callbacks()) }?;
    assert!(matches!(
        PluginBudget::from_host(another),
        Err(error) if error.kind() == StdErrorKind::OutOfMemory
    ));
    let constructed = Cell::new(false);
    assert!(matches!(
        Shared::try_new(&budget, || constructed.set(true)),
        Err(error) if error.kind() == StdErrorKind::OutOfMemory
    ));
    assert!(!constructed.get());
    assert_eq!(budget.used_bytes(), original.limit());
    drop(pressure);

    // SAFETY: The original account still outlives both delegated handles.
    let another = PluginBudget::from_host(unsafe { HostBudget::from_abi(provider.callbacks()) }?)?;
    assert!(budget.is_same_domain(&another));
    drop(another);
    assert_eq!(original.used_bytes(), control);
    let owner = Shared::try_new(&budget, || [7u8; 128])?.map(|value| &value[..]);
    let expected = control + owner.retained_bytes();
    let alias = owner.clone();
    drop(owner);
    drop(budget);
    assert_eq!(original.used_bytes(), expected);
    provider.close();
    assert!(!provider.drained());
    assert_eq!(alias[127], 7);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    assert!(provider.drained());
    Ok(())
}

#[test]
fn plugin_projection_keeps_host_credit_through_concurrent_final_aliases(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(16 * 1024)?;
    let provider = HostBudgetProvider::new(&original)?;
    let baseline = original.used_bytes();
    // SAFETY: The actual provider keeps the original account alive through all guest references.
    let budget = PluginBudget::from_host(unsafe { HostBudget::from_abi(provider.callbacks()) }?)?;
    let control = original.used_bytes();
    assert!(control > baseline);
    let required = PreparedShared::<[u8; 128]>::bytes()?;
    let pressure = original
        .reserve(original.limit() - control - required + 1)
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    assert!(matches!(
        PreparedShared::<[u8; 128]>::try_new(&budget),
        Err(error) if error.kind() == StdErrorKind::OutOfMemory
    ));
    assert_eq!(original.used_bytes(), original.limit() - required + 1);
    drop(pressure);
    assert_eq!(original.used_bytes(), control);

    let payload = PreparedShared::<[u8; 128]>::try_new(&budget)?.initialize([0x17; 128])?;
    let view = payload.try_map(|value| Ok::<_, IoError>(&value[..]))?;
    assert_eq!(original.used_bytes(), control + required);
    assert_eq!(
        (budget.limit(), budget.used_bytes()),
        (original.limit(), control + required)
    );
    provider.close();
    assert!(budget.reserve(1).is_none());
    drop(budget);
    let independent = Arc::new(Barrier::new(5));
    let admitted = thread::scope(|scope| {
        for _ in 0..4 {
            let alias = view.clone();
            let release = Arc::clone(&independent);
            scope.spawn(move || {
                release.wait();
                assert_eq!(alias[127], 0x17);
                drop(alias);
            });
        }
        drop(view);
        let admitted = (provider.drained(), original.used_bytes());
        independent.wait();
        admitted
    });
    assert_eq!(admitted, (false, control + required));
    assert!(provider.drained());
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[test]
fn plugin_credit_checks_source_generation_for_split_merge_and_release() -> Result<(), Box<dyn Error>>
{
    let original = ByteBudget::try_new(16 * 1024)?;
    let provider = HostBudgetProvider::new(&original)?;
    let foreign = HostBudgetProvider::new(&original)?;
    let baseline = original.used_bytes();
    // SAFETY: Both providers stay in scope, with the original call handles retained from their ABI.
    let first = PluginBudget::from_host(unsafe { HostBudget::from_abi(provider.callbacks()) }?)?;
    // SAFETY: The provider retains its original domain for the complete admission test.
    let same = PluginBudget::from_host(unsafe { HostBudget::from_abi(provider.callbacks()) }?)?;
    // SAFETY: The distinct provider owns its callbacks through the final cross-domain refusal.
    let other = PluginBudget::from_host(unsafe { HostBudget::from_abi(foreign.callbacks()) }?)?;
    let controls = original.used_bytes();
    assert!(first.is_same_domain(&same));
    assert!(!first.is_same_domain(&other));
    let mut owned = first
        .reserve(128)
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    let mut shared = same
        .reserve(100)
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    let mut separate = other
        .reserve(64)
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    assert!(!owned.merge(&mut separate));
    let mut part = owned
        .split(16)
        .ok_or_else(|| IoError::from(StdErrorKind::InvalidInput))?;
    assert!(part.grow(32));
    assert!(owned.merge(&mut part));
    assert!(owned.merge(&mut shared));
    assert_eq!(owned.bytes(), 260);
    provider.close();
    assert!(!owned.grow(1));
    assert!(owned.shrink_to(32));
    assert_eq!(original.used_bytes(), controls + 32 + 64);
    drop((owned, part, shared, separate, first, same, other));
    assert_eq!(original.used_bytes(), baseline);
    assert!(provider.drained() && foreign.drained());
    Ok(())
}
