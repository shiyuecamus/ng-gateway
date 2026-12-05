//! Aggregate byte admission and leases retained by actual allocation owners.

mod text;

/// Synchronous adapters to an independently retained original byte domain.
pub mod delegate;

/// Pinned concrete future storage in the caller's original domain.
pub mod future;

/// Concrete blocking work and result storage in the original domain; scheduling stays host-owned.
pub mod blocking;

/// Original publication and allocation ownership retained by native output.
pub mod output;

/// Fixed registry storage and real runtime task cells in the original domain.
pub mod task;

use crate::allocation::{PreparedShared, Shared};
use delegate::{ByteBudgetDelegate, DelegatedBudget};
use maitake_sync::{blocking::Mutex, spin::Spinlock};
use owning_ref::OwningRef;
use std::{
    alloc::Layout,
    any::Any,
    fmt::{Debug, Formatter, Result as FmtResult},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    sync::atomic::{AtomicUsize, Ordering},
};
use triomphe::Arc as StorageArc;
use unsize::{CoerceUnsize, Coercion};

/// Opaque counters retained by one canonical budget's original allocation.
/// Exposed read-only through the original budget's state view.
#[derive(Debug)]
pub struct ByteBudgetState {
    /// Fixed total charge bound, including this root's actual shared control.
    limit: usize,
    /// Root control and every live or staged payload contribute to this total.
    used: AtomicUsize,
}

impl ByteBudgetState {
    fn charge(&self, bytes: usize) -> bool {
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|next| *next <= self.limit)
            })
            .is_ok()
    }

    /// Observe the original pinned counter without retaining another root owner.
    pub fn used_bytes(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }
}

/// Fallibly constructed original byte domain with one physical root owner.
///
/// The configured total includes root control before allocation. Its charge
/// remains nonzero while any budget, lease or native view retains the root.
/// The domain retires with that last actual allocation; a live root is never
/// reported as using zero bytes. Clone and projection allocate no new control.
#[derive(Clone)]
pub struct ByteBudget {
    owner: BudgetOwner,
}

enum Funding {
    OnDemand(ByteBudget),
    Reserved { _credit: ByteLease },
}

struct Category {
    funding: Funding,
    usage: ByteBudgetState,
}

#[derive(Clone)]
enum BudgetOwner {
    /// Typed projection and erased owner share the same pinned allocation.
    Local(OwningRef<'static, StorageArc<dyn Any + Send + Sync>, ByteBudgetState>),
    /// Retain the original counter through its thread-safe provider.
    Delegated(DelegatedBudget),
    /// Storage for the local counters is admitted by the same aggregate it charges.
    Category(Shared<Category>),
}

// Moving the handle moves only owner/projection pointers. The counter and its
// allocation remain pinned at the original address until the final owner exits.
impl Unpin for ByteBudget {}

impl Debug for ByteBudget {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("ByteBudget")
            .field("limit", &self.limit())
            .field("used", &self.used_bytes())
            .finish()
    }
}

impl ByteBudget {
    /// Exact source-bound triomphe0.1.17 root control and counter extent.
    pub fn control_bytes() -> StdResult<usize> {
        Layout::new::<AtomicUsize>()
            .extend(Layout::new::<ByteBudgetState>())
            .map(|(layout, _)| layout.pad_to_align().size())
            .map_err(|_| StdErrorKind::OutOfMemory.into())
    }

