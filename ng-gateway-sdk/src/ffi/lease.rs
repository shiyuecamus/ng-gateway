//! Keep one original context alive through every explicit native retention.

use super::abi::{
    NgRetainedContext, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
    NG_STATUS_RESOURCE_RETIRED,
};
use crate::{admission::ByteBudget, allocation::Shared};
use maitake_sync::{blocking::Mutex, spin::Spinlock};
use std::{
    ffi::c_void,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    ptr,
};

/// Retention state shared by native callback publishers on either side of the ABI.
pub struct Publication<Owner> {
    open: bool,
    references: u64,
    keepalive: Option<Owner>,
}

impl<Owner> Default for Publication<Owner> {
    fn default() -> Self {
        Self {
            open: true,
            references: 0,
            keepalive: None,
        }
    }
}

impl<Owner> Publication<Owner> {
    /// Install the one owner before giving any recipient the callback address.
    pub fn install(&mut self, owner: Owner) -> StdResult<()> {
        if !self.open || self.keepalive.is_some() {
            return Err(StdErrorKind::InvalidInput.into());
        }
        self.keepalive = Some(owner);
        Ok(())
    }

    /// Accept work while the original callback publisher is open.
    pub fn is_accepting(&self) -> bool {
        self.open && self.keepalive.is_some()
    }

    /// Retain one reference to the already published context.
    pub fn retain(&mut self) -> u32 {
        if !self.is_accepting() {
            return NG_STATUS_RESOURCE_RETIRED;
        }
        let Some(next) = self.references.checked_add(1) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        self.references = next;
        NG_STATUS_OK
    }

    /// Return one reference. Drop the returned owner after releasing the caller's lock.
    pub fn release(&mut self) -> Result<Option<Owner>, u32> {
        self.references = self
            .references
            .checked_sub(1)
            .ok_or(NG_STATUS_INVALID_BUFFER)?;
        Ok(self.retire())
    }

    /// Close admission. Drop the returned owner after releasing the caller's lock.
    pub fn close(&mut self) -> Option<Owner> {
        self.open = false;
        self.retire()
    }

    fn retire(&mut self) -> Option<Owner> {
        if self.open || self.references != 0 {
            None
        } else {
            self.keepalive.take()
        }
    }
}

struct Context<T: Send + Sync + 'static> {
    value: T,
    published: Mutex<Publication<Shared<Context<T>>>, Spinlock>,
}

/// Admitted original owner for a context published to a native callback.
pub struct Endpoint<T: Send + Sync + 'static> {
    context: Shared<Context<T>>,
}

impl<T: Send + Sync + 'static> Endpoint<T> {
    /// Admit the actual control before constructing a value or publishing an address.
    pub fn new(budget: &ByteBudget, make: impl FnOnce() -> T) -> StdResult<Self> {
        let context = Shared::try_new(budget, || Context {
            value: make(),
            published: Mutex::new_with_raw_mutex(Publication::default(), Spinlock::new()),
        })?;
        context.published.lock().install(context.clone())?;
        Ok(Self { context })
    }

    /// Borrow the original-side value from this live root.
    pub fn value(&self) -> &T {
        &self.context.value
    }

    /// Expose a context that stays available through the caller's initial retain.
    pub fn callbacks(&self) -> NgRetainedContext {
        NgRetainedContext {
            context: ptr::from_ref(&*self.context).cast_mut().cast(),
            retain: Some(retain::<T>),
            release: Some(release::<T>),
        }
    }

    /// Close new retentions and allow accepted native references to retire.
    pub fn close(&self) {
        let mut state = self.context.published.lock();
        let retirement = state.close();
        drop(state);
        drop(retirement);
    }

    /// Borrow original typed state during an operation that still holds its retained context.
    ///
    /// # Safety
    /// The pointer came from this exact type's callbacks and retains the original allocation.
    pub unsafe fn retained<'a>(raw: *mut c_void) -> Option<&'a T> {
        // SAFETY: The caller holds the exact published original pointer live.
        unsafe { raw.cast::<Context<T>>().as_ref() }.map(|context| &context.value)
    }

    /// Refuse new work when the original publisher has closed this context.
    ///
    /// # Safety
    /// The pointer came from this exact type's callbacks and remains live for the call.
    pub unsafe fn accepting<'a>(raw: *mut c_void) -> Option<&'a T> {
        // SAFETY: The caller holds the exact published original pointer live.
        let context = unsafe { raw.cast::<Context<T>>().as_ref() }?;
        context
            .published
            .lock()
            .is_accepting()
            .then_some(&context.value)
    }
}

impl<T: Send + Sync + 'static> Drop for Endpoint<T> {
    fn drop(&mut self) {
        self.close();
    }
}

unsafe extern "C" fn retain<T: Send + Sync + 'static>(raw: *mut c_void) -> u32 {
    // SAFETY: The live owner publishes its exact type and retains it through dispatch.
    let Some(context) = (unsafe { raw.cast::<Context<T>>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    context.published.lock().retain()
}

unsafe extern "C" fn release<T: Send + Sync + 'static>(raw: *mut c_void) -> u32 {
    // SAFETY: The last native reference remains live through this paired release.
    let Some(context) = (unsafe { raw.cast::<Context<T>>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let mut current = context.published.lock();
    let retirement = match current.release() {
        Ok(retirement) => retirement,
        Err(status) => return status,
    };
    drop(current);
    drop(retirement);
    NG_STATUS_OK
}
