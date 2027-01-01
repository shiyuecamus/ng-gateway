//! Retain observed allocation requests in the original host or native image.

use std::{
    alloc::{GlobalAlloc, Layout},
    cell::Cell,
    env,
    marker::PhantomData,
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
    sync::OnceLock,
    time::Instant,
};

static INGRESS_OUTPUT: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Select the host ingress trace whose allocation and copy counters span the native decoder.
pub fn ingress_output() -> Option<&'static Path> {
    INGRESS_OUTPUT
        .get_or_init(|| env::var_os("NG_MEASURE_INGRESS_SAMPLES").map(PathBuf::from))
        .as_deref()
}

static HOST_WINDOWS_USED: AtomicBool = AtomicBool::new(false);
static IMAGE_ALLOCATOR_USED: AtomicBool = AtomicBool::new(false);
static IMAGE_MEASUREMENT_STARTED: AtomicBool = AtomicBool::new(false);

/// Counts of successful original allocator requests in one measured interval.
#[derive(Clone, Copy, Default)]
pub struct AllocationCounts {
    /// Number of successful allocation and reallocation requests.
    pub requests: u64,
    /// Total size in bytes passed to those requests.
    pub bytes: u64,
}

#[derive(Clone, Copy, Default)]
struct ImageCounter {
    count: AllocationCounts,
    overflowed: bool,
}

thread_local! {
    static HOST_DEPTH: Cell<usize> = const { Cell::new(0) };
    static HOST_COUNT: Cell<AllocationCounts> = const { Cell::new(AllocationCounts { requests: 0, bytes: 0 }) };
    static IMAGE_COUNT: Cell<Option<ImageCounter>> = const { Cell::new(None) };
}

/// Wrap the selected allocator while preserving its original pointer and layout contract.
pub struct ObservedAllocator<A> {
    original: A,
    scope: Domain,
}

enum Domain {
    Host,
    Image,
}

impl<A> ObservedAllocator<A> {
    /// Count nested scopes on the host's original worker threads.
    pub const fn host(original: A) -> Self {
        Self {
            original,
            scope: Domain::Host,
        }
    }

    /// Count a non-nesting native callback scope in the issuing image.
    pub const fn image(original: A) -> Self {
        Self {
            original,
            scope: Domain::Image,
        }
    }

    fn record(&self, pointer: *mut u8, bytes: usize) {
        if pointer.is_null() {
            return;
        }
        match self.scope {
            Domain::Host => {
                if HOST_WINDOWS_USED.load(Ordering::Relaxed)
                    && HOST_DEPTH.try_with(Cell::get).is_ok_and(|depth| depth > 0)
                {
                    let _ = HOST_COUNT.try_with(|counter| {
                        let previous = counter.get();
                        counter.set(AllocationCounts {
                            requests: previous.requests.saturating_add(1),
                            bytes: previous.bytes.saturating_add(bytes as u64),
                        });
                    });
                }
            }
            Domain::Image => {
                if bytes == 0 {
                    return;
                }
                if !IMAGE_ALLOCATOR_USED.load(Ordering::Relaxed) {
                    IMAGE_ALLOCATOR_USED.store(true, Ordering::Relaxed);
                }
                if !IMAGE_MEASUREMENT_STARTED.load(Ordering::Relaxed) {
                    return;
                }
                let _ = IMAGE_COUNT.try_with(|counter| {
                    if let Some(mut current) = counter.get() {
                        match (
                            current.count.requests.checked_add(1),
                            current.count.bytes.checked_add(bytes as u64),
                        ) {
                            (Some(requests), Some(bytes)) => {
                                current.count = AllocationCounts { requests, bytes }
                            }
                            _ => current.overflowed = true,
                        }
                        counter.set(Some(current));
                    }
                });
            }
        }
    }
}

