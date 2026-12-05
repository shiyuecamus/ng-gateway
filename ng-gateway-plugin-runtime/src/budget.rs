//! Charge private native runtime owners to the plugin's original SDK byte domain.

use maitake_sync::{blocking::Mutex, spin::Spinlock};
use ng_gateway_runtime::admission::{delegate::ByteBudgetDelegate, ByteBudget};
use ng_gateway_sdk::admission::{ByteBudget as SdkBudget, ByteLease};
use std::{io::Result as StdResult, ptr};

struct Account {
    original: SdkBudget,
    retained: Mutex<ByteLease, Spinlock>,
}

impl ByteBudgetDelegate for Account {
    fn usage(&self) -> (usize, usize) {
        (self.original.limit(), self.original.used_bytes())
    }

    fn same_domain(&self, other: &Self) -> bool {
        ptr::eq(self, other)
    }

    fn reserve(&self, bytes: usize) -> bool {
        self.retained.lock().grow(bytes)
    }

    fn relinquish(&self, bytes: usize) {
        let mut retained = self.retained.lock();
        let Some(remaining) = retained.bytes().checked_sub(bytes) else {
            tracing::error!(
                bytes,
                "native runtime attempted to release unowned plugin credit"
            );
            return;
        };
        if !retained.shrink_to(remaining) {
            tracing::error!(
                bytes,
                "native runtime could not return its original plugin credit"
            );
        }
    }
}

/// Admit one private runtime account in the plugin's original byte domain.
///
/// Pass clones of the returned budget to owners that transfer private leases.
/// Other accounts may charge the same SDK domain under separate retained leases.
pub fn native_budget(original: &SdkBudget) -> StdResult<ByteBudget> {
    ByteBudget::from_delegate(Account {
        original: original.clone(),
        retained: Mutex::new_with_raw_mutex(ByteLease::new(original.clone()), Spinlock::new()),
    })
}
