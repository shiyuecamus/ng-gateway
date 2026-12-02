//! Physical allocation observations for the actual Core reservation and SDK caller.

use super::{Authority, ByteBudget, Context, CreditMutex, Reservation, Spinlock};
use ng_gateway_sdk::capability::ResponseReservation;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::{Cell, RefCell},
    future::Future,
    marker::PhantomData,
    ptr,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

#[derive(Clone, Copy)]
struct Allocation {
    pointer: usize,
    size: usize,
    used: usize,
    freed: bool,
    operation: &'static str,
}
impl Allocation {
    const EMPTY: Self = Self {
        pointer: 0,
        size: 0,
        used: 0,
        freed: false,
        operation: "unclassified",
    };
}
#[derive(Clone, Copy)]
struct Observation {
    active: bool,
    count: usize,
    fail: usize,
    filter: usize,
    allocations: [Allocation; 16],
}
impl Observation {
    const EMPTY: Self = Self {
        active: false,
        count: 0,
        fail: 0,
        filter: 0,
        allocations: [Allocation::EMPTY; 16],
    };
}
thread_local! {
    static OBSERVATION: Cell<Observation> = const { Cell::new(Observation::EMPTY) };
    static ORIGINAL: RefCell<Option<ByteBudget>> = const { RefCell::new(None) };
    static PHASE: Cell<&'static str> = const { Cell::new("unclassified") };
}

/// Restore the previous synchronous observation label without allocating.
pub(crate) struct Phase(&'static str);

impl Drop for Phase {
    fn drop(&mut self) {
        let _ = PHASE.try_with(|slot| slot.set(self.0));
    }
}

/// Attribute the current synchronous operation; callers keep the guard through its real drop.
pub(crate) fn phase(label: &'static str) -> Phase {
    Phase(PHASE.with(|slot| slot.replace(label)))
}

/// Tag only the original future's poll, never unrelated work after a Pending return.
pub(crate) async fn in_phase<T>(label: &'static str, work: impl Future<Output = T>) -> T {
    let mut work = std::pin::pin!(work);
    std::future::poll_fn(|context| {
        let _phase = phase(label);
        work.as_mut().poll(context)
    })
    .await
}

struct Observer;
// SAFETY: Normal requests forward exact System pointer/Layout pairs. Only an
// explicitly selected request on the disposable probe thread may return NULL.
unsafe impl GlobalAlloc for Observer {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let (ordinal, fail) = OBSERVATION
            .try_with(|cell| {
                let mut state = cell.get();
                if !state.active || (state.filter != 0 && state.filter != layout.size()) {
                    return (0, false);
                }
                state.count = state.count.saturating_add(1);
                let ordinal = state.count;
                if ordinal <= state.allocations.len() {
                    // A live original reference, never a copied counter or raw TLS address.
                    let used = ORIGINAL
                        .try_with(|root| {
                            let root = root.try_borrow().ok()?;
                            let original = root.as_ref()?.local_state()?;
                            Some(original.used_bytes())
                        })
                        .ok()
                        .flatten()
                        .unwrap_or(0);
                    state.allocations[ordinal - 1] = Allocation {
                        size: layout.size(),
                        used,
                        operation: PHASE.try_with(Cell::get).unwrap_or("phase-unavailable"),
                        ..Allocation::EMPTY
                    };
                }
                cell.set(state);
                (ordinal, ordinal == state.fail)
            })
            .unwrap_or((0, false));
        if fail {
            return ptr::null_mut();
        }
        // SAFETY: The allocator caller supplies a valid nonzero layout.
        let pointer = unsafe { System.alloc(layout) };
        if ordinal != 0 {
            let _ = OBSERVATION.try_with(|cell| {
                let mut state = cell.get();
                if ordinal <= state.allocations.len() {
                    state.allocations[ordinal - 1].pointer = pointer as usize;
                }
                cell.set(state);
            });
        }
        pointer
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        let _ = OBSERVATION.try_with(|cell| {
            let mut state = cell.get();
            for allocation in &mut state.allocations {
                if allocation.pointer == pointer as usize && !allocation.freed {
                    allocation.freed = true;
                }
            }
            cell.set(state);
        });
        // SAFETY: The live pointer and exact layout originated from System.
        unsafe { System.dealloc(pointer, layout) };
    }
}
#[global_allocator]
static ALLOCATOR: Observer = Observer;

