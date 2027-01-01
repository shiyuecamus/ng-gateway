//! Native allocation boundary for the one-shot IEC schema worker.
//!
//! Account requested live layout bytes, including allocations made before
//! argument dispatch. Ordinary Gateway processes permanently stop counting at
//! dispatch, before starting any service threads. Allocator metadata and
//! mappings remain subject to the separate OS address-space ceiling.

use ng_gateway_xsd::wire::{HEAP, NATIVE_MEMORY, UNAVAILABLE};
use std::{
    alloc::{GlobalAlloc, Layout},
    sync::atomic::{AtomicUsize, Ordering},
};

const STARTING: usize = usize::MAX;
const HOST: usize = 0;

/// A one-way switch between the original allocator and a process-wide
/// single-request ceiling. Install exactly once as the process allocator.
pub struct WorkerAllocator<A> {
    inner: A,
    live: AtomicUsize,
    limit: AtomicUsize,
}

impl<A> WorkerAllocator<A> {
    /// Begin accounting at process startup, before the mode is known.
    pub const fn new(inner: A) -> Self {
        Self {
            inner,
            live: AtomicUsize::new(0),
            limit: AtomicUsize::new(STARTING),
        }
    }

    /// Commit the normal host mode. All later allocations bypass accounting.
    pub fn select_host(&self) {
        self.select(HOST);
    }

    /// Arm the worker once. Even its startup allocations must fit.
    pub fn activate(&self, bytes: usize) {
        if matches!(bytes, HOST | STARTING) {
            terminate(UNAVAILABLE);
        }
        self.select(bytes);
        if self.live.load(Ordering::Acquire) > bytes {
            terminate(HEAP);
        }
    }

    fn select(&self, mode: usize) {
        if self
            .limit
            .compare_exchange(STARTING, mode, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            terminate(UNAVAILABLE);
        }
    }

    fn reserve(&self, size: usize) -> usize {
        let limit = self.limit.load(Ordering::Relaxed);
        if limit != HOST {
            let before = self.live.fetch_add(size, Ordering::Relaxed);
            if before > limit || size > limit - before {
                terminate(HEAP);
            }
        }
        limit
    }

    fn release(&self, size: usize) {
        if self.limit.load(Ordering::Relaxed) != HOST {
            self.live.fetch_sub(size, Ordering::Relaxed);
        }
    }

    fn complete(&self, ptr: *mut u8, reserved: usize, limit: usize) -> *mut u8 {
        if ptr.is_null() && limit != HOST {
            if limit != STARTING {
                terminate(NATIVE_MEMORY);
            }
            self.release(reserved);
        }
        ptr
    }
}

/// Allocator failure may occur with stdio locked or no space for an error.
/// The parent owns all cleanup. No flushing, allocation, unwinding or atexit.
fn terminate(code: i32) -> ! {
    // SAFETY: _exit takes an integer status and terminates this process immediately.
    unsafe { libc::_exit(code) }
}

// SAFETY: The original allocator owns every pointer. Accounting cannot
// allocate or unwind, and failures never fabricate an allocation or a free.
unsafe impl<A: GlobalAlloc> GlobalAlloc for WorkerAllocator<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let limit = self.reserve(layout.size());
        // SAFETY: Forward the caller's original nonzero layout unchanged.
        let ptr = unsafe { self.inner.alloc(layout) };
        self.complete(ptr, layout.size(), limit)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let limit = self.reserve(layout.size());
        // SAFETY: The inner allocator receives the exact zeroed request.
        let ptr = unsafe { self.inner.alloc_zeroed(layout) };
        self.complete(ptr, layout.size(), limit)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let growth = size.saturating_sub(layout.size());
        let limit = self.reserve(growth);
        // SAFETY: The live pointer and original layout belong to the same
        // allocator. Failure preserves ownership and the old charge.
        let new = unsafe { self.inner.realloc(ptr, layout, size) };
        if !new.is_null() && size < layout.size() {
            self.release(layout.size() - size);
        }
        self.complete(new, growth, limit)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Return the caller's live allocation with its exact layout.
        unsafe { self.inner.dealloc(ptr, layout) };
        self.release(layout.size());
    }
}
