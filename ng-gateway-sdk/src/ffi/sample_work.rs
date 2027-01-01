//! Reuse one original producer's pending-ingress reservation across the native boundary.

use super::{
    abi::{
        self, NgHostSampleWork, NgSampleGeneration, NgSampleWorkHandle, NG_STATUS_INVALID_BUFFER,
        NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT,
        NG_STATUS_RESOURCE_RETIRED,
    },
    operation::Retained,
    owned,
};
use crate::{
    admission::ByteBudget,
    ffi::owned::Prepared,
    ingress::{IngressError, IngressGeneration, IngressWork},
};

use maitake_sync::{blocking::Mutex, spin::Spinlock};
use std::{
    ffi::c_void,
    io::Result as StdResult,
    num::NonZeroU64,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr::{self, NonNull},
};

type Open = unsafe extern "C" fn(*mut c_void, NgSampleGeneration, *mut NgSampleWorkHandle) -> u32;
type Resize =
    unsafe extern "C" fn(NgSampleWorkHandle, NgSampleGeneration, u32, u64, *mut u64) -> u32;
type Release = unsafe extern "C" fn(NgSampleWorkHandle) -> u32;

/// One retained source's working-reservation factory.
pub struct NativeSampleWorkFactory {
    owner: Retained,
    open: Open,
    resize: Resize,
    release: Release,
}

impl NativeSampleWorkFactory {
    /// Retain the original scoped working-reservation factory.
    ///
    /// # Safety
    /// The same host owns this intact table and keeps it published through the initial retain.
    pub unsafe fn from_abi(raw: NgHostSampleWork) -> Result<Self, u32> {
        let (Some(open), Some(resize), Some(release)) = (raw.open, raw.resize, raw.release) else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        // SAFETY: The caller keeps the same original context published.
        let owner = unsafe { Retained::open(raw.owner) }?;
        Ok(Self {
            owner,
            open,
            resize,
            release,
        })
    }

    /// Open one working reservation for the current original producer.
    pub fn open(&self, generation: IngressGeneration) -> Result<NativeSampleWork, u32> {
        let mut output = ptr::null_mut();
        // SAFETY: The host and exclusive result remain live through the call.
        let status = unsafe { (self.open)(self.owner.context(), generation.into(), &mut output) };
        match (status, NonNull::new(output)) {
            (NG_STATUS_OK, Some(handle)) => Ok(NativeSampleWork {
                handle,
                generation,
                reserved: 0,
                resize: self.resize,
                release: self.release,
            }),
            (code, None) if code != NG_STATUS_OK => Err(code),
            _ => Err(NG_STATUS_INVALID_BUFFER),
        }
    }
}

/// A successful source retains the original pending-ingress credit until final release.
pub struct NativeSampleWork {
    handle: NonNull<c_void>,
    generation: IngressGeneration,
    reserved: usize,
    resize: Resize,
    release: Release,
}

// SAFETY: The issued host reservation supports calls from any driver worker.
unsafe impl Send for NativeSampleWork {}
// SAFETY: Shared Rust access only reads the last confirmed amount; resize and release are exclusive.
unsafe impl Sync for NativeSampleWork {}

impl NativeSampleWork {
    /// Grow the exact original reservation without shrinking a previously admitted high-water mark.
    pub fn ensure(&mut self, bytes: usize) -> Result<(), u32> {
        self.adjust(abi::NG_SAMPLE_WORK_RESERVE, bytes)
    }

    /// Return excess capacity only after the producer destroyed the associated storage.
    pub fn rollback_to(&mut self, bytes: usize) -> Result<(), u32> {
        self.adjust(abi::NG_SAMPLE_WORK_ROLLBACK, bytes)
    }

    /// Observe the last original amount confirmed by the host.
    pub const fn reserved_bytes(&self) -> usize {
        self.reserved
    }

    pub(super) fn handle(&mut self) -> NgSampleWorkHandle {
        self.handle.as_ptr()
    }

    pub(super) fn observed_capacity(&mut self, bytes: u64) -> Result<(), u32> {
        self.reserved = usize::try_from(bytes).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        Ok(())
    }

    fn adjust(&mut self, mode: u32, bytes: usize) -> Result<(), u32> {
        let mut actual = 0;
        // SAFETY: This unique owner lends its original reservation and exclusive result.
        let status = unsafe {
            (self.resize)(
                self.handle.as_ptr(),
                self.generation.into(),
                mode,
                bytes as u64,
                &mut actual,
            )
        };
        if status != NG_STATUS_OK {
            return Err(status);
        }
        self.observed_capacity(actual)
    }
}

