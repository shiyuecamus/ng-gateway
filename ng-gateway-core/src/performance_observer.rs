//! Capture process-local ingress samples for the foundation dynamic-host comparison.

#[cfg(ng_measurement)]
use ng_gateway_sdk::measurement::{ingress_output, AllocationCounts, HostAllocationScope};
#[cfg(all(test, not(ng_measurement)))]
use ng_gateway_test_support::measurement::{ingress_output, AllocationCounts, HostAllocationScope};
use std::{
    fs::File,
    io::{BufWriter, Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

const WARMUP: Duration = Duration::from_secs(5);
const END: Duration = Duration::from_secs(25);
const MAX_BATCHES: usize = 131_072;

static CAPTURE: OnceLock<StdResult<Capture>> = OnceLock::new();
/// The original synchronous ingress interval and its host allocator counters.
pub(crate) struct IngressStart {
    allocations: HostAllocationScope,
}

/// Actual coverage visits and C ABI point-key copies within a collection batch.
#[derive(Default)]
pub(crate) struct IngressCounts {
    pub(crate) checks: usize,
    pub(crate) dispositions: usize,
    pub(crate) point_key_copy_bytes: u64,
}

impl IngressStart {
    /// Start timing only when the ingress measurement has a configured destination.
    pub(crate) fn observe() -> Option<Self> {
        ingress_output().map(|_| Self::now())
    }

    pub(crate) fn now() -> Self {
        Self {
            allocations: HostAllocationScope::begin(),
        }
    }

    /// Read the counters at the original publication boundary on this same worker thread.
    pub(crate) fn published(self, counts: IngressCounts) -> Publication {
        let measured = self.allocations.finish();
        Publication {
            started: measured.started,
            published: measured.finished,
            allocation: measured.counts,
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
    fn new(origin: Instant, path: PathBuf) -> StdResult<Self> {
        let mut batches = Vec::new();
        batches
            .try_reserve_exact(MAX_BATCHES)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        Ok(Self {
            origin,
            path,
            batches: Mutex::new(batches),
            invalid: AtomicBool::new(false),
        })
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

    fn write(&self, now: Instant) -> StdResult<()> {
        if self.invalid.load(Ordering::Acquire)
            || now
                .checked_duration_since(self.origin)
                .is_none_or(|elapsed| elapsed < END)
        {
            return Err(IoError::other("ingress observation was incomplete"));
        }
        let batches = self
            .batches
            .lock()
            .map_err(|_| IoError::other("ingress observation buffer is unavailable"))?;
        if batches.is_empty() {
            return Err(IoError::other(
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
#[cfg(ng_measurement)]
pub(crate) fn record(publication: Publication, accepted: usize, failed: usize) {
    let Some(path) = ingress_output() else { return };
    let capture = if accepted > 0 && failed == 0 {
        Some(CAPTURE.get_or_init(|| Capture::new(publication.published, path.to_owned())))
    } else {
        CAPTURE.get()
    };
    if let Some(Ok(capture)) = capture {
        capture.record(publication, accepted, failed);
    }
}

/// Persist the raw window after the gateway has drained its actual runtime owners.
pub fn write_samples() -> StdResult<()> {
    if ingress_output().is_none() {
        return Ok(());
    }
    CAPTURE
        .get()
        .ok_or_else(|| IoError::other("ingress observation never started"))?
        .as_ref()
        .map_err(|cause| IoError::from(cause.kind()))?
        .write(Instant::now())
}

#[cfg(test)]
mod tests {
    use super::{write_samples, Capture, IngressCounts, IngressStart, Publication, END, WARMUP};
    #[cfg(ng_measurement)]
    use ng_gateway_sdk::measurement::{ingress_output, AllocationCounts, ObservedAllocator};
    #[cfg(all(test, not(ng_measurement)))]
    use ng_gateway_test_support::measurement::{
        ingress_output, AllocationCounts, ObservedAllocator,
    };
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
        path::PathBuf,
        slice,
        sync::atomic::Ordering,
        time::{Duration, Instant},
    };

    #[test]
    fn counts_original_allocations() -> StdResult<()> {
        let allocator = ObservedAllocator::host(System);
        let small = Layout::from_size_align(16, 8).map_err(IoError::other)?;
        let large = Layout::from_size_align(32, 8).map_err(IoError::other)?;
        let measured = IngressStart::now();
        // SAFETY: Each non-null pointer is owned exclusively by this test. A failed
        // realloc leaves the original block live; every successful block is freed
        // with the original allocator, size and alignment before checking results.
        let (zeroed, preserved) = unsafe {
            let plain = allocator.alloc(small);
            if plain.is_null() {
                return Err(StdErrorKind::OutOfMemory.into());
            }
            allocator.dealloc(plain, small);
            let initial = allocator.alloc_zeroed(small);
            if initial.is_null() {
                return Err(StdErrorKind::OutOfMemory.into());
            }
            let zeroed = slice::from_raw_parts(initial, small.size())
                .iter()
                .all(|byte| *byte == 0);
            initial.write(73);
            let grown = allocator.realloc(initial, small, large.size());
            if grown.is_null() {
                allocator.dealloc(initial, small);
                return Err(StdErrorKind::OutOfMemory.into());
            }
            let preserved = grown.read();
            allocator.dealloc(grown, large);
            (zeroed, preserved)
        };
        let after = measured.published(IngressCounts::default()).allocation;
        assert!(zeroed);
        assert_eq!(preserved, 73);
        assert_eq!(after.requests, 3);
        assert_eq!(after.bytes, 64);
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
    fn window_uses_publication_time_and_retains_actual_counts() -> StdResult<()> {
        let origin = Instant::now();
        let capture = Capture::new(origin, PathBuf::new())?;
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
            .map_err(|_| IoError::other("test buffer poisoned"))?;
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
    fn invalid_clock_and_incomplete_window_refuse_flushing() -> StdResult<()> {
        let origin = Instant::now();
        let capture = Capture::new(origin, PathBuf::new())?;
        assert!(
            matches!(capture.write(origin + WARMUP), Err(error) if error.kind() == StdErrorKind::Other)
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
    fn unconfigured_observer_is_inert() -> StdResult<()> {
        assert!(ingress_output().is_none());
        let measured = IngressStart::observe()
            .map(|_| unreachable!("disabled ingress evaluated its measurement"));
        assert_eq!(measured, None::<()>);
        write_samples()
    }

    #[test]
    fn nested_or_abandoned_windows_only_count_while_a_worker_has_an_owner() -> StdResult<()> {
        let allocator = ObservedAllocator::host(System);
        let allocate = |size| {
            let layout = Layout::from_size_align(size, 8).map_err(IoError::other)?;
            // SAFETY: The test releases the original live allocation with its exact layout.
            unsafe {
                let block = allocator.alloc(layout);
                if block.is_null() {
                    return Err(StdErrorKind::OutOfMemory.into());
                }
                allocator.dealloc(block, layout);
            }
            Ok::<(), IoError>(())
        };
        let outer = IngressStart::now();
        allocate(16)?;
        let inner = IngressStart::now();
        drop(outer);
        allocate(32)?;
        let inner = inner.published(IngressCounts::default());
        assert_eq!((inner.allocation.requests, inner.allocation.bytes), (1, 32));
        Ok(())
    }
}
