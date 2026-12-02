//! Measure allocator requests in isolated native preparation and encoding workloads.

use std::{
    alloc::{GlobalAlloc, Layout},
    cell::Cell,
    env,
    fs::{File, OpenOptions},
    io::{self, Write},
    marker::PhantomData,
    path::PathBuf,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
};

const OUTPUT_ENV: &str = "NG_GATEWAY_P01_COLLECTION_IMAGE_TSV";
const MAX_CALLBACKS: u64 = 131_072;
const HEADER: &[u8] =
    b"ng-gateway.p01.collection-image.v1\nordinal\tallocations\tallocated_bytes\n";

#[derive(Clone, Copy, Default)]
struct Accumulated {
    requests: u64,
    bytes: u64,
    overflowed: bool,
}

struct Recorder {
    output: File,
    ordinal: u64,
    active: bool,
    failed: bool,
}

static RECORDER: OnceLock<Option<Mutex<Recorder>>> = OnceLock::new();
static ALLOCATOR_USED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static ACTIVE: Cell<Option<Accumulated>> = const { Cell::new(None) };
}

/// Preserve the allocator selected by this exact dynamic image.
pub struct ObservedAllocator<A>(A);

impl<A> ObservedAllocator<A> {
    /// Delegate every allocation and retirement to the original allocator.
    pub const fn new(inner: A) -> Self {
        Self(inner)
    }

    fn observe(pointer: *mut u8, bytes: usize) {
        if pointer.is_null() || bytes == 0 {
            return;
        }
        if !ALLOCATOR_USED.load(Ordering::Relaxed) {
            ALLOCATOR_USED.store(true, Ordering::Relaxed);
        }
        let _ = ACTIVE.try_with(|active| {
            if let Some(mut counts) = active.get() {
                match (
                    counts.requests.checked_add(1),
                    counts.bytes.checked_add(bytes as u64),
                ) {
                    (Some(requests), Some(total)) => {
                        counts.requests = requests;
                        counts.bytes = total;
                    }
                    _ => counts.overflowed = true,
                }
                active.set(Some(counts));
            }
        });
    }
}

// SAFETY: Delegation uses the exact live pointer and layout for every allocator operation.
// The optional thread-local counter is fixed-size and allocates no memory.
unsafe impl<A: GlobalAlloc> GlobalAlloc for ObservedAllocator<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller supplies the original valid allocation layout.
        let pointer = unsafe { self.0.alloc(layout) };
        Self::observe(pointer, layout.size());
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The original allocator receives the unchanged layout.
        let pointer = unsafe { self.0.alloc_zeroed(layout) };
        Self::observe(pointer, layout.size());
        pointer
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, bytes: usize) -> *mut u8 {
        // SAFETY: The original allocator receives the same live pointer, layout and request.
        let pointer = unsafe { self.0.realloc(pointer, layout, bytes) };
        Self::observe(pointer, bytes);
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: The caller supplies this allocator's live pointer and original layout.
        unsafe { self.0.dealloc(pointer, layout) };
    }
}

/// Successful nonzero allocator requests from the original image and calling thread.
pub struct Allocations {
    /// Allocation and reallocation requests that returned a pointer.
    pub requests: u64,
    /// Total bytes requested by those successful operations.
    pub bytes: u64,
}

/// Own a synchronous measurement on the current thread until it retires.
pub struct AllocationScope {
    thread: PhantomData<Rc<()>>,
    active: bool,
}

impl AllocationScope {
    /// Determine whether this image actually uses the observed allocator.
    pub fn allocator_used() -> bool {
        ALLOCATOR_USED.load(Ordering::Relaxed)
    }

    /// Admit one measurement on the current thread without replacing its active owner.
    pub fn begin() -> Option<Self> {
        ACTIVE
            .try_with(|active| {
                if active.get().is_some() {
                    return None;
                }
                active.set(Some(Accumulated::default()));
                Some(Self {
                    thread: PhantomData,
                    active: true,
                })
            })
            .ok()
            .flatten()
    }

    /// Release the counter before the caller formats the observation.
    pub fn finish(mut self) -> Option<Allocations> {
        self.active = false;
        let measured = ACTIVE.try_with(Cell::take).ok().flatten()?;
        (!measured.overflowed).then_some(Allocations {
            requests: measured.requests,
            bytes: measured.bytes,
        })
    }
}

impl Drop for AllocationScope {
    fn drop(&mut self) {
        if self.active {
            let _ = ACTIVE.try_with(Cell::take);
        }
    }
}

impl Recorder {
    fn open(path: PathBuf) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::Error::other(
                "image preparation trace requires an absolute path",
            ));
        }
        let mut output = OpenOptions::new().write(true).create_new(true).open(path)?;
        output.write_all(HEADER)?;
        Ok(Self {
            output,
            ordinal: 0,
            active: false,
            failed: false,
        })
    }

    fn begin(&mut self) -> Option<u64> {
        if self.failed || self.active || self.ordinal == MAX_CALLBACKS {
            self.invalidate();
            return None;
        }
        self.active = true;
        self.ordinal += 1;
        Some(self.ordinal)
    }

    fn record(&mut self, ordinal: u64, counts: Allocations) {
        if self.failed {
            return;
        }
        if !self.active || self.ordinal != ordinal {
            self.invalidate();
            return;
        }
        self.active = false;
        if writeln!(
            self.output,
            "{ordinal}\t{}\t{}",
            counts.requests, counts.bytes
        )
        .is_err()
        {
            self.failed = true;
        }
    }

    fn invalidate(&mut self) {
        self.failed = true;
        let _ = self.output.write_all(b"invalid\n");
    }
}

/// Scope the image allocator to the actual synchronous C preparation callback.
pub(super) struct Capture {
    recorder: &'static Mutex<Recorder>,
    ordinal: u64,
    allocations: Option<AllocationScope>,
}

impl Capture {
    pub(super) fn begin() -> Option<Self> {
        if !AllocationScope::allocator_used() {
            return None;
        }
        let recorder = RECORDER.get_or_init(|| {
            let path = PathBuf::from(env::var_os(OUTPUT_ENV)?);
            match Recorder::open(path) {
                Ok(recorder) => Some(Mutex::new(recorder)),
                Err(cause) => {
                    tracing::error!(%cause, "could not open the image collection preparation trace");
                    None
                }
            }
        }).as_ref()?;
        let ordinal = recorder.lock().ok()?.begin()?;
        let Some(allocations) = AllocationScope::begin() else {
            if let Ok(mut recorder) = recorder.lock() {
                recorder.invalidate();
            }
            return None;
        };
        Some(Self {
            recorder,
            ordinal,
            allocations: Some(allocations),
        })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let measured = self.allocations.take().and_then(AllocationScope::finish);
        if let Ok(mut recorder) = self.recorder.lock() {
            if let Some(counts) = measured {
                recorder.record(self.ordinal, counts);
            } else {
                recorder.invalidate();
            }
        }
    }
}
