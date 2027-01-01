//! Physical allocation observations for the actual Core reservation and SDK caller.

use super::{Authority, ByteBudget, Context, CreditMutex, Reservation, Spinlock};
use crate::{
    capability::{quota::Telemetry, CapabilityOwner},
    southward::index::RuntimeIndex,
};
use bytes::Bytes;
use ng_gateway_native::{budget::HostBudgetProvider, engineering_heap::WorkerAllocator};
use ng_gateway_sdk::capability::ResponseReservation;
#[cfg(panic = "unwind")]
use std::panic;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::{Cell, RefCell},
    error::Error as StdError,
    marker::PhantomData,
    mem,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{RwLock, Semaphore};

#[derive(Clone, Copy)]
struct Allocation {
    pointer: usize,
    size: usize,
    used: usize,
    freed: bool,
}
impl Allocation {
    const EMPTY: Self = Self {
        pointer: 0,
        size: 0,
        used: 0,
        freed: false,
    };
}
#[derive(Clone, Copy)]
struct Observation {
    active: bool,
    count: usize,
    filter: usize,
    allocations: [Allocation; 16],
}
impl Observation {
    const EMPTY: Self = Self {
        active: false,
        count: 0,
        filter: 0,
        allocations: [Allocation::EMPTY; 16],
    };
}
thread_local! {
    static OBSERVATION: Cell<Observation> = const { Cell::new(Observation::EMPTY) };
    static ORIGINAL: RefCell<Option<ByteBudget>> = const { RefCell::new(None) };
}

pub(crate) struct Observer;
// SAFETY: The synchronous test observer forwards the original pointer and
// Layout to System. Its fixed thread-local accounting never allocates.
unsafe impl GlobalAlloc for Observer {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ordinal = OBSERVATION
            .try_with(|cell| {
                let mut state = cell.get();
                if !state.active || (state.filter != 0 && state.filter != layout.size()) {
                    return 0;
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
                        ..Allocation::EMPTY
                    };
                }
                cell.set(state);
                ordinal
            })
            .unwrap_or(0);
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
pub(crate) static ALLOCATOR: WorkerAllocator<Observer> = WorkerAllocator::new(Observer);

/// Retain the pre-admitted response and operation slot through the last SDK byte alias.
#[test]
fn real_core_reservation_and_sdk_response_outlive_the_last_alias() -> Result<(), Box<dyn StdError>>
{
    let root_bytes = ByteBudget::control_bytes()?;
    let budget = ByteBudget::try_new(root_bytes.checked_add(4096).expect("test quota total"))
        .expect("test budget admission");
    let initial_used = budget.used_bytes();
    let sdk = HostBudgetProvider::retained_sdk(&budget)?;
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
        telemetry: Arc::new(Telemetry::new()),
    });
    let authority = Authority::new(sdk)?;
    let grant: Arc<dyn ResponseReservation> =
        Arc::clone(&reservation) as Arc<dyn ResponseReservation>;
    let context = Context::new(Instant::now() + Duration::from_secs(5), authority, grant)?;
    let pressure = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("remaining test capacity refused")?;
    let observation = Window::open(&budget, 0);
    let response = context.respond(&());
    observation.pause();
    let bytes = Bytes::from(response?);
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

    observation.verify();
    Ok(())
}

/// Keep the exact owned original in this thread's observation scope.
pub(crate) struct Window {
    _thread: PhantomData<Rc<()>>,
}

impl Window {
    fn open(budget: &ByteBudget, filter: usize) -> Self {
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

    /// Observe the original admission domain only on the test executor thread.
    pub(crate) fn host(owner: &CapabilityOwner) -> Self {
        Self::open(&owner.bytes, 64)
    }

    /// Query construction may allocate storage of any layout.
    pub(crate) fn query(owner: &CapabilityOwner) -> Self {
        Self::open(&owner.bytes, 0)
    }

    /// Inspect the recorded requests only after stopping the allocator callbacks.
    pub(crate) fn verify(self) {
        let limit = ORIGINAL.with(|root| root.borrow().as_ref().expect("active budget").limit());
        let state = self.finish();
        assert!(
            state.count <= state.allocations.len(),
            "observer capacity exceeded"
        );
        for entry in &state.allocations[..state.count] {
            assert_ne!(entry.pointer, 0);
            assert!(entry.size > 0 && entry.used <= limit);
            if state.filter != 0 {
                assert_eq!(entry.size, state.filter);
            }
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = OBSERVATION.try_with(|cell| cell.set(Observation::EMPTY));
        let original = ORIGINAL.try_with(|owner| owner.borrow_mut().take());
        drop(original);
    }
}

#[cfg(panic = "unwind")]
#[test]
fn observer_retires_on_unwind() -> Result<(), Box<dyn StdError>> {
    let budget = ByteBudget::try_new(4096)?;
    let result = panic::catch_unwind(panic::AssertUnwindSafe(|| {
        let _window = Window::open(&budget, 64);
        panic::resume_unwind(Box::new("retire allocation observer"));
    }));
    // Keep the real original live and reset any stale state before asserting.
    let after = OBSERVATION.with(|cell| cell.replace(Observation::EMPTY));
    assert!(result.is_err());
    assert!(!after.active);
    assert!(ORIGINAL.with(|root| root.borrow().is_none()));
    let next = Window::open(&budget, 0).finish();
    assert_eq!(next.count, 0);
    Ok(())
}

/// Observe actual System deallocations with the existing private probe.
/// Warm each key first so a retained map bucket is not confused with a gate.
#[test]
fn idle_channel_gates_leave_no_owned_allocation_after_the_last_waiter(
) -> Result<(), Box<dyn StdError>> {
    let budget = ByteBudget::try_new(1024)?;
    let index = RuntimeIndex::default();
    let mut total = 0;
    for id in 1..=1024 {
        drop(index.channel_gate(id));
        let observation = Window::open(&budget, 0);
        let gate = index.channel_gate(id);
        let alias = index.channel_gate(id);
        let held = gate.try_write_owned()?;
        assert!(alias.try_read().is_err());
        drop(alias);
        drop(held);
        let actual = observation.finish();
        assert!((1..=actual.allocations.len()).contains(&actual.count));
        for allocation in &actual.allocations[..actual.count] {
            assert!(
                allocation.pointer != 0 && allocation.freed,
                "retained gate for {id}"
            );
            total += allocation.size;
        }
    }
    assert!(total >= 1024 * mem::size_of::<RwLock<()>>());
    Ok(())
}