impl Drop for NativeSampleWork {
    fn drop(&mut self) {
        // SAFETY: This unique owner returns the original reservation exactly once.
        let status = unsafe { (self.release)(self.handle.as_ptr()) };
        if status != NG_STATUS_OK {
            tracing::error!(status, "host working reservation retirement was refused");
        }
    }
}

/// Host-local storage for an opaque reusable working reservation.
pub struct HostSampleWork {
    scope: NonZeroU64,
    generation: IngressGeneration,
    pending: ByteBudget,
    original: Mutex<IngressWork, Spinlock>,
}

impl HostSampleWork {
    /// Allocate the original control before publishing its opaque handle.
    pub fn allocate(
        control: &ByteBudget,
        pending: &ByteBudget,
        generation: IngressGeneration,
        scope: NonZeroU64,
    ) -> StdResult<NgSampleWorkHandle> {
        let slot = Prepared::new(control)?;
        Ok(slot.publish(Self {
            scope,
            generation,
            pending: pending.clone(),
            original: Mutex::new_with_raw_mutex(
                IngressWork::new(generation, pending),
                Spinlock::new(),
            ),
        }))
    }

    /// Borrow the original reservation through one accepted channel operation.
    ///
    /// # Safety
    /// The driver retains the exact issued handle through the complete original operation.
    pub unsafe fn with_scope<ResultValue>(
        raw: NgSampleWorkHandle,
        scope: NonZeroU64,
        generation: IngressGeneration,
        run: impl FnOnce(&mut IngressWork) -> ResultValue,
    ) -> Result<(ResultValue, usize), u32> {
        // SAFETY: The originating table issues only this exact retained opaque type.
        let Some(owner) = (unsafe { owned::borrow::<Self>(raw) }) else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        if owner.scope != scope || owner.generation != generation {
            return Err(NG_STATUS_RESOURCE_RETIRED);
        }
        let mut work = owner.original.lock();
        let result = run(&mut work);
        Ok((result, work.reserved_bytes()))
    }

    /// Adjust the original high-water mark, preserving the issuer's generation.
    ///
    /// # Safety
    /// The caller retains the exact issued work handle and lends an exclusive output.
    pub unsafe extern "C" fn resize(
        raw: NgSampleWorkHandle,
        generation: NgSampleGeneration,
        mode: u32,
        bytes: u64,
        output: *mut u64,
    ) -> u32 {
        if output.is_null() || !output.is_aligned() {
            return NG_STATUS_INVALID_BUFFER;
        }
        // SAFETY: The caller lends this output location exclusively.
        unsafe { output.write(0) };
        // SAFETY: The original table issues only opaque owners of this type.
        let Some(owner) = (unsafe { owned::borrow::<Self>(raw) }) else {
            return NG_STATUS_INVALID_BUFFER;
        };
        let Ok(generation) = IngressGeneration::try_from(generation) else {
            return NG_STATUS_INVALID_BUFFER;
        };
        if owner.generation != generation {
            return NG_STATUS_RESOURCE_RETIRED;
        }
        let Ok(amount) = usize::try_from(bytes) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut work = owner.original.lock();
            match mode {
                abi::NG_SAMPLE_WORK_RESERVE => work.ensure(generation, &owner.pending, amount),
                abi::NG_SAMPLE_WORK_ROLLBACK => work.rollback_to(amount),
                _ => return NG_STATUS_INVALID_BUFFER,
            }
            .map_or_else(
                |error| match error {
                    IngressError::BudgetExceeded { .. } => abi::NG_STATUS_SAMPLE_CAPACITY,
                    _ => abi::NG_STATUS_SAMPLE_UNAVAILABLE,
                },
                |()| {
                    // SAFETY: The caller still lends this result exclusively.
                    unsafe { output.write(work.reserved_bytes() as u64) };
                    NG_STATUS_OK
                },
            )
        }));
        result.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
    }

    /// Return the original pending-ingress capacity after the last native use.
    ///
    /// # Safety
    /// The caller surrenders its sole original work handle and has ended every borrow.
    pub unsafe extern "C" fn release(raw: NgSampleWorkHandle) -> u32 {
        let released = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: The caller relinquishes the exact original allocated handle.
            unsafe { owned::retire::<Self>(raw) }
        }));
        match released {
            Ok(true) => NG_STATUS_OK,
            Ok(false) => NG_STATUS_INVALID_BUFFER,
            Err(_) => NG_STATUS_PLUGIN_FAILURE,
        }
    }
}
