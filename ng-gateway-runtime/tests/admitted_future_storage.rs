//! Allocation instrumentation is confined to this disposable fixture process.

use ng_gateway_runtime::admission::{future::AdmittedFuture, ByteBudget, ByteBudgetState};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    error::Error as StdError,
    future::{ready, Future, Ready},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    marker::PhantomPinned,
    pin::Pin,
    ptr,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
};

thread_local! {
    /// Count allocations only for the currently observed constructor.
    static OBSERVE: Cell<bool> = const { Cell::new(false) };
    /// Refuse the next actual allocation in this fixture thread.
    static REFUSE: Cell<bool> = const { Cell::new(false) };
}
/// Original domain borrowed only while its fixture budget owner remains alive.
static ORIGINAL: AtomicPtr<ByteBudgetState> = AtomicPtr::new(ptr::null_mut());
/// Address of the allocation whose physical free is observed.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// Actual allocation calls during observed construction.
static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
/// Exact allocation layout size.
static BYTES: AtomicUsize = AtomicUsize::new(0);
/// Exact allocation alignment.
static ALIGN: AtomicUsize = AtomicUsize::new(0);
/// Observed physical frees.
static FREES: AtomicUsize = AtomicUsize::new(0);
/// The selected allocation is the root itself, whose state cannot be read after free.
static ROOT_ALLOCATION: AtomicBool = AtomicBool::new(false);
/// Original credit immediately before System deallocation.
static BEFORE_FREE: AtomicUsize = AtomicUsize::new(0);
/// Original credit immediately after System deallocation.
static AFTER_FREE: AtomicUsize = AtomicUsize::new(0);
/// Concrete pinned address recorded by poll.
static POLLED_AT: AtomicUsize = AtomicUsize::new(0);
/// Concrete body address recorded by Drop.
static DROPPED_AT: AtomicUsize = AtomicUsize::new(0);
/// Original credit recorded during body destruction.
static DROP_CREDIT: AtomicUsize = AtomicUsize::new(0);
/// Zero-sized future destruction count.
static ZST_DROPS: AtomicUsize = AtomicUsize::new(0);

/// Delegate System allocation except for one explicitly armed failure.
struct ObservedAllocator;

