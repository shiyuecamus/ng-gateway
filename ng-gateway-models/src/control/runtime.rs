//! Bounded cancellation registration for live control invocations.

use crate::identity::OperationId;
use std::{
    collections::BTreeMap,
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, Weak,
    },
};
use thiserror::Error;

#[derive(Clone, Copy, PartialEq, Eq)]
struct InvocationGeneration(u64);

struct Entry<P> {
    generation: InvocationGeneration,
    owner: Weak<P>,
}

struct RegistryState<P> {
    capacity: usize,
    outstanding: usize,
    last_generation: u64,
    entries: BTreeMap<OperationId, Entry<P>>,
}

/// A refusal to use the live cancellation registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum LiveRegistryError {
    /// Every permitted registration is still held by an invocation guard.
    #[error("live control registry has no available registration slot")]
    Capacity,
    /// The registry has closed, its lock has failed, or its generation space is exhausted.
    #[error("live control registry is unavailable")]
    Unavailable,
}

/// A bounded registry whose entries carry only live cancellation eligibility.
pub struct LiveControlRegistry<P> {
    state: Mutex<RegistryState<P>>,
    closed: AtomicBool,
}

impl<P> LiveControlRegistry<P> {
    /// Set the number of guards that may be retained simultaneously.
    pub fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(RegistryState {
                capacity,
                outstanding: 0,
                last_generation: 0,
                entries: BTreeMap::new(),
            }),
            closed: AtomicBool::new(false),
        }
    }

    /// Observe whether the registry can still accept lookups and registrations.
    pub fn is_available(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && !self.state.is_poisoned()
    }

    /// Close admission and lookups while allowing outstanding guards to retire.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Increase the guard bound after the caller has increased its actual task capacity.
    pub fn grow(&self, capacity: usize) -> Result<(), LiveRegistryError> {
        let mut state = self.open()?;
        state.capacity = state.capacity.max(capacity);
        Ok(())
    }

    /// Replace the current registration and return the unique guard for the new invocation.
    pub fn register(
        self: &Arc<Self>,
        operation: OperationId,
        owner: &Arc<P>,
    ) -> Result<ActiveControl<P>, LiveRegistryError> {
        let mut state = self.open()?;
        if state.outstanding >= state.capacity {
            return Err(LiveRegistryError::Capacity);
        }
        let Some(next) = state.last_generation.checked_add(1) else {
            self.close();
            return Err(LiveRegistryError::Unavailable);
        };
        let generation = InvocationGeneration(next);
        let owner = Arc::downgrade(owner);
        state.last_generation = next;
        state.outstanding += 1;
        state.entries.insert(
            operation,
            Entry {
                generation,
                owner: owner.clone(),
            },
        );
        Ok(ActiveControl {
            operation,
            generation,
            owner,
            registry: Arc::clone(self),
        })
    }

    /// Capture the current invocation for a cancellation lookup.
    pub fn lookup(
        self: &Arc<Self>,
        operation: OperationId,
    ) -> Result<Option<LiveInvocation<P>>, LiveRegistryError> {
        let state = self.open()?;
        Ok(state.entries.get(&operation).and_then(|entry| {
            entry.owner.upgrade().map(|owner| LiveInvocation {
                operation,
                generation: entry.generation,
                owner,
                registry: Arc::downgrade(self),
            })
        }))
    }

    /// Take a bounded in-memory lock and check for closure after it is acquired.
    fn open(&self) -> Result<MutexGuard<'_, RegistryState<P>>, LiveRegistryError> {
        let state = self
            .state
            .lock()
            .map_err(|_| LiveRegistryError::Unavailable)?;
        if self.closed.load(Ordering::Acquire) {
            return Err(LiveRegistryError::Unavailable);
        }
        Ok(state)
    }
}

/// One live invocation selected for cancellation validation.
pub struct LiveInvocation<P> {
    operation: OperationId,
    generation: InvocationGeneration,
    owner: Arc<P>,
    registry: Weak<LiveControlRegistry<P>>,
}

impl<P> LiveInvocation<P> {
    /// Borrow the selected execution owner while validating the same registration.
    pub fn owner(&self) -> &Arc<P> {
        &self.owner
    }

