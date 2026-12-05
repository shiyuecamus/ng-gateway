//! Admit opaque native controls before allocation and keep credit through release.

use crate::admission::{ByteBudget, ByteLease};
use fallible_collections::FallibleBox;
use std::{
    ffi::c_void,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem::MaybeUninit,
};

struct Stored<T> {
    value: T,
    credit: ByteLease,
}

pub(super) struct Prepared<T> {
    storage: Box<MaybeUninit<Stored<T>>>,
    credit: ByteLease,
}

impl<T: Send + Sync + 'static> Prepared<T> {
    pub(super) fn new(budget: &ByteBudget) -> StdResult<Self> {
        let credit = budget
            .reserve(size_of::<Stored<T>>())
            .ok_or(StdErrorKind::OutOfMemory)?;
        let storage =
            <Box<MaybeUninit<Stored<T>>> as FallibleBox<_>>::try_new(MaybeUninit::uninit())
                .map_err(|_| StdErrorKind::OutOfMemory)?;
        Ok(Self { storage, credit })
    }

    pub(super) fn publish(self, value: T) -> *mut c_void {
        let Self { storage, credit } = self;
        Box::into_raw(Box::write(storage, Stored { value, credit })).cast()
    }
}

/// # Safety
/// The handle must have been produced by this owner for T and remain live for the borrow.
pub(super) unsafe fn borrow<'a, T>(raw: *mut c_void) -> Option<&'a T> {
    let raw = raw.cast::<Stored<T>>();
    if raw.is_null() || !raw.is_aligned() {
        return None;
    }
    // SAFETY: The caller retains the originating owner of T.
    Some(&unsafe { &*raw }.value)
}

/// # Safety
/// The caller transfers the unique live handle of T and may no longer borrow it.
pub(super) unsafe fn retire<T>(raw: *mut c_void) -> bool {
    // SAFETY: The sole caller surrenders this original typed control.
    let Some((value, credit)) = (unsafe { take::<T>(raw) }) else {
        return false;
    };
    drop(value);
    drop(credit);
    true
}

/// # Safety
/// Only the issuing image may consume this exact original address of T.
pub(super) unsafe fn take<T>(raw: *mut c_void) -> Option<(T, ByteLease)> {
    let handle = raw.cast::<Stored<T>>();
    if handle.is_null() || !handle.is_aligned() {
        return None;
    }
    let Stored { value, credit } = {
        // SAFETY: Only the issuing library reclaims its original sized allocation.
        let owned = unsafe { Box::from_raw(handle) };
        *owned
    };
    Some((value, credit))
}