    /// Admit root control before its allocation; no unavailable std Arc factory.
    ///
    /// Limits smaller than the complete root refuse with typed OutOfMemory
    /// before the allocator. Physical NULL has the same typed failure. Callers
    /// pass their actual total policy, without silently adding a payload margin.
    pub fn try_new(limit: usize) -> StdResult<Self> {
        let root = Self::control_bytes()?;
        if limit < root {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let owner = StorageArc::try_new(ByteBudgetState {
            limit,
            used: AtomicUsize::new(root),
        })
        .map_err(|_| StdErrorKind::OutOfMemory)?
        .unsize(Coercion!(to dyn Any + Send + Sync));
        let value = OwningRef::new(owner).try_map(|state| {
            state
                .downcast_ref::<ByteBudgetState>()
                .ok_or(StdErrorKind::InvalidData)
        })?;
        Ok(Self {
            owner: BudgetOwner::Local(value),
        })
    }

    /// Create a separately capped category under this process aggregate. Every live charge
    /// must pass both limits. The category control itself remains charged to its parent
    /// through deallocation. Descendants remain subject to this category and to all of its ancestors.
    pub fn category(&self, limit: usize) -> StdResult<Self> {
        self.admit_category(limit, 0)
    }

    /// Exact shared storage used by a category's control, charged once to its original parent.
    pub fn category_control_bytes() -> StdResult<usize> {
        PreparedShared::<Category>::storage_bytes()
    }

    /// Apply a total category ceiling to payload and its control. The underlying allocation
    /// provides the parent charge, so recording its size locally does not take a second lease.
    pub fn total_category(&self, limit: usize) -> StdResult<Self> {
        self.admit_category(limit, Self::category_control_bytes()?)
    }

    fn admit_category(&self, limit: usize, initial_use: usize) -> StdResult<Self> {
        if limit == 0 || limit > isize::MAX as usize {
            return Err(StdErrorKind::InvalidInput.into());
        }
        if limit < initial_use {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let owner = Shared::try_new(self, || Category {
            funding: Funding::OnDemand(self.clone()),
            usage: ByteBudgetState {
                limit,
                used: AtomicUsize::new(initial_use),
            },
        })?;
        Ok(Self {
            owner: BudgetOwner::Category(owner),
        })
    }

    /// Reserve the full ceiling up front for control or repair that must remain available
    /// while unrelated categories saturate. The last original owner returns this reservation.
    pub fn reserved_category(&self, limit: usize) -> StdResult<Self> {
        if limit == 0 {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let credit = self.reserve(limit).ok_or(StdErrorKind::OutOfMemory)?;
        let owner = Shared::try_new(self, || Category {
            funding: Funding::Reserved { _credit: credit },
            usage: ByteBudgetState {
                limit,
                used: AtomicUsize::new(0),
            },
        })?;
        Ok(Self {
            owner: BudgetOwner::Category(owner),
        })
    }

    /// Retain a delegated domain and admit the actual local ownership controls.
    pub fn from_delegate(delegate: impl ByteBudgetDelegate) -> StdResult<Self> {
        Ok(Self {
            owner: BudgetOwner::Delegated(DelegatedBudget::new(delegate)?),
        })
    }

    /// Borrow the pinned direct counter for local allocation instrumentation.
    pub fn local_state(&self) -> Option<&ByteBudgetState> {
        match &self.owner {
            BudgetOwner::Local(value) => Some(value),
            BudgetOwner::Delegated(_) => None,
            BudgetOwner::Category(value) => Some(&value.usage),
        }
    }

    /// Maximum total byte charge across this original domain.
    pub fn limit(&self) -> usize {
        match &self.owner {
            BudgetOwner::Local(value) => value.limit,
            BudgetOwner::Delegated(value) => value.usage().0,
            BudgetOwner::Category(value) => value.usage.limit,
        }
    }

    /// Root control plus all live or staged charges in this domain.
    pub fn used_bytes(&self) -> usize {
        match &self.owner {
            BudgetOwner::Local(value) => value.used_bytes(),
            BudgetOwner::Delegated(value) => value.usage().1,
            BudgetOwner::Category(value) => value.usage.used_bytes(),
        }
    }

    /// Compare actual original allocations, never equal numeric limits.
    pub fn is_same_domain(&self, other: &Self) -> bool {
        match (&self.owner, &other.owner) {
            (BudgetOwner::Local(left), BudgetOwner::Local(right)) => {
                StorageArc::ptr_eq(left.as_owner(), right.as_owner())
            }
            (BudgetOwner::Delegated(left), BudgetOwner::Delegated(right)) => {
                left.same_domain(right)
            }
            (BudgetOwner::Category(left), BudgetOwner::Category(right)) => {
                Shared::ptr_eq(left, right)
            }
            _ => false,
        }
    }

    /// Reserve before allocating or retaining another actual owned payload.
    pub fn reserve(&self, bytes: usize) -> Option<ByteLease> {
        self.charge(bytes).then(|| ByteLease {
            owner: self.clone(),
            bytes,
        })
    }

    fn charge(&self, bytes: usize) -> bool {
        match &self.owner {
            BudgetOwner::Local(value) => value.charge(bytes),
            BudgetOwner::Category(value) => {
                if !value.usage.charge(bytes) {
                    return false;
                }
                if let Funding::OnDemand(parent) = &value.funding {
                    if !parent.charge(bytes) {
                        value.usage.used.fetch_sub(bytes, Ordering::AcqRel);
                        return false;
                    }
                }
                true
            }
            BudgetOwner::Delegated(value) => value.reserve(bytes),
        }
    }

    fn relinquish(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        match &self.owner {
            BudgetOwner::Local(value) => {
                value.used.fetch_sub(bytes, Ordering::AcqRel);
            }
            BudgetOwner::Delegated(value) => value.relinquish(bytes),
            BudgetOwner::Category(value) => {
                value.usage.used.fetch_sub(bytes, Ordering::AcqRel);
                if let Funding::OnDemand(parent) = &value.funding {
                    parent.relinquish(bytes);
                }
            }
        }
    }
}

/// RAII ownership of one exact byte charge.
#[derive(Debug)]
pub struct ByteLease {
    /// Keep the original domain alive through the final actual allocation owner.
    owner: ByteBudget,
    /// Exact retained charge; growth and release never wrap arithmetic.
    bytes: usize,
}

impl ByteLease {
    /// Capture a byte domain without allocating or reserving unused storage.
    pub fn new(owner: ByteBudget) -> Self {
        Self { owner, bytes: 0 }
    }

    /// Borrow this lease's original domain without duplicating a separate owner field.
    pub fn budget(&self) -> &ByteBudget {
        &self.owner
    }

    /// Compare the actual admission domain rather than an equivalent numeric limit.
    pub fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        self.owner.is_same_domain(budget)
    }

    /// Exact bytes held until this lease is dropped.
    pub const fn bytes(&self) -> usize {
        self.bytes
    }

    /// Extend this exact owner's charge before retaining more staged bytes.
    pub fn grow(&mut self, additional: usize) -> bool {
        if additional == 0 {
            return true;
        }
        let Some(next) = self.bytes.checked_add(additional) else {
            return false;
        };
        if !self.owner.charge(additional) {
            return false;
        }
        self.bytes = next;
        true
    }

    /// Combine two live charges from the same original domain without releasing credit.
    pub fn merge(&mut self, other: &mut Self) -> bool {
        if !self.owner.is_same_domain(&other.owner) {
            return false;
        }
        let Some(bytes) = self.bytes.checked_add(other.bytes) else {
            return false;
        };
        self.bytes = bytes;
        other.bytes = 0;
        true
    }

    /// Transfer a disjoint part of this charge without releasing aggregate credit.
    pub fn split(&mut self, bytes: usize) -> Option<Self> {
        let remaining = self.bytes.checked_sub(bytes)?;
        self.bytes = remaining;
        Some(Self {
            owner: self.owner.clone(),
            bytes,
        })
    }

    /// Return credit only after the corresponding owned allocation has been destroyed.
    pub fn shrink_to(&mut self, bytes: usize) -> bool {
        let Some(released) = self.bytes.checked_sub(bytes) else {
            return false;
        };
        if released == 0 {
            return true;
        }
        self.bytes = bytes;
        self.owner.relinquish(released);
        true
    }
}

impl Drop for ByteLease {
    fn drop(&mut self) {
        self.owner.relinquish(self.bytes);
    }
}

/// One shared payload receipt can admit later receiving-owner storage before allocation.
/// The inline lock protects only checked counter updates, without a native mutex allocation.
/// The original ByteBudget remains the sole counter.
#[derive(Debug)]
pub struct DataLease {
    original: ByteBudget,
    credit: Mutex<ByteLease, Spinlock>,
}

impl From<ByteLease> for DataLease {
    fn from(credit: ByteLease) -> Self {
        Self {
            original: credit.budget().clone(),
            credit: Mutex::new_with_raw_mutex(credit, Spinlock::new()),
        }
    }
}

impl DataLease {
    /// Transfer an already live original-domain receipt without returning its charge.
    pub fn merge(&self, other: &mut ByteLease) -> StdResult<()> {
        let mut credit = self.credit.lock();
        if credit.merge(other) {
            Ok(())
        } else {
            Err(StdErrorKind::InvalidInput.into())
        }
    }
    /// Borrow the same original domain without locking or constructing a new authority.
    pub fn budget(&self) -> &ByteBudget {
        &self.original
    }

    /// Numeric equality never authorizes a transfer from another original source.
    pub fn is_admitted_by(&self, original: &ByteBudget) -> bool {
        self.original.is_same_domain(original)
    }

    /// Admit additional actual storage while all existing aliases retain earlier credit.
    /// New working/storage credit stays until the final actual receiving owner retires.
    pub fn grow(&self, bytes: usize) -> StdResult<()> {
        let mut credit = self.credit.lock();
        if credit.grow(bytes) {
            Ok(())
        } else {
            Err(StdErrorKind::OutOfMemory.into())
        }
    }

    /// Observe this shared receipt's retained charge without inventing another byte count.
    pub fn bytes(&self) -> usize {
        self.credit.lock().bytes()
    }
}

/// Original-domain host ownership of actual native thread joins.
pub mod native;