    /// Recheck the selected registration on its original registry.
    pub fn is_current(&self) -> Result<bool, LiveRegistryError> {
        let Some(registry) = self.registry.upgrade() else {
            return Ok(false);
        };
        let state = registry.open()?;
        Ok(state.entries.get(&self.operation).is_some_and(|entry| {
            entry.generation == self.generation
                && ptr::eq(entry.owner.as_ptr(), Arc::as_ptr(&self.owner))
        }))
    }
}

/// The unique guard holding one invocation's cancellation registration.
#[must_use = "retain the guard through the original live invocation"]
pub struct ActiveControl<P> {
    operation: OperationId,
    generation: InvocationGeneration,
    owner: Weak<P>,
    registry: Arc<LiveControlRegistry<P>>,
}

impl<P> Drop for ActiveControl<P> {
    fn drop(&mut self) {
        let Ok(mut state) = self.registry.state.lock() else {
            self.registry.close();
            return;
        };
        let Some(outstanding) = state.outstanding.checked_sub(1) else {
            self.registry.close();
            return;
        };
        state.outstanding = outstanding;
        if state.entries.get(&self.operation).is_some_and(|entry| {
            entry.generation == self.generation && Weak::ptr_eq(&entry.owner, &self.owner)
        }) {
            state.entries.remove(&self.operation);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{error::Error, thread};
    use uuid::Uuid;

    #[test]
    fn old_guards_only_retire_their_own_generation() -> Result<(), Box<dyn Error>> {
        let owner = Arc::new(7);
        for replacement in [Arc::clone(&owner), Arc::new(8)] {
            let registry = Arc::new(LiveControlRegistry::new(2));
            let id = OperationId::try_from(Uuid::from_u128(1))?;
            let first = registry.register(id, &owner)?;
            let previous = registry.lookup(id)?.ok_or("first invocation missing")?;
            let current = registry.register(id, &replacement)?;
            drop(first);
            assert!(!previous.is_current()?);
            let selected = registry
                .lookup(id)?
                .ok_or("new invocation retired by old guard")?;
            assert!(Arc::ptr_eq(selected.owner(), &replacement));
            assert!(selected.is_current()?);
            drop(current);
            assert!(registry.lookup(id)?.is_none());
        }
        Ok(())
    }

    #[test]
    fn superseded_guards_hold_slots_until_drop() -> Result<(), Box<dyn Error>> {
        let registry = Arc::new(LiveControlRegistry::new(2));
        let owner = Arc::new(());
        let id = OperationId::try_from(Uuid::from_u128(1))?;
        let old = registry.register(id, &owner)?;
        let current = registry.register(id, &owner)?;
        assert!(matches!(
            registry.register(id, &owner),
            Err(LiveRegistryError::Capacity)
        ));
        registry.grow(1)?;
        assert!(matches!(
            registry.register(id, &owner),
            Err(LiveRegistryError::Capacity)
        ));
        drop(old);
        let other = registry.register(OperationId::try_from(Uuid::from_u128(2))?, &owner)?;
        registry.grow(3)?;
        let expanded = registry.register(OperationId::try_from(Uuid::from_u128(3))?, &owner)?;
        assert!(registry.lookup(id)?.is_some());
        drop((current, other, expanded));
        assert!(registry.lookup(id)?.is_none());
        Ok(())
    }

    #[test]
    fn generation_exhaustion_and_poison_withdraw_admission() -> Result<(), Box<dyn Error>> {
        let exhausted = Arc::new(LiveControlRegistry::new(1));
        exhausted.open()?.last_generation = u64::MAX;
        let id = OperationId::try_from(Uuid::from_u128(1))?;
        let owner = Arc::new(());
        assert!(matches!(
            exhausted.register(id, &owner),
            Err(LiveRegistryError::Unavailable)
        ));
        assert!(!exhausted.is_available());
        assert!(matches!(
            exhausted.grow(2),
            Err(LiveRegistryError::Unavailable)
        ));

        let poisoned = Arc::new(LiveControlRegistry::new(1));
        let active = poisoned.register(id, &owner)?;
        let fault = Arc::clone(&poisoned);
        assert!(thread::spawn(move || {
            let _locked = fault.open().expect("isolated registry starts healthy");
            panic!("isolated registry fault");
        })
        .join()
        .is_err());
        drop(active);
        assert!(!poisoned.is_available());
        assert!(matches!(
            poisoned.lookup(id),
            Err(LiveRegistryError::Unavailable)
        ));
        assert!(matches!(
            poisoned.register(id, &owner),
            Err(LiveRegistryError::Unavailable)
        ));
        Ok(())
    }
}
