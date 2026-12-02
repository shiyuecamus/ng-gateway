//! Capture process-local ingress samples for the Phase-01 dynamic-host comparison.

use std::{
    alloc::{GlobalAlloc, Layout},
    cell::Cell,
    env,
    fs::File,
    io::{self, BufWriter, Write},
    marker::PhantomData,
    path::PathBuf,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

const OUTPUT_ENV: &str = "NG_GATEWAY_P01_INGRESS_SAMPLES";
const WARMUP: Duration = Duration::from_secs(5);
const END: Duration = Duration::from_secs(25);
const MAX_BATCHES: usize = 131_072;

static CAPTURE: OnceLock<Option<Capture>> = OnceLock::new();

#[derive(Clone, Copy, Default)]
pub(crate) struct AllocationCounts {
    pub(crate) requests: u64,
    pub(crate) bytes: u64,
}

thread_local! {
    static ALLOCATIONS: Cell<AllocationCounts> = const { Cell::new(AllocationCounts { requests: 0, bytes: 0 }) };
}

/// Observe successful requests sent to the instrumented host's original global allocator.
pub struct ObservedAllocator<A>(A);

impl<A> ObservedAllocator<A> {
    /// Preserve the allocator selected by the executable for this platform.
    pub const fn new(allocator: A) -> Self {
        Self(allocator)
    }

    fn count(pointer: *mut u8, bytes: usize) {
        if !pointer.is_null() {
            let _ = ALLOCATIONS.try_with(|cell| {
                let previous = cell.get();
                cell.set(AllocationCounts {
                    requests: previous.requests.saturating_add(1),
                    bytes: previous.bytes.saturating_add(bytes as u64),
                });
            });
        }
    }
}

// SAFETY: Every request and retirement uses the original allocator with its exact inputs.
// The thread-local counter uses fixed storage and does not allocate itself.
unsafe impl<A: GlobalAlloc> GlobalAlloc for ObservedAllocator<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller supplies the layout required by the underlying allocator.
        let pointer = unsafe { self.0.alloc(layout) };
        Self::count(pointer, layout.size());
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller supplies the layout required by the underlying allocator.
        let pointer = unsafe { self.0.alloc_zeroed(layout) };
        Self::count(pointer, layout.size());
        pointer
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, bytes: usize) -> *mut u8 {
        // SAFETY: The original allocator receives the same live pointer and layout.
        let pointer = unsafe { self.0.realloc(pointer, layout, bytes) };
        Self::count(pointer, bytes);
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: The original allocator receives the same live pointer and layout.
        unsafe { self.0.dealloc(pointer, layout) };
    }
}

/// The original synchronous ingress interval and its host allocator counters.
pub(crate) struct IngressStart {
    started: Instant,
    allocations: AllocationCounts,
    _worker: PhantomData<Rc<()>>,
}

/// Actual coverage visits and C ABI point-key copies within a collection batch.
#[derive(Default)]
pub(crate) struct IngressCounts {
    pub(crate) checks: usize,
    pub(crate) dispositions: usize,
    pub(crate) point_key_copy_bytes: u64,
}

impl IngressStart {
    pub(crate) fn now() -> Self {
        Self {
            started: Instant::now(),
            allocations: ALLOCATIONS.get(),
            _worker: PhantomData,
        }
    }

    /// Read the counters at the original publication boundary on this same worker thread.
    pub(crate) fn published(self, counts: IngressCounts) -> Publication {
        let published = Instant::now();
        let current = ALLOCATIONS.get();
        Publication {
            started: self.started,
            published,
            allocation: AllocationCounts {
                requests: current.requests - self.allocations.requests,
                bytes: current.bytes - self.allocations.bytes,
            },
            counts,
        }
    }
}

pub(crate) struct Publication {
    pub(crate) started: Instant,
    pub(crate) published: Instant,
    pub(crate) allocation: AllocationCounts,
    counts: IngressCounts,
}

/// A completed batch and its timestamps within the measurement window.
struct Batch {
    /// Time from the first successful complete publication to this publication.
    offset: Duration,
    /// Time from ingress entry to completion of the original publication.
    latency: Duration,
    /// Count of observations committed for this batch.
    accepted: usize,
    /// Count of missing or unavailable observations returned by the driver.
    failed: usize,
    allocation: AllocationCounts,
    counts: IngressCounts,
}

/// Hold all timed batches in one bounded, preallocated buffer.
struct Capture {
    origin: Instant,
    path: PathBuf,
    batches: Mutex<Vec<Batch>>,
    invalid: AtomicBool,
}

impl Capture {
    fn new(origin: Instant, path: PathBuf) -> Self {
        Self {
            origin,
            path,
            batches: Mutex::new(Vec::with_capacity(MAX_BATCHES)),
            invalid: AtomicBool::new(false),
        }
    }

    fn record(&self, publication: Publication, accepted: usize, failed: usize) {
        let Some(offset) = publication.published.checked_duration_since(self.origin) else {
            self.invalid.store(true, Ordering::Release);
            return;
        };
        if !(WARMUP..END).contains(&offset) {
            return;
        }
        let (Some(latency), Ok(mut batches)) = (
            publication
                .published
                .checked_duration_since(publication.started),
            self.batches.lock(),
        ) else {
            self.invalid.store(true, Ordering::Release);
            return;
        };
        if batches.len() == MAX_BATCHES {
            self.invalid.store(true, Ordering::Release);
            return;
        }
        batches.push(Batch {
            offset,
            latency,
            accepted,
            failed,
            allocation: publication.allocation,
            counts: publication.counts,
        });
    }

