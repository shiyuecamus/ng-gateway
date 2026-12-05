//! Independently observe real streaming allocation and physical-free boundaries.

use ng_gateway_compression::native_zstd::stream::ZstdWriter;
use ng_gateway_runtime::admission::{ByteBudget, ByteBudgetState};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    io::{self, ErrorKind as StdErrorKind, Result as StdResult, Sink, Write},
    panic as std_panic, ptr,
};

/// Only the synchronous native call on this test thread is observed.
#[derive(Clone, Copy)]
struct Probe {
    /// Borrowed domain remains alive throughout observe's synchronous closure.
    budget: *const ByteBudgetState,
    /// Existing fixture pressure must not hide an early native refund.
    baseline: usize,
    /// Live actual allocation request sizes, including custom headers/padding.
    live: usize,
    /// Maximum simultaneously live actual allocation request sizes.
    peak: usize,
    /// Calls to the real global allocation boundary.
    attempts: usize,
    /// Successful physical allocations.
    allocations: usize,
    /// Physical deallocations, observed before the allocator is invoked.
    deallocations: usize,
    /// Any allocation or free observed without its complete original charge.
    uncharged: bool,
    /// Optional controlled allocator failure, distinct from an OS OOM claim.
    fail_attempt: Option<usize>,
}

thread_local! {
    /// No allocation or logging is performed by an allocator observation.
    static PROBE: Cell<Option<Probe>> = const { Cell::new(None) };
}

/// Physical allocator observation remains independent of codec accounting code.
struct ObservedAllocator;

// SAFETY: Every successful allocation and free uses the same System allocator
// and original layout. The optional test failure returns null without allocating.
// Instrumentation uses only thread-local Copy values and borrowed atomic reads.
unsafe impl GlobalAlloc for ObservedAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let failed = PROBE
            .try_with(|cell| {
                let Some(mut probe) = cell.get() else {
                    return false;
                };
                probe.attempts = probe.attempts.saturating_add(1);
                // SAFETY: observe borrows the live owning budget through this synchronous call.
                let used = unsafe { &*probe.budget }.used_bytes();
                if probe
                    .baseline
                    .checked_add(probe.live)
                    .and_then(|n| n.checked_add(layout.size()))
                    .is_none_or(|needed| used < needed)
                {
                    probe.uncharged = true;
                }
                let failed = probe.fail_attempt == Some(probe.attempts);
                cell.set(Some(probe));
                failed
            })
            .unwrap_or(false);
        if failed {
            return ptr::null_mut();
        }
        // SAFETY: The original caller supplied a valid nonzero layout.
        let result = unsafe { System.alloc(layout) };
        if !result.is_null() {
            let _ = PROBE.try_with(|cell| {
                if let Some(mut probe) = cell.get() {
                    if let Some(live) = probe.live.checked_add(layout.size()) {
                        probe.live = live;
                    } else {
                        probe.uncharged = true;
                    }
                    probe.peak = probe.peak.max(probe.live);
                    probe.allocations = probe.allocations.saturating_add(1);
                    cell.set(Some(probe));
                }
            });
        }
        result
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        let _ = PROBE.try_with(|cell| {
            if let Some(mut probe) = cell.get() {
                // SAFETY: The observer's original Arc is still borrowed and live.
                let used = unsafe { &*probe.budget }.used_bytes();
                if probe
                    .baseline
                    .checked_add(probe.live)
                    .is_none_or(|needed| used < needed)
                    || layout.size() > probe.live
                {
                    probe.uncharged = true;
                }
                probe.live = probe.live.saturating_sub(layout.size());
                probe.deallocations = probe.deallocations.saturating_add(1);
                cell.set(Some(probe));
            }
        });
        // SAFETY: The caller returns the same pointer and layout to its allocator.
        unsafe { System.dealloc(pointer, layout) };
    }
}

#[global_allocator]
static ALLOCATOR: ObservedAllocator = ObservedAllocator;

/// Clear the borrowed root before the observer's caller can release its budget.
struct ProbeReset;

impl Drop for ProbeReset {
    fn drop(&mut self) {
        let _ = PROBE.try_with(|cell| cell.set(None));
    }
}