// SAFETY: Only one armed allocation returns NULL. Every other operation delegates
// the original pointer/layout pair to System. Payload observers retain the root;
// the root observer reads its pinned state only before that root's actual free.
unsafe impl GlobalAlloc for ObservedAllocator {
    /// Observe or refuse one physical allocation without changing its layout.
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let observe = OBSERVE.try_with(Cell::get).unwrap_or(false);
        if observe {
            ATTEMPTS.fetch_add(1, Ordering::Relaxed);
            BYTES.store(layout.size(), Ordering::Relaxed);
            ALIGN.store(layout.align(), Ordering::Relaxed);
        }
        if REFUSE.try_with(|flag| flag.replace(false)).unwrap_or(false) {
            return ptr::null_mut();
        }
        // SAFETY: The global allocator forwards the nonzero layout without modification.
        let pointer = unsafe { System.alloc(layout) };
        if observe && !pointer.is_null() {
            // Unexpected additional allocations are counted and diagnosed outside GlobalAlloc.
            let _ =
                ACTIVE.compare_exchange(0, pointer as usize, Ordering::Release, Ordering::Relaxed);
        }
        pointer
    }

    /// Observe exact original credit on both sides of the real physical free.
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        let observed = ACTIVE
            .compare_exchange(pointer as usize, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        let original = if observed {
            ORIGINAL.load(Ordering::Acquire)
        } else {
            ptr::null_mut()
        };
        // SAFETY: Observed payloads retain the root through the free. A root observation
        // reads its pinned counter only before the underlying allocation is freed.
        if !original.is_null() {
            // SAFETY: The budget owner outlives this synchronous deallocation callback.
            BEFORE_FREE.store(unsafe { &*original }.used_bytes(), Ordering::Relaxed);
        }
        // SAFETY: Preserve the caller's exact System allocation/layout pair.
        unsafe { System.dealloc(pointer, layout) };
        if observed {
            if !original.is_null() && !ROOT_ALLOCATION.load(Ordering::Acquire) {
                // SAFETY: The fixture retains the independent payload root.
                AFTER_FREE.store(unsafe { &*original }.used_bytes(), Ordering::Relaxed);
            }
            FREES.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[global_allocator]
/// Allocator instrumentation confined to this integration-test binary.
static ALLOCATOR: ObservedAllocator = ObservedAllocator;

/// Clear borrowed observation state on every return or unwind.
struct ProbeReset;

impl Drop for ProbeReset {
    fn drop(&mut self) {
        let _ = OBSERVE.try_with(|flag| flag.set(false));
        let _ = REFUSE.try_with(|flag| flag.set(false));
        ACTIVE.store(0, Ordering::Release);
        ORIGINAL.store(ptr::null_mut(), Ordering::Release);
        ROOT_ALLOCATION.store(false, Ordering::Release);
    }
}

/// Arm observation after all fixture setup allocations have completed.
fn begin(budget: &ByteBudget) {
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert_eq!(ACTIVE.load(Ordering::Acquire), 0);
    ORIGINAL.store(
        ptr::from_ref::<ByteBudgetState>(
            budget
                .local_state()
                .expect("allocation observation requires a local budget"),
        )
        .cast_mut(),
        Ordering::Release,
    );
    for counter in [
        &ATTEMPTS,
        &BYTES,
        &ALIGN,
        &FREES,
        &BEFORE_FREE,
        &AFTER_FREE,
        &POLLED_AT,
        &DROPPED_AT,
        &DROP_CREDIT,
    ] {
        counter.store(0, Ordering::Relaxed);
    }
    OBSERVE.with(|flag| flag.set(true));
}

/// Require one physical allocation attempt and stop observation.
fn allocated() {
    OBSERVE.with(|flag| flag.set(false));
    assert_eq!(ATTEMPTS.load(Ordering::Relaxed), 1);
}

/// Require exact charge through physical free and same-domain recovery.
fn verify_free(budget: &ByteBudget, case: &str, bytes: usize) {
    let root = ByteBudget::control_bytes().expect("root layout");
    let total = root + bytes;
    assert_eq!(BYTES.load(Ordering::Relaxed), bytes);
    assert_eq!(FREES.load(Ordering::Relaxed), 1);
    assert_eq!(BEFORE_FREE.load(Ordering::Relaxed), total);
    assert_eq!(AFTER_FREE.load(Ordering::Relaxed), total);
    assert_eq!(budget.used_bytes(), root);
    println!("case={case} allocations=1 exact_bytes={bytes} before_free={total} after_free={total} live_root={root}");
}

/// Observe the actual adopted root, its budget identity and its last physical owner.
fn root_refusal_identity_and_last_free() -> StdResult<()> {
    let _reset = ProbeReset;
    let root = ByteBudget::control_bytes()?;
    ATTEMPTS.store(0, Ordering::Relaxed);
    OBSERVE.with(|flag| flag.set(true));
    let zero = ByteBudget::try_new(0);
    let short = ByteBudget::try_new(root - 1);
    OBSERVE.with(|flag| flag.set(false));
    assert!(matches!(zero, Err(error) if error.kind() == StdErrorKind::OutOfMemory));
    assert!(matches!(short, Err(error) if error.kind() == StdErrorKind::OutOfMemory));
    assert_eq!(ATTEMPTS.load(Ordering::Relaxed), 0);
    REFUSE.with(|flag| flag.set(true));
    OBSERVE.with(|flag| flag.set(true));
    let refused = ByteBudget::try_new(root);
    OBSERVE.with(|flag| flag.set(false));
    assert!(matches!(refused, Err(error) if error.kind() == StdErrorKind::OutOfMemory));
    assert_eq!(ATTEMPTS.load(Ordering::Relaxed), 1);
    assert_eq!(ACTIVE.load(Ordering::Acquire), 0);
    ATTEMPTS.store(0, Ordering::Relaxed);
    FREES.store(0, Ordering::Relaxed);
    ROOT_ALLOCATION.store(true, Ordering::Release);
    OBSERVE.with(|flag| flag.set(true));
    let admitted = ByteBudget::try_new(root + 64);
    OBSERVE.with(|flag| flag.set(false));
    let budget = admitted?;
    ORIGINAL.store(
        ptr::from_ref(
            budget
                .local_state()
                .expect("allocation observation requires a local budget"),
        )
        .cast_mut(),
        Ordering::Release,
    );
    assert_eq!(BYTES.load(Ordering::Relaxed), root);
    assert_eq!(budget.used_bytes(), root);
    OBSERVE.with(|flag| flag.set(true));
    let alias = budget.clone();
    OBSERVE.with(|flag| flag.set(false));
    assert!(budget.is_same_domain(&alias));
    assert_eq!(ATTEMPTS.load(Ordering::Relaxed), 1);
    let lease = budget.reserve(64).ok_or(StdErrorKind::OutOfMemory)?;
    let called = Cell::new(false);
    let denied = AdmittedFuture::new(&budget, || {
        called.set(true);
        ready([0_u8; 64])
    });
    assert!(denied.is_none());
    assert!(!called.get());
    drop((budget, alias));
    assert_eq!(FREES.load(Ordering::Relaxed), 0);
    assert_eq!(lease.budget().used_bytes(), root + 64);
    drop(lease);
    assert_eq!(FREES.load(Ordering::Relaxed), 1);
    assert_eq!(BEFORE_FREE.load(Ordering::Relaxed), root);
    assert_eq!(ACTIVE.load(Ordering::Acquire), 0);
    ORIGINAL.store(ptr::null_mut(), Ordering::Release);
    ROOT_ALLOCATION.store(false, Ordering::Release);
    println!("case=canonical-root small_total_attempts=0 actual_NULL=typed_OOM observed_root_allocations=1 exact_bytes={root} erased_identity=PASS factory_calls_at_full_quota=0 last_lease_physical_frees=1");
    Ok(())
}

#[repr(align(128))]
/// Borrowed non-Unpin future with stronger alignment than a pointer.
struct PinnedBody<'a> {
    /// Original byte domain kept alive outside the physical frame.
    budget: &'a ByteBudget,
    /// Borrowed request bytes proving the original non-static lifetime.
    bytes: &'a [u8; 64],
    /// Prevent moving the frame after its first pin.
    _pin: PhantomPinned,
}

impl Future for PinnedBody<'_> {
    type Output = ();

    /// Observe the actual future body without moving it.
    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        let this = self.as_ref().get_ref();
        assert_eq!(this.bytes[0], 73);
        POLLED_AT.store(ptr::from_ref(this) as usize, Ordering::Release);
        Poll::Pending
    }
}

