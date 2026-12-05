//! Original byte credit for allocations owned inside the SDK image.
#![forbid(unsafe_code)]

pub mod future;
pub mod task;
mod text;

use crate::ffi::budget::HostBudget;
use maitake_sync::{blocking::Mutex, spin::Spinlock};
use std::{
    alloc::Layout,
    fmt::{Debug, Formatter, Result as FmtResult},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    sync::atomic::{AtomicUsize, Ordering},
};
use triomphe::{Arc, UniqueArc};

/// Local counters used by a directly constructed SDK budget.
#[derive(Debug)]
pub struct ByteBudgetState {
    limit: usize,
    used: AtomicUsize,
}

impl ByteBudgetState {
    /// Observe the original charge without retaining another owner.
    pub fn used_bytes(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }
}

struct HostControl {
    budget: Option<HostBudget>,
    charge: u64,
}

impl HostControl {
    fn original(&self) -> &HostBudget {
        match self.budget.as_ref() {
            Some(budget) => budget,
            None => unreachable!("a live host budget owns its native callback context"),
        }
    }

    fn return_credit(budget: &HostBudget, bytes: u64) {
        if let Err(error) = budget.return_credit(bytes) {
            tracing::error!(%error, bytes, "native host refused original byte credit");
        }
    }
}

#[derive(Clone)]
enum Owner {
    Local(Arc<ByteBudgetState>),
    Host(Arc<HostControl>),
}

/// A cloneable SDK view of one original byte domain.
#[derive(Clone)]
pub struct ByteBudget(Option<Owner>);

impl ByteBudget {
    /// Exact Arc control and counter size of a directly constructed SDK budget.
    pub fn control_bytes() -> StdResult<usize> {
        let (layout, _) = Layout::new::<AtomicUsize>()
            .extend(Layout::new::<ByteBudgetState>())
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        Ok(layout.pad_to_align().size())
    }

    /// Construct a standalone byte domain and admit its own counter before allocation.
    pub fn try_new(limit: usize) -> StdResult<Self> {
        let used = Self::control_bytes()?;
        if limit < used {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let owner = Arc::try_new(ByteBudgetState {
            limit,
            used: AtomicUsize::new(used),
        })
        .map_err(|_| StdErrorKind::OutOfMemory)?;
        Ok(Self(Some(Owner::Local(owner))))
    }

    /// Retain one native host domain and charge its complete local control before allocating.
    pub fn from_host(budget: HostBudget) -> StdResult<Self> {
        let (layout, _) = Layout::new::<AtomicUsize>()
            .extend(Layout::new::<HostControl>())
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        let charge =
            u64::try_from(layout.pad_to_align().size()).map_err(|_| StdErrorKind::OutOfMemory)?;
        budget
            .charge(charge)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        let mut owner = match UniqueArc::try_new(HostControl {
            budget: None,
            charge,
        }) {
            Ok(owner) => owner,
            Err(_) => {
                HostControl::return_credit(&budget, charge);
                return Err(StdErrorKind::OutOfMemory.into());
            }
        };
        owner.budget = Some(budget);
        Ok(Self(Some(Owner::Host(owner.shareable()))))
    }

    fn owner(&self) -> &Owner {
        match self.0.as_ref() {
            Some(owner) => owner,
            None => unreachable!("a live SDK byte budget has its original owner"),
        }
    }

    /// Borrow the directly owned counter for allocation instrumentation.
    pub fn local_state(&self) -> Option<&ByteBudgetState> {
        match self.owner() {
            Owner::Local(state) => Some(state),
            Owner::Host(_) => None,
        }
    }

    /// Maximum total byte charge across this original domain.
    pub fn limit(&self) -> usize {
        match self.owner() {
            Owner::Local(state) => state.limit,
            Owner::Host(state) => {
                usize::try_from(state.original().usage().limit).unwrap_or_default()
            }
        }
    }

    /// Current original charge, including the root and every retained allocation.
    pub fn used_bytes(&self) -> usize {
        match self.owner() {
            Owner::Local(state) => state.used_bytes(),
            Owner::Host(state) => {
                usize::try_from(state.original().usage().used).unwrap_or(usize::MAX)
            }
        }
    }

    /// Compare actual original owners before transferring retained credit.
    pub fn is_same_domain(&self, other: &Self) -> bool {
        match (self.owner(), other.owner()) {
            (Owner::Local(left), Owner::Local(right)) => Arc::ptr_eq(left, right),
            (Owner::Host(left), Owner::Host(right)) => {
                left.original().same_domain(right.original())
            }
            _ => false,
        }
    }

    /// Reserve capacity in the original domain before allocating SDK backing.
    pub fn reserve(&self, bytes: usize) -> Option<ByteLease> {
        self.charge(bytes).then(|| ByteLease {
            owner: self.clone(),
            bytes,
        })
    }

    fn charge(&self, bytes: usize) -> bool {
        match self.owner() {
            Owner::Local(state) => state
                .used
                .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                    used.checked_add(bytes).filter(|next| *next <= state.limit)
                })
                .is_ok(),
            Owner::Host(state) => {
                u64::try_from(bytes).is_ok_and(|bytes| state.original().charge(bytes).is_ok())
            }
        }
    }

    fn relinquish(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        match self.owner() {
            Owner::Local(state) => {
                state.used.fetch_sub(bytes, Ordering::AcqRel);
            }
            Owner::Host(state) => HostControl::return_credit(state.original(), bytes as u64),
        }
    }
}

impl Debug for ByteBudget {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("ByteBudget")
            .field("limit", &self.limit())
            .field("used", &self.used_bytes())
            .finish()
    }
}

impl Drop for ByteBudget {
    fn drop(&mut self) {
        let Some(Owner::Host(owner)) = self.0.take() else {
            return;
        };
        if let Some(mut control) = Arc::into_unique(owner) {
            let charge = control.charge;
            let budget = control.budget.take();
            drop(control);
            if let Some(budget) = budget {
                HostControl::return_credit(&budget, charge);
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
