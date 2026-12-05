//! Host-owned contexts published through an explicitly retained native callback.

use maitake_sync::{blocking::Mutex, spin::Spinlock};
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use ng_gateway_sdk::ffi::{
    abi::{NgRetainedContext, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK},
    lease::Publication,
};
use std::{ffi::c_void, io::Result as StdResult, ptr};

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