impl Drop for PinnedBody<'_> {
    /// Record actual destruction while original admission is still held.
    fn drop(&mut self) {
        DROPPED_AT.store(ptr::from_ref(self) as usize, Ordering::Release);
        DROP_CREDIT.store(self.budget.used_bytes(), Ordering::Release);
    }
}

/// Zero-sized future with an observable destructor.
struct ZeroBody;

impl Future for ZeroBody {
    type Output = ();

    /// Observe the actual future body without moving it.
    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        Poll::Ready(())
    }
}

impl Drop for ZeroBody {
    /// Record actual destruction while original admission is still held.
    fn drop(&mut self) {
        ZST_DROPS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Exercise physical NULL, completion, cancellation, ZST and original quota recovery.
fn run_physical_cases() -> Result<(), Box<dyn StdError>> {
    let root = ByteBudget::control_bytes()?;
    let budget = ByteBudget::try_new(root + 4096)?;
    let _reset = ProbeReset;
    let factory = AtomicBool::new(false);
    begin(&budget);
    REFUSE.with(|flag| flag.set(true));
    let refused = AdmittedFuture::new(&budget, || {
        factory.store(true, Ordering::Release);
        ready([73u8; 64])
    });
    allocated();
    assert!(refused.is_none());
    assert!(!factory.load(Ordering::Acquire));
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert_eq!(FREES.load(Ordering::Relaxed), 0);
    println!("case=actual_NULL optional_refusal=PASS factory_calls=0 live_root={root}");

    begin(&budget);
    let mut ready_future = AdmittedFuture::new(&budget, || ready([73u8; 64]))
        .ok_or("same original quota did not recover")?;
    allocated();
    let size = Layout::new::<Ready<[u8; 64]>>().size();
    assert!(ByteBudget::is_same_domain(
        ready_future.allocation_budget(),
        &budget
    ));
    let mut context = Context::from_waker(Waker::noop());
    assert_eq!(
        Pin::new(&mut ready_future).poll(&mut context),
        Poll::Ready([73u8; 64])
    );
    assert_eq!(budget.used_bytes(), root + size);
    drop(ready_future);
    verify_free(&budget, "completion-keeps-credit-until-physical-free", size);

    let bytes = [73; 64];
    begin(&budget);
    let mut pending = AdmittedFuture::new(&budget, || PinnedBody {
        budget: &budget,
        bytes: &bytes,
        _pin: PhantomPinned,
    })
    .ok_or("borrowed pinned body refused")?;
    allocated();
    let size = Layout::new::<PinnedBody<'_>>().size();
    assert_eq!(ALIGN.load(Ordering::Relaxed), 128);
    assert!(Pin::new(&mut pending).poll(&mut context).is_pending());
    let address = POLLED_AT.load(Ordering::Acquire);
    assert_eq!(address, ACTIVE.load(Ordering::Acquire));
    assert_eq!(address % 128, 0);
    drop(pending);
    assert_eq!(DROPPED_AT.load(Ordering::Acquire), address);
    assert_eq!(DROP_CREDIT.load(Ordering::Acquire), root + size);
    verify_free(&budget, "borrowed-non-Unpin-aligned-cancellation", size);

    begin(&budget);
    let zero = AdmittedFuture::new(&budget, || ZeroBody).ok_or("zero future refused")?;
    OBSERVE.with(|flag| flag.set(false));
    assert_eq!(ATTEMPTS.load(Ordering::Relaxed), 0);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert_eq!(ZST_DROPS.load(Ordering::Relaxed), 0);
    drop(zero);
    assert_eq!(ZST_DROPS.load(Ordering::Relaxed), 1);
    println!("case=zero-sized-future allocations=0 destructor_calls=1 live_root={root}");

    let held = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("exact quota setup refused")?;
    let calls = AtomicUsize::new(0);
    let refused = AdmittedFuture::new(&budget, || {
        calls.fetch_add(1, Ordering::Relaxed);
        ready([0u8; 64])
    });
    assert!(refused.is_none());
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    drop(held);
    drop(AdmittedFuture::new(&budget, || ready([0u8; 64])).ok_or("quota recovery refused")?);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    ORIGINAL.store(ptr::null_mut(), Ordering::Release);
    println!("case=logical-refusal factory_calls=0 same_original_recovery=PASS");
    Ok(())
}

#[cfg(test)]
/// Exercise actual public allocation ownership without production test hooks.
mod tests {
    use super::*;
    use std::{
        error::Error as StdError,
        future::Ready,
        io::{ErrorKind as StdErrorKind, Result as StdResult},
        panic::{catch_unwind, AssertUnwindSafe},
    };

    #[test]
    /// Keep all allocator-observer cases in one test for parallel harness safety.
    fn actual_allocation_refusal_and_retirement_preserve_original_domain(
    ) -> Result<(), Box<dyn StdError>> {
        root_refusal_identity_and_last_free()?;
        run_physical_cases()?;
        factory_unwind_frees_prepared_frame_before_original_credit();
        observer_keeps_first_allocation()?;
        Ok(())
    }

    /// Additional physical allocations cannot replace the first observed address.
    fn observer_keeps_first_allocation() -> StdResult<()> {
        let root = ByteBudget::control_bytes()?;
        let budget = ByteBudget::try_new(root + 4096)?;
        let _reset = ProbeReset;
        begin(&budget);
        let first =
            AdmittedFuture::new(&budget, || ready([1u8; 64])).ok_or(StdErrorKind::OutOfMemory)?;
        let second =
            AdmittedFuture::new(&budget, || ready([2u8; 64])).ok_or(StdErrorKind::OutOfMemory)?;
        OBSERVE.with(|flag| flag.set(false));
        assert_eq!(ATTEMPTS.load(Ordering::Relaxed), 2);
        assert_ne!(ACTIVE.load(Ordering::Acquire), 0);
        drop(second);
        assert_eq!(FREES.load(Ordering::Relaxed), 0);
        drop(first);
        assert_eq!(FREES.load(Ordering::Relaxed), 1);
        assert_eq!(ACTIVE.load(Ordering::Acquire), 0);
        assert_eq!(budget.used_bytes(), root);
        Ok(())
    }

    /// Retire unpublished storage before original credit on factory panic.
    fn factory_unwind_frees_prepared_frame_before_original_credit() {
        let root28 = ByteBudget::control_bytes().expect("test root layout");
        let budget = ByteBudget::try_new(root28.checked_add(4096).expect("test quota total"))
            .expect("test budget admission");
        let _reset = ProbeReset;
        begin(&budget);
        let result = catch_unwind(AssertUnwindSafe(|| {
            AdmittedFuture::<[u8; 64]>::new(&budget, || -> Ready<[u8; 64]> {
                allocated();
                panic!("factory fixture")
            })
        }));
        OBSERVE.with(|flag| flag.set(false));
        assert!(result.is_err());
        verify_free(
            &budget,
            "factory-unwind",
            Layout::new::<Ready<[u8; 64]>>().size(),
        );
        ORIGINAL.store(ptr::null_mut(), Ordering::Release);
    }
}