    fn write(&self, now: Instant) -> io::Result<()> {
        if self.invalid.load(Ordering::Acquire)
            || now
                .checked_duration_since(self.origin)
                .is_none_or(|elapsed| elapsed < END)
        {
            return Err(io::Error::other("ingress observation was incomplete"));
        }
        let batches = self
            .batches
            .lock()
            .map_err(|_| io::Error::other("ingress observation buffer is unavailable"))?;
        if batches.is_empty() {
            return Err(io::Error::other(
                "ingress observation contains no measured batch",
            ));
        }
        let mut output = BufWriter::new(File::create_new(&self.path)?);
        writeln!(
            output,
            "batch_id\tpublication_offset_ns\tingress_latency_ns\taccepted\tfailed\tallocation_requests\tallocated_bytes\tcoverage_checks\tcoverage_dispositions\tpoint_key_copy_bytes"
        )?;
        // Use the stable position in the completed capture for each observed batch.
        for (index, batch) in batches.iter().enumerate() {
            let batch_id = index + 1;
            writeln!(
                output,
                "{batch_id}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                batch.offset.as_nanos(),
                batch.latency.as_nanos(),
                batch.accepted,
                batch.failed,
                batch.allocation.requests,
                batch.allocation.bytes,
                batch.counts.checks,
                batch.counts.dispositions,
                batch.counts.point_key_copy_bytes
            )?;
        }
        output.flush()
    }
}

/// Record the batch after the original publication and session guards have been released.
pub(crate) fn record(publication: Publication, accepted: usize, failed: usize) {
    let capture = if accepted > 0 && failed == 0 {
        Some(CAPTURE.get_or_init(|| {
            env::var_os(OUTPUT_ENV)
                .map(|path| Capture::new(publication.published, PathBuf::from(path)))
        }))
    } else {
        CAPTURE.get()
    };
    if let Some(Some(capture)) = capture {
        capture.record(publication, accepted, failed);
    }
}

/// Persist the raw window after the gateway has drained its actual runtime owners.
pub fn write_samples() -> io::Result<()> {
    if env::var_os(OUTPUT_ENV).is_none() {
        return Ok(());
    }
    CAPTURE
        .get()
        .and_then(Option::as_ref)
        .ok_or_else(|| io::Error::other("ingress observation never started"))?
        .write(Instant::now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::System;

    #[test]
    fn counts_original_allocations() -> io::Result<()> {
        let allocator = ObservedAllocator::new(System);
        let small = Layout::from_size_align(16, 8).map_err(io::Error::other)?;
        let large = Layout::from_size_align(32, 8).map_err(io::Error::other)?;
        let before = ALLOCATIONS.get();
        // SAFETY: Each non-null pointer is owned exclusively by this test. A failed
        // realloc leaves the original block live; every successful block is freed
        // with the original allocator, size and alignment before checking results.
        let (zeroed, preserved) = unsafe {
            let plain = allocator.alloc(small);
            if plain.is_null() {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            allocator.dealloc(plain, small);
            let initial = allocator.alloc_zeroed(small);
            if initial.is_null() {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            let zeroed = std::slice::from_raw_parts(initial, small.size())
                .iter()
                .all(|byte| *byte == 0);
            initial.write(73);
            let grown = allocator.realloc(initial, small, large.size());
            if grown.is_null() {
                allocator.dealloc(initial, small);
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            let preserved = grown.read();
            allocator.dealloc(grown, large);
            (zeroed, preserved)
        };
        let after = ALLOCATIONS.get();
        assert!(zeroed);
        assert_eq!(preserved, 73);
        assert_eq!(after.requests - before.requests, 3);
        assert_eq!(after.bytes - before.bytes, 64);
        Ok(())
    }

    fn publication(started: Instant, published: Instant) -> Publication {
        Publication {
            started,
            published,
            allocation: AllocationCounts {
                requests: 2,
                bytes: 320,
            },
            counts: IngressCounts {
                checks: 1000,
                dispositions: 1000,
                point_key_copy_bytes: 4000,
            },
        }
    }

    #[test]
    fn window_uses_publication_time_and_retains_actual_counts() -> io::Result<()> {
        let origin = Instant::now();
        let capture = Capture::new(origin, PathBuf::new());
        capture.record(
            publication(origin, origin + WARMUP - Duration::from_nanos(1)),
            1000,
            0,
        );
        capture.record(
            publication(origin + WARMUP - Duration::from_millis(2), origin + WARMUP),
            997,
            3,
        );
        capture.record(publication(origin + WARMUP, origin + END), 1000, 0);
        let rows = capture
            .batches
            .lock()
            .map_err(|_| io::Error::other("test buffer poisoned"))?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].offset, WARMUP);
        assert_eq!(rows[0].latency, Duration::from_millis(2));
        assert_eq!((rows[0].accepted, rows[0].failed), (997, 3));
        assert_eq!(
            (rows[0].allocation.requests, rows[0].allocation.bytes),
            (2, 320)
        );
        Ok(())
    }

    #[test]
    fn invalid_clock_and_incomplete_window_refuse_flushing() -> io::Result<()> {
        let origin = Instant::now();
        let capture = Capture::new(origin, PathBuf::new());
        assert!(
            matches!(capture.write(origin + WARMUP), Err(error) if error.kind() == io::ErrorKind::Other)
        );
        capture.record(
            publication(origin + WARMUP + Duration::from_nanos(1), origin + WARMUP),
            1,
            0,
        );
        assert!(capture.invalid.load(Ordering::Acquire));
        assert!(capture.write(origin + END).is_err());
        Ok(())
    }

    #[test]
    fn unconfigured_observer_is_inert() -> io::Result<()> {
        assert!(env::var_os(OUTPUT_ENV).is_none());
        let published = Instant::now();
        record(publication(published, published), 1000, 0);
        write_samples()
    }
}