/// Run a synchronous native operation while retaining the actual domain borrow.
fn observe(
    budget: &ByteBudget,
    fail_attempt: Option<usize>,
    operation: impl FnOnce() -> StdResult<()>,
) -> (StdResult<()>, Probe) {
    PROBE.with(|cell| {
        assert!(
            cell.get().is_none(),
            "native allocation observations cannot nest"
        );
        cell.set(Some(Probe {
            budget: ptr::from_ref::<ByteBudgetState>(
                budget
                    .local_state()
                    .expect("allocation observation requires a local budget"),
            ),
            baseline: budget.used_bytes(),
            live: 0,
            peak: 0,
            attempts: 0,
            allocations: 0,
            deallocations: 0,
            uncharged: false,
            fail_attempt,
        }));
    });
    let _reset = ProbeReset;
    let result = operation();
    let probe = PROBE.with(|cell| cell.take().expect("active native allocation observation"));
    (result, probe)
}

#[test]
fn streaming_workspace_is_admitted_before_allocation_until_physical_free() -> StdResult<()> {
    let required = ZstdWriter::<Sink>::allocation_bytes()?;
    let root23 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root23
            .checked_add(required + 4096)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let (result, probe) = observe(&budget, None, || {
        let mut stream = ZstdWriter::new_admitted(io::sink(), &budget)?;
        assert_eq!(
            budget.used_bytes(),
            required + ByteBudget::control_bytes().expect("root layout")
        );
        for _ in 0..1024 {
            stream.write_all(&[b'q'; 4096])?;
        }
        stream.flush()?;
        stream.write_all(b"after flush")?;
        stream.finish()?;
        Ok(())
    });
    result?;
    assert_eq!(
        probe.allocations, 2,
        "one aligned streaming workspace and one staging buffer"
    );
    assert_eq!(probe.allocations, probe.deallocations);
    assert_eq!(probe.peak, required);
    assert_eq!(probe.live, 0);
    assert!(!probe.uncharged);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    println!("NATIVE_ZSTD_STREAM_ALLOCATION {{\"allocations\":{},\"live_layout_request_peak_bytes\":{},\"remaining_original_credit\":0}}", probe.allocations, probe.peak);
    Ok(())
}

#[test]
fn streaming_quota_refusal_makes_no_allocator_call_and_same_domain_recovers() -> StdResult<()> {
    let required = ZstdWriter::<Sink>::allocation_bytes()?;
    let root24 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root24
            .checked_add(required + 4096)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let pressure = budget.reserve(4097).ok_or(StdErrorKind::OutOfMemory)?;
    let (result, refused) = observe(&budget, None, || {
        drop(ZstdWriter::new_admitted(io::sink(), &budget)?);
        Ok(())
    });
    assert!(matches!(result, Err(e) if e.kind() == StdErrorKind::OutOfMemory));
    assert_eq!(refused.attempts, 0);
    assert_eq!(
        budget.used_bytes(),
        pressure.bytes() + ByteBudget::control_bytes().expect("root layout")
    );
    drop(pressure);
    let (result, recovered) = observe(&budget, None, || {
        drop(ZstdWriter::new_admitted(io::sink(), &budget)?);
        Ok(())
    });
    result?;
    assert_eq!(recovered.allocations, 2);
    assert!(!recovered.uncharged);
    assert_eq!(recovered.live, 0);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn streaming_allocator_null_destroys_partial_buffers_and_preserves_original_domain() -> StdResult<()>
{
    let required = ZstdWriter::<Sink>::allocation_bytes()?;
    let root25 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root25
            .checked_add(required + 4096)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    for attempt in [1usize, 2] {
        let (result, failed) = observe(&budget, Some(attempt), || {
            drop(ZstdWriter::new_admitted(io::sink(), &budget)?);
            Ok(())
        });
        assert!(matches!(result, Err(e) if e.kind() == StdErrorKind::OutOfMemory));
        assert_eq!(failed.attempts, attempt);
        assert_eq!(failed.allocations, attempt - 1);
        assert_eq!(failed.allocations, failed.deallocations);
        assert_eq!(failed.live, 0);
        assert!(!failed.uncharged);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    let (result, recovered) = observe(&budget, None, || {
        drop(ZstdWriter::new_admitted(io::sink(), &budget)?);
        Ok(())
    });
    result?;
    assert_eq!(recovered.live, 0);
    assert!(!recovered.uncharged);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn observer_resets_on_unwind() -> StdResult<()> {
    let budget = ByteBudget::try_new(4096)?;
    let result = std_panic::catch_unwind(std_panic::AssertUnwindSafe(|| {
        observe(&budget, None, || panic!("observer fixture unwind"))
    }));
    assert!(result.is_err());
    let leaked = PROBE.with(Cell::take).is_some();
    assert!(!leaked, "unwind left an active allocation probe");
    Ok(())
}
