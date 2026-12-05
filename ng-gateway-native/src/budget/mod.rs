//! Host callbacks conserving the original Gateway byte owner.

use maitake_sync::{blocking::Mutex, spin::Spinlock};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
};
use ng_gateway_sdk::{
    admission::ByteBudget as SdkBudget,
    ffi::{
        abi::{
            NgBudgetUsage, NgHostBudget, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK,
            NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
        },
        budget::{BudgetError, HostBudget},
    },
};
use std::{
    ffi::c_void,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    ptr,
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Publication {
    Publisher,
    Retained,
    Closed,
}

struct Balance {
    ownership: Publication,
    references: u64,
    credit: ByteLease,
    publication: Option<Shared<Account>>,
}

type Account = Mutex<Balance, Spinlock>;

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Retains a native context inside the host's original allocation domain.
pub struct HostBudgetProvider {
    account: Shared<Account>,
    generation: u64,
}

impl HostBudgetProvider {
    /// Admit the actual Shared control before preparing its C callbacks.
    pub fn new(original: &ByteBudget) -> StdResult<Self> {
        let generation = NEXT_GENERATION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        let account = Shared::try_new(original, || {
            Mutex::new_with_raw_mutex(
                Balance {
                    ownership: Publication::Publisher,
                    references: 0,
                    credit: ByteLease::new(original.clone()),
                    publication: None,
                },
                Spinlock::new(),
            )
        })?;
        account.lock().publication = Some(account.clone());
        Ok(Self {
            account,
            generation,
        })
    }

    /// Borrow a table until the recipient explicitly retains the original account.
    pub fn callbacks(&self) -> NgHostBudget {
        NgHostBudget {
            context: ptr::from_ref(&*self.account).cast_mut().cast(),
            generation: self.generation,
            retain_context: Some(retain_context),
            release_context: Some(release_context),
            reserve: Some(reserve),
            relinquish: Some(relinquish),
            usage: Some(usage),
        }
    }

    /// Retain the original process budget for the host side of an operation.
    pub(crate) fn original(&self) -> ByteBudget {
        self.account.lock().credit.budget().clone()
    }

    /// Charge SDK operation storage to the host through its final retained budget handle.
    pub fn retained_sdk(original: &ByteBudget) -> StdResult<SdkBudget> {
        let provider = Self::new(original)?;
        // SAFETY: This unpublished provider stays live through the initial native retention.
        let native = unsafe { HostBudget::from_abi(provider.callbacks()) }.map_err(|error| {
            let kind = match error {
                BudgetError::Capacity => StdErrorKind::OutOfMemory,
                BudgetError::Retired => StdErrorKind::BrokenPipe,
                _ => StdErrorKind::InvalidData,
            };
            IoError::from(kind)
        })?;
        let budget = SdkBudget::from_host(native)?;
        provider.retire_on_last_reference();
        Ok(budget)
    }

    /// Keep the original publication open while an admitted native owner retains it.
    pub(crate) fn retire_on_last_reference(&self) {
        let mut state = self.account.lock();
        if state.ownership == Publication::Publisher && state.references != 0 {
            state.ownership = Publication::Retained;
        }
    }

    /// Halt new reservations while the actual owners finish returning existing credit.
    pub fn close(&self) {
        let mut state = self.account.lock();
        state.ownership = Publication::Closed;
        let publication = state.retire_publication();
        drop(state);
        drop(publication);
    }

    /// Require that all asynchronously retained uses and original charges have retired.
    pub fn drained(&self) -> bool {
        let state = self.account.lock();
        state.references == 0 && state.credit.bytes() == 0
    }
}

impl Drop for HostBudgetProvider {
    fn drop(&mut self) {
        let mut state = self.account.lock();
        if state.ownership == Publication::Publisher {
            state.ownership = Publication::Closed;
        }
        let publication = state.retire_publication();
        drop(state);
        drop(publication);
    }
}

impl Balance {
    fn retire_publication(&mut self) -> Option<Shared<Account>> {
        if self.ownership == Publication::Publisher || self.references != 0 {
            return None;
        }
        self.ownership = Publication::Closed;
        self.publication.take()
    }
}

unsafe extern "C" fn usage(context: *mut c_void) -> NgBudgetUsage {
    // SAFETY: An observing library keeps this host context retained.
    let Some(account) = (unsafe { context.cast::<Account>().as_ref() }) else {
        return NgBudgetUsage { limit: 0, used: 0 };
    };
    let current = account.lock();
    let original = current.credit.budget();
    NgBudgetUsage {
        limit: original.limit() as u64,
        used: original.used_bytes() as u64,
    }
}

unsafe extern "C" fn retain_context(context: *mut c_void) -> u32 {
    // SAFETY: The framework retains the provider before disclosing this context.
    let Some(account) = (unsafe { context.cast::<Account>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let mut current = account.lock();
    if current.ownership == Publication::Closed {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let Some(references) = current.references.checked_add(1) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    current.references = references;
    NG_STATUS_OK
}

unsafe extern "C" fn release_context(context: *mut c_void) -> u32 {
    // SAFETY: The published reference stays live through the last release.
    let Some(account) = (unsafe { context.cast::<Account>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let mut current = account.lock();
    if current.references == 0 || (current.references == 1 && current.credit.bytes() != 0) {
        return NG_STATUS_INVALID_BUFFER;
    }
    current.references -= 1;
    let publication = current.retire_publication();
    drop(current);
    drop(publication);
    NG_STATUS_OK
}

unsafe extern "C" fn reserve(context: *mut c_void, bytes: u64) -> u32 {
    // SAFETY: A retained worker invokes this with the original account address.
    let Some(account) = (unsafe { context.cast::<Account>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let Ok(bytes) = usize::try_from(bytes) else {
        return NG_STATUS_RESOURCE_LIMIT;
    };
    let mut current = account.lock();
    if current.ownership == Publication::Closed {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    if current.references == 0 {
        return NG_STATUS_INVALID_BUFFER;
    }
    if current.credit.grow(bytes) {
        NG_STATUS_OK
    } else {
        NG_STATUS_RESOURCE_LIMIT
    }
}

unsafe extern "C" fn relinquish(context: *mut c_void, bytes: u64) -> u32 {
    // SAFETY: The underlying host account is kept alive through every retained charge.
    let Some(account) = (unsafe { context.cast::<Account>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let Ok(bytes) = usize::try_from(bytes) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let mut current = account.lock();
    if current.references == 0 {
        return NG_STATUS_INVALID_BUFFER;
    }
    let Some(retained) = current.credit.bytes().checked_sub(bytes) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    if current.credit.shrink_to(retained) {
        NG_STATUS_OK
    } else {
        NG_STATUS_INVALID_BUFFER
    }
}

#[cfg(test)]
#[path = "../../tests/unit/retained_sdk_budget.rs"]
mod tests;
