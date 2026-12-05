//! Observe every actual allocation/refusal/free in the private Brotli profile.

use ng_gateway_compression::brotli::stream::BrotliWriter;
use ng_gateway_runtime::admission::{ByteBudget, ByteBudgetState};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    io::{self, ErrorKind as StdErrorKind, Result as StdResult, Write},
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
}

thread_local! {
    /// No allocation or logging is performed by an allocator observation.
    static PROBE: Cell<Option<Probe>> = const { Cell::new(None) };
}

/// Physical allocator observation remains independent of codec accounting code.
struct ObservedAllocator;

// SAFETY: Every successful allocation and free uses the same System allocator
// and original layout. This observer never injects allocator failure.
// Instrumentation uses only thread-local Copy values and borrowed atomic reads.
unsafe impl GlobalAlloc for ObservedAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = PROBE
            .try_with(|cell| {
                let Some(mut probe) = cell.get() else {
                    return;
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
                cell.set(Some(probe));
            })
            .ok();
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
        }));
    });
    let _reset = ProbeReset;
    let result = operation();
    let probe = PROBE.with(|cell| cell.take().expect("active native allocation observation"));
    (result, probe)
}

fn input() -> Vec<u8> {
    let mut state = 0x123456789abcdef0u64;
    (0..2 * 1024 * 1024 + 257)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

fn encode(bytes: &[u8], budget: &ByteBudget, flush: bool) -> StdResult<()> {
    let mut writer = BrotliWriter::new_admitted(io::sink(), budget)?;
    for (index, chunk) in bytes.chunks(16381).enumerate() {
        writer.write_all(chunk)?;
        if flush && index % 3 == 1 {
            writer.flush()?;
        }
    }
    writer.finish()?;
    Ok(())
}

#[test]
fn official_profile_workspace_and_staging_cover_observed_capacity_and_recover() -> StdResult<()> {
    let bytes = input();
    let history = bytes[..65536].repeat(160);
    let root20 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root20
            .checked_add(32 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    for (workload, bytes, flush) in [
        ("empty", &[][..], false),
        ("flushed-noise", bytes.as_slice(), true),
        ("long-history", history.as_slice(), false),
    ] {
        // Preserve both normal baseline and same-domain recovery workloads from
        // the retired universal-NULL test, without injecting allocator failure.
        for _ in 0..2 {
            let (result, probe) = observe(&budget, || encode(bytes, &budget, flush));
            result?;
            if workload == "flushed-noise" {
                assert!(
                    probe.allocations > 6,
                    "growth and replacement paths were not exercised"
                );
            }
            assert_eq!(probe.allocations, probe.deallocations);
            assert!(
                !probe.uncharged,
                "workspace capacity did not cover {workload}"
            );
            assert_eq!(probe.live, 0);
            assert_eq!(budget.used_bytes(), root20);
            println!("NATIVE_BROTLI_STREAM_CAPACITY {{\"workload\":\"{workload}\",\"allocations\":{},\"live_layout_request_peak_bytes\":{},\"remaining_original_credit\":0}}", probe.allocations, probe.peak);
        }
    }
    Ok(())
}

#[test]
fn constructor_and_workspace_quota_refusal_call_no_allocator_and_recover() -> StdResult<()> {
    let root22 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root22
            .checked_add(32 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or(StdErrorKind::OutOfMemory)?;
    let (result, refused) = observe(&budget, || {
        drop(BrotliWriter::new_admitted(io::sink(), &budget)?);
        Ok(())
    });
    assert!(matches!(result, Err(e) if e.kind() == StdErrorKind::OutOfMemory));
    assert_eq!(refused.attempts, 0);
    assert_eq!(
        budget.used_bytes(),
        occupied.bytes() + ByteBudget::control_bytes().expect("root layout")
    );
    drop(occupied);
    let mut writer = BrotliWriter::new_admitted(io::sink(), &budget)?;
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or(StdErrorKind::OutOfMemory)?;
    let (result, refused) = observe(&budget, || writer.write_all(b"native workspace refusal"));
    assert!(matches!(result, Err(e) if e.kind() == StdErrorKind::OutOfMemory));
    assert_eq!(refused.attempts, 0);
    drop(writer);
    assert_eq!(
        budget.used_bytes(),
        occupied.bytes() + ByteBudget::control_bytes().expect("root layout")
    );
    drop(occupied);
    let (result, recovered) = observe(&budget, || {
        encode(b"recovered original domain", &budget, false)
    });
    result?;
    assert!(!recovered.uncharged);
    assert_eq!(recovered.live, 0);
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
        observe(&budget, || panic!("observer fixture unwind"))
    }));
    assert!(result.is_err());
    let leaked = PROBE.with(Cell::take).is_some();
    assert!(!leaked, "unwind left an active allocation probe");
    Ok(())
}