// SAFETY: All calls preserve the original allocator, pointer, layout and ownership.
// Recording is non-allocating and does not unwind, including during TLS teardown.
unsafe impl<A: GlobalAlloc> GlobalAlloc for ObservedAllocator<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller supplies the layout required by the original allocator.
        let pointer = unsafe { self.original.alloc(layout) };
        self.record(pointer, layout.size());
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The original allocator receives the caller's unchanged layout.
        let pointer = unsafe { self.original.alloc_zeroed(layout) };
        self.record(pointer, layout.size());
        pointer
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, bytes: usize) -> *mut u8 {
        // SAFETY: The caller supplies this allocator's live pointer, original layout and new size.
        let pointer = unsafe { self.original.realloc(pointer, layout, bytes) };
        self.record(pointer, bytes);
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: The caller supplies this allocator's live pointer and original layout.
        unsafe { self.original.dealloc(pointer, layout) };
    }
}

/// Measure allocations in the actual host thread's synchronous execution scope.
#[must_use = "dropping the scope discards its allocation interval"]
pub struct HostAllocationScope {
    started: Instant,
    starting: AllocationCounts,
    _worker: PhantomData<Rc<()>>,
}

/// Read both original host timestamps and the allocator requests between them.
#[must_use = "record or reject the completed allocation interval"]
pub struct HostAllocationReading {
    /// Beginning of the synchronous measured work.
    pub started: Instant,
    /// End of the measured work before writing the observation.
    pub finished: Instant,
    /// Successful original allocator requests in the measured interval.
    pub counts: AllocationCounts,
}

impl HostAllocationScope {
    /// Begin one interval without interrupting an outer interval on this same thread.
    pub fn begin() -> Self {
        if !HOST_WINDOWS_USED.load(Ordering::Relaxed) {
            HOST_WINDOWS_USED.store(true, Ordering::Relaxed);
        }
        HOST_DEPTH.set(HOST_DEPTH.get() + 1);
        Self {
            started: Instant::now(),
            starting: HOST_COUNT.get(),
            _worker: PhantomData,
        }
    }

    /// Read the count before the caller formats, buffers or writes the sample.
    pub fn finish(self) -> HostAllocationReading {
        let finished = Instant::now();
        let current = HOST_COUNT.get();
        HostAllocationReading {
            started: self.started,
            finished,
            counts: AllocationCounts {
                requests: current.requests - self.starting.requests,
                bytes: current.bytes - self.starting.bytes,
            },
        }
    }
}

impl Drop for HostAllocationScope {
    fn drop(&mut self) {
        HOST_DEPTH.set(HOST_DEPTH.get() - 1);
    }
}

/// Measure native image allocations within one original synchronous callback.
pub struct ImageAllocationScope {
    _worker: PhantomData<Rc<()>>,
    active: bool,
}

impl ImageAllocationScope {
    /// Determine whether the current image has exercised the observed allocator.
    pub fn allocator_used() -> bool {
        IMAGE_ALLOCATOR_USED.load(Ordering::Relaxed)
    }

    /// Retain this callback's counters only if no other window owns the thread.
    pub fn begin() -> Option<Self> {
        if !IMAGE_MEASUREMENT_STARTED.load(Ordering::Relaxed) {
            IMAGE_MEASUREMENT_STARTED.store(true, Ordering::Relaxed);
        }
        IMAGE_COUNT
            .try_with(|active| {
                if active.get().is_some() {
                    return None;
                }
                active.set(Some(ImageCounter::default()));
                Some(Self {
                    _worker: PhantomData,
                    active: true,
                })
            })
            .ok()
            .flatten()
    }

    /// Return the completed payload before the caller runs trace output.
    pub fn finish(mut self) -> Option<AllocationCounts> {
        self.active = false;
        let finished = IMAGE_COUNT.try_with(Cell::take).ok().flatten()?;
        (!finished.overflowed).then_some(finished.count)
    }
}

impl Drop for ImageAllocationScope {
    fn drop(&mut self) {
        if self.active {
            let _ = IMAGE_COUNT.try_with(Cell::take);
        }
    }
}