/// Retain the pre-admitted response and operation slot through the last SDK byte alias.
#[test]
fn real_core_reservation_and_sdk_response_outlive_the_last_alias(
) -> Result<(), Box<dyn std::error::Error>> {
    let root_bytes = ByteBudget::control_bytes()?;
    let budget = ByteBudget::try_new(root_bytes.checked_add(4096).expect("test quota total"))
        .expect("test budget admission");
    let initial_used = budget.used_bytes();
    let sdk = ng_gateway_native::budget::HostBudgetProvider::retained_sdk(&budget)?;
    let sdk_control = budget.used_bytes() - initial_used;
    let request_bytes = 32;
    let response_limit = 128;
    let reserved_bytes = request_bytes + response_limit;
    let count = Arc::new(Semaphore::new(1));
    let reservation = Arc::new(Reservation {
        _count: Arc::clone(&count).try_acquire_owned()?,
        bytes: CreditMutex::new_with_raw_mutex(
            sdk.reserve(reserved_bytes)
                .ok_or("original credit refused")?,
            Spinlock::new(),
        ),
        budget: sdk.clone(),
        request_bytes,
        response_limit,
        telemetry: Arc::new(super::quota::Telemetry::new()),
    });
    let authority = Authority::new(sdk)?;
    let grant: Arc<dyn ResponseReservation> =
        Arc::clone(&reservation) as Arc<dyn ResponseReservation>;
    let context = Context::new(Instant::now() + Duration::from_secs(5), authority, grant)?;
    let pressure = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("remaining test capacity refused")?;
    let observation = Window::open(&budget, 0, 0);
    let response = context.respond(&());
    observation.pause();
    let bytes = bytes::Bytes::from(response?);
    let alias = bytes.clone();
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(pressure);
    drop(bytes);
    drop(context);
    drop(reservation);
    assert_eq!(alias.as_ref(), b"null");
    assert_eq!(count.available_permits(), 0);
    assert_eq!(
        budget.used_bytes(),
        initial_used + sdk_control + reserved_bytes
    );
    drop(alias);
    assert_eq!(count.available_permits(), 1);
    assert_eq!(budget.used_bytes(), initial_used);

    // Keep the allocation trace for diagnostics without asserting private control-block layout.
    let observation = observation.finish();
    for (index, allocation) in observation
        .allocations
        .iter()
        .take(observation.count)
        .enumerate()
    {
        eprintln!(
            "ACTUAL_CORE_SDK_COLD_ALLOCATION ordinal={} size={} original_used={} freed={}",
            index + 1,
            allocation.size,
            allocation.used,
            allocation.freed
        );
    }
    Ok(())
}

/// Keep the exact owned original in this thread's observation scope.
pub(crate) struct Window {
    _thread: PhantomData<Rc<()>>,
}

impl Window {
    fn open(budget: &ByteBudget, fail: usize, filter: usize) -> Self {
        assert!(
            budget.local_state().is_some(),
            "allocation observation requires a local budget"
        );
        ORIGINAL.with(|root| {
            let mut root = root.borrow_mut();
            assert!(root.is_none(), "allocation observation windows cannot nest");
            *root = Some(budget.clone());
        });
        OBSERVATION.with(|cell| {
            cell.set(Observation {
                active: true,
                fail,
                filter,
                ..Observation::EMPTY
            });
        });
        Self {
            _thread: PhantomData,
        }
    }

    /// Stop recording allocations but keep observing retirements of tracked addresses.
    fn pause(&self) {
        OBSERVATION.with(|cell| {
            let mut state = cell.get();
            state.active = false;
            cell.set(state);
        });
    }

    fn finish(self) -> Observation {
        OBSERVATION.with(|cell| cell.replace(Observation::EMPTY))
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = OBSERVATION.try_with(|cell| cell.set(Observation::EMPTY));
        let original = ORIGINAL.try_with(|owner| owner.borrow_mut().take());
        drop(original);
    }
}

/// Keep observation thread-local; setup and other concurrently running tests are untouched.
pub(crate) fn begin_host(budget: &ByteBudget, fail: usize) -> Window {
    Window::open(budget, fail, 64)
}

/// Inspect only synchronous query-future construction, without filtering layout sizes.
pub(crate) fn begin_query_factory(budget: &ByteBudget) -> Window {
    Window::open(budget, 0, 0)
}

/// Observe actual native future construction without creating erased heap storage.
pub(crate) fn end_query_factory(window: Window, layout: Layout) -> usize {
    let state = window.finish();
    assert!(
        state.count <= state.allocations.len(),
        "query factory observer capacity exceeded"
    );
    for (index, allocation) in state.allocations.iter().take(state.count).enumerate() {
        eprintln!(
            "ACTUAL_QUERY_FACTORY ordinal={} size={} original_used={} operation={}",
            index + 1,
            allocation.size,
            allocation.used,
            allocation.operation
        );
    }
    eprintln!(
        "ACTUAL_QUERY_CONCRETE_FUTURE size={} alignment={} factory_allocations={}",
        layout.size(),
        layout.align(),
        state.count
    );
    state.count
}

/// End the actual host window before formatting evidence or retiring fixture infrastructure.
pub(crate) fn end_host(window: Window, phase: &str) -> usize {
    let state = window.finish();
    for (index, allocation) in state.allocations.iter().take(state.count).enumerate() {
        eprintln!(
            "ACTUAL_HOST_COLD64 phase={phase} ordinal={} size={} original_used={} operation={}",
            index + 1,
            allocation.size,
            allocation.used,
            allocation.operation,
        );
    }
    assert!(
        state.count <= state.allocations.len(),
        "observer capacity exceeded"
    );
    state.count
}

#[cfg(panic = "unwind")]
#[test]
fn observer_retires_on_unwind() -> Result<(), Box<dyn std::error::Error>> {
    let budget = ByteBudget::try_new(4096)?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _window = begin_host(&budget, 0);
        std::panic::resume_unwind(Box::new("retire allocation observer"));
    }));
    // Keep the real original live and reset any stale state before asserting.
    let after = OBSERVATION.with(|cell| cell.replace(Observation::EMPTY));
    assert!(result.is_err());
    assert!(!after.active);
    assert!(ORIGINAL.with(|root| root.borrow().is_none()));
    let next = begin_query_factory(&budget).finish();
    assert_eq!(next.count, 0);
    Ok(())
}
