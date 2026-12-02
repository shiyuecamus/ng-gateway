//! Pass remaining deadline authority without copying a Rust Instant across an image.

use super::abi::{NgDeadline, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK};
use std::{
    ffi::c_void,
    ptr,
    time::{Duration, Instant},
};

impl NgDeadline {
    /// Lend the original deadline for the duration of the surrounding synchronous call.
    pub fn borrow(deadline: Option<&Instant>) -> Self {
        deadline.map_or(
            Self {
                context: ptr::null(),
                remaining_ns: None,
            },
            |deadline| Self {
                context: ptr::from_ref(deadline).cast(),
                remaining_ns: Some(remaining_ns),
            },
        )
    }

    /// Capture authority that expires no later than the original caller's deadline.
    ///
    /// # Safety
    /// The deadline table and its originating caller's context remain live through this call.
    pub unsafe fn read(&self) -> Result<Option<Instant>, u32> {
        let read = match self.remaining_ns {
            None if self.context.is_null() => return Ok(None),
            Some(read) if !self.context.is_null() => read,
            _ => return Err(NG_STATUS_INVALID_BUFFER),
        };
        // Sample locally first so time spent in the callback cannot extend authority.
        let sampled = Instant::now();
        let mut remaining = 0;
        // SAFETY: This synchronous borrower holds the original context and exclusive output.
        let code = unsafe { read(self.context, &mut remaining) };
        if code != NG_STATUS_OK {
            return Err(code);
        }
        sampled
            .checked_add(Duration::from_nanos(remaining))
            .map(Some)
            .ok_or(NG_STATUS_INVALID_BUFFER)
    }
}

unsafe extern "C" fn remaining_ns(context: *const c_void, output: *mut u64) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The original SDK borrows the exact caller's Instant through the callback.
    let Some(deadline) = (unsafe { context.cast::<Instant>().as_ref() }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    let Ok(nanoseconds) = u64::try_from(remaining.as_nanos()) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    // SAFETY: The host lends the exclusive result for this call.
    unsafe { output.write(nanoseconds) };
    NG_STATUS_OK
}
