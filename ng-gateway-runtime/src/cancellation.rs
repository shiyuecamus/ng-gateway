//! Admitted operation scopes and original external cancellation authority.

#[cfg(test)]
use crate::cancellation::retirement_order_tests::Kind;
use crate::{admission::ByteBudget, allocation::Shared};
use maitake_sync::{spin::Spinlock, WaitQueue};
#[cfg(test)]
use std::ptr;
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    sync::atomic::{AtomicBool, Ordering},
};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// Cancellation admission failure before another shared owner can be allocated.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum CancellationError {
    /// The original aggregate byte domain cannot admit another cancellation owner.
    #[error("cancellation state exceeds its original byte admission")]
    Capacity,
    /// A native request is already the leaf of its original collection attempt.
    #[error("native request cancellation cannot create another request")]
    NestedRequest,
    /// An operation or native leaf cannot become another operation's authority.
    #[error("cancellation scope requires an original authority parent")]
    NestedScope,
    /// Only an original operation scope can create one native work tier.
    #[error("native work requires an original operation scope")]
    InvalidWorkParent,
}

/// One terminal signal; waiters live inside their own futures rather than a child table.
struct Signal {
    /// Project-owned terminal state is independent of notification-list removal.
    cancelled: AtomicBool,
    /// Explicit inline locking avoids lazy operating-system mutex allocation.
    /// Waiter registrations remain inside their already admitted futures.
    changed: WaitQueue<Spinlock>,
}

impl Default for Signal {
    fn default() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            changed: WaitQueue::new_with_raw_mutex(Spinlock::new()),
        }
    }
}

impl Signal {
    /// Publish before waking every current waiter; repeated cancellation is harmless.
    fn cancel(&self) {
        if !self.cancelled.swap(true, Ordering::AcqRel) {
            self.changed.wake_all();
        }
    }

    /// Cancellation stays terminal even after every registered waiter departs.
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Register before checking the terminal flag so cancellation cannot lose a wakeup.
    async fn cancelled(&self) {
        let changed = self.changed.wait();
        if !self.is_cancelled() {
            // wake_all also covers a future created before its first poll.
            let _notified = changed.await;
        }
    }
}

/// One admitted process or session root has no parent or cancellation child table.
struct AuthorityState {
    /// Monotonic root cancellation is independent of operation lifetimes.
    signal: Signal,
    /// Root requests retain their exact original byte admission domain.
    budget: ByteBudget,
}

/// A byte-admitted process/session root, distinct from an operation or external token.
#[derive(Clone)]
pub struct Authority {
    /// Every retained operation keeps the original root and its physical receipt alive.
    state: Shared<AuthorityState>,
}

impl Authority {
    /// Admit the complete root before constructing its signal or private controls.
    pub fn new(budget: ByteBudget) -> Result<Self, CancellationError> {
        let state = Shared::try_new(&budget, || AuthorityState {
            signal: Signal::default(),
            budget: budget.clone(),
        })
        .map_err(|_| CancellationError::Capacity)?;
        Ok(Self { state })
    }

    /// Revoke this original process/session authority and all observing operations.
    pub fn cancel(&self) {
        self.state.signal.cancel();
    }

    /// Read original revocation without touching an external token or allocating.
    pub fn is_cancelled(&self) -> bool {
        self.state.signal.is_cancelled()
    }

    /// Actual root signal/control charge retained until its final physical owner.
    pub fn retained_bytes(&self) -> usize {
        self.state.retained_bytes()
    }

    /// Wait on this exact root without creating a child entry or renewing authority.
    pub async fn cancelled(&self) {
        self.state.signal.cancelled().await;
    }
}

impl Debug for Authority {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("Authority")
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

/// A fixed original authority edge cannot grow into an operation hierarchy.
enum Parent {
    /// Existing external protocol authority retains its own lifecycle policy.
    External(CancellationToken),
    /// A separately admitted root has no further parent.
    Authority(Shared<AuthorityState>),
}

impl Parent {
    /// Observe original revocation without allocating a child entry.
    fn is_cancelled(&self) -> bool {
        match self {
            Self::External(token) => token.is_cancelled(),
            Self::Authority(state) => state.signal.is_cancelled(),
        }
    }

    /// Wait on the root itself, preserving its real last-owner lifetime.
    async fn cancelled(&self) {
        match self {
            Self::External(token) => token.cancelled().await,
            Self::Authority(state) => state.signal.cancelled().await,
        }
    }
}

/// One local operation observes its original authority without registering a child.
struct ScopeState {
    /// Standalone scopes allocate no parent; admitted roots remain separately owned.
    parent: Option<Parent>,
    /// Independent cancellation of this original operation.
    signal: Signal,
    /// The same aggregate domain admits every immediate native subrequest.
    budget: ByteBudget,
}

impl ScopeState {
    /// Keep an optional external authority and this local signal independent.
    fn is_cancelled(&self) -> bool {
        self.signal.is_cancelled() || self.parent.as_ref().is_some_and(Parent::is_cancelled)
    }

    /// A parent stop and local cancellation wake every original operation waiter.
    async fn cancelled(&self) {
        if let Some(parent) = &self.parent {
            tokio::select! {
                biased;
                _ = parent.cancelled() => {},
                _ = self.signal.cancelled() => {},
            }
        } else {
            self.signal.cancelled().await;
        }
    }
}

/// One joined native driver work scope retains its original operation.
struct WorkState {
    /// Retain the exact original attempt until this native request retires.
    parent: Shared<ScopeState>,
    /// Dropping a native waiter revokes only this subrequest.
    signal: Signal,
}

impl WorkState {
    /// A local native stop never cancels the original operation upstream.
    fn is_cancelled(&self) -> bool {
        self.signal.is_cancelled() || self.parent.is_cancelled()
    }

    /// Both the operation and this native work scope wake its request leaves.
    async fn cancelled(&self) {
        tokio::select! {
            biased;
            _ = self.parent.cancelled() => {},
            _ = self.signal.cancelled() => {},
        }
    }
}

/// Only an operation or its single native work tier can own a protocol request.
enum RequestParent {
    /// Collection requests may descend directly from an admitted attempt.
    Scope(Shared<ScopeState>),
    /// SDK driver work may contain separately cancelled native protocol exchanges.
    Work(Shared<WorkState>),
}

impl RequestParent {
    /// Every actual request continues to use its original operation domain.
    fn budget(&self) -> &ByteBudget {
        match self {
            Self::Scope(parent) => &parent.budget,
            Self::Work(parent) => &parent.parent.budget,
        }
    }

    /// Preserve the concrete original operation and optional native work revocation.
    fn is_cancelled(&self) -> bool {
        match self {
            Self::Scope(parent) => parent.is_cancelled(),
            Self::Work(parent) => parent.is_cancelled(),
        }
    }

    /// This fixed edge cannot recursively form another request hierarchy.
    async fn cancelled(&self) {
        match self {
            Self::Scope(parent) => parent.cancelled().await,
            Self::Work(parent) => parent.cancelled().await,
        }
    }
}

/// A real native protocol request is the final, independently cancelled leaf.
struct RequestState {
    /// The original domain and authority stay live through actual request retirement.
    parent: RequestParent,
    /// Caller departure revokes this exchange without revoking its live SDK context.
    signal: Signal,
}

/// Origin of one original cancellation authority.
#[derive(Clone)]
enum Source {
    /// Existing lifecycle/control signals keep their original authority and behavior.
    External(CancellationToken),
    /// Exactly one admitted root per original process/session authority.
    Authority(Shared<AuthorityState>),
    /// Exactly one separately admitted local signal per operation scope.
    Scoped(Shared<ScopeState>),
    /// One separately admitted native driver work tier per operation.
    Work(Shared<WorkState>),
    /// Exactly one separately admitted signal per native collection subrequest.
    Request(Shared<RequestState>),
}

/// Original cancellation authority retained across driver and native queue boundaries.
///
/// Local scopes and their immediate native requests have measured shared
/// owners. They never append to a long-lived channel's cancellation child list.
#[derive(Clone)]
pub struct Cancellation {
    /// Shared authority carried unchanged through queues and transport guards.
    source: Source,
}

impl Debug for Cancellation {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("Cancellation")
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

impl From<&CancellationToken> for Cancellation {
    fn from(token: &CancellationToken) -> Self {
        Self::from(token.clone())
    }
}

impl From<&Cancellation> for Cancellation {
    fn from(signal: &Cancellation) -> Self {
        signal.clone()
    }
}

impl From<CancellationToken> for Cancellation {
    fn from(token: CancellationToken) -> Self {
        Self {
            source: Source::External(token),
        }
    }
}

impl From<Authority> for Cancellation {
    fn from(authority: Authority) -> Self {
        Self {
            source: Source::Authority(authority.state),
        }
    }
}

impl Cancellation {
    /// Admit one local scope before allocating its shared cancellation state.
    ///
    /// `Some(parent)` observes the original authority without adding
    /// a child node. `None` creates a standalone scope with no external token.
    /// Both retain their exact charge until the last scope or request retires.
    pub fn scope(parent: Option<Self>, budget: ByteBudget) -> Result<Self, CancellationError> {
        let parent = match parent.map(|parent| parent.source) {
            None => None,
            Some(Source::External(token)) => Some(Parent::External(token)),
            Some(Source::Authority(state)) => Some(Parent::Authority(state)),
            Some(Source::Scoped(_) | Source::Work(_) | Source::Request(_)) => {
                return Err(CancellationError::NestedScope);
            }
        };
        let state = Shared::try_new(&budget, || ScopeState {
            parent,
            signal: Signal::default(),
            budget: budget.clone(),
        })
        .map_err(|_| CancellationError::Capacity)?;
        Ok(Self {
            source: Source::Scoped(state),
        })
    }

    /// Admit one native driver work scope before its supervised task is created.
    /// Native work cannot create another work tier or renew operation authority.
    pub fn work(&self) -> Result<Self, CancellationError> {
        let Source::Scoped(parent) = &self.source else {
            return Err(CancellationError::InvalidWorkParent);
        };
        let state = Shared::try_new(&parent.budget, || WorkState {
            parent: parent.clone(),
            signal: Signal::default(),
        })
        .map_err(|_| CancellationError::Capacity)?;
        Ok(Self {
            source: Source::Work(state),
        })
    }

    /// Create one independently cancelled native request before queueing.
    /// Scoped requests require byte admission and cannot create another hierarchy.
    /// External lifecycle/control authorities retain their original token policy.
    pub fn request(&self) -> Result<Self, CancellationError> {
        let parent = match &self.source {
            Source::External(parent) => {
                return Ok(Self {
                    source: Source::External(parent.child_token()),
                })
            }
            Source::Authority(parent) => {
                return Self::scope(Some(self.clone()), parent.budget.clone());
            }
            Source::Scoped(parent) => RequestParent::Scope(parent.clone()),
            Source::Work(parent) => RequestParent::Work(parent.clone()),
            Source::Request(_) => {
                return Err(CancellationError::NestedRequest);
            }
        };
        let budget = parent.budget().clone();
        let state = Shared::try_new(&budget, || RequestState {
            parent,
            signal: Signal::default(),
        })
        .map_err(|_| CancellationError::Capacity)?;
        Ok(Self {
            source: Source::Request(state),
        })
    }

    /// Revoke this authority; scoped and request signals never cancel upstream.
    pub fn cancel(&self) {
        match &self.source {
            Source::External(token) => token.cancel(),
            Source::Authority(state) => state.signal.cancel(),
            Source::Scoped(state) => state.signal.cancel(),
            Source::Work(state) => state.signal.cancel(),
            Source::Request(state) => state.signal.cancel(),
        }
    }

    /// Check every original parent authority before a native send or decode.
    pub fn is_cancelled(&self) -> bool {
        match &self.source {
            Source::External(token) => token.is_cancelled(),
            Source::Authority(state) => state.signal.is_cancelled(),
            Source::Scoped(state) => state.is_cancelled(),
            Source::Work(state) => state.is_cancelled(),
            Source::Request(state) => state.signal.is_cancelled() || state.parent.is_cancelled(),
        }
    }

    /// Wait without allocating a child list or spawning a cancellation task.
    pub async fn cancelled(&self) {
        match &self.source {
            Source::External(token) => token.cancelled().await,
            Source::Authority(state) => state.signal.cancelled().await,
            Source::Scoped(state) => state.cancelled().await,
            Source::Work(state) => state.cancelled().await,
            Source::Request(state) => {
                tokio::select! {
                    biased;
                    _ = state.parent.cancelled() => {},
                    _ = state.signal.cancelled() => {},
                }
            }
        }
    }

    /// Revoke this admitted authority when its caller or task owner is dropped.
    pub fn cancel_on_drop(self) -> CancellationGuard {
        CancellationGuard { cancellation: self }
    }
}

/// Dropping an owner revokes its authority while queued clones retain admission.
pub struct CancellationGuard {
    /// The queued/native clone keeps storage admitted after this guard cancels it.
    cancellation: Cancellation,
}

impl Drop for CancellationGuard {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

// The observer is local to the unit-test thread and changes no production state/layout.
#[cfg(test)]
impl Drop for ScopeState {
    fn drop(&mut self) {
        retirement_order_tests::observe(
            Kind::Scope,
            ptr::from_ref(self) as usize,
            self.budget.used_bytes(),
        );
    }
}
#[cfg(test)]
impl Drop for RequestState {
    fn drop(&mut self) {
        retirement_order_tests::observe(
            Kind::Request,
            ptr::from_ref(self) as usize,
            self.parent.budget().used_bytes(),
        );
    }
}

#[cfg(test)]
mod retirement_order_tests {
    use super::*;
    use std::{
        cell::RefCell,
        ptr,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum Kind {
        Scope,
        Request,
    }
    struct Observed {
        address: AtomicUsize,
        live_credit: AtomicUsize,
    }
    thread_local! {
        static OBSERVER: RefCell<Option<(Kind, Arc<Observed>)>> = const { RefCell::new(None) };
    }
    pub(super) fn observe(kind: Kind, address: usize, credit: usize) {
        let _ = OBSERVER.try_with(|slot| {
            if let Some((expected, observed)) = slot.borrow().as_ref() {
                if *expected == kind {
                    observed.address.store(address, Ordering::Release);
                    observed.live_credit.store(credit, Ordering::Release);
                }
            }
        });
    }
    fn observer(kind: Kind) -> Arc<Observed> {
        let observed = Arc::new(Observed {
            address: AtomicUsize::new(0),
            live_credit: AtomicUsize::new(0),
        });
        OBSERVER.with(|slot| *slot.borrow_mut() = Some((kind, Arc::clone(&observed))));
        observed
    }
    fn clear_observer() {
        OBSERVER.with(|slot| *slot.borrow_mut() = None);
    }

    /// Original credit remains live while the pinned state retires before its shared allocation.
    #[test]
    fn canonical_scope_retires_pinned_state_before_shared_storage_and_original_credit(
    ) -> Result<(), CancellationError> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = Cancellation::scope(None, budget.clone())?;
        let published = match &scope.source {
            Source::Scoped(state) => ptr::from_ref::<ScopeState>(state) as usize,
            _ => panic!("fixture must create a local original scope"),
        };
        let observed = observer(Kind::Scope);
        drop(scope);
        clear_observer();
        assert!(observed.live_credit.load(Ordering::Acquire) > 0);
        assert_eq!(observed.address.load(Ordering::Acquire), published, "state stays pinned; its concrete shared allocator returns credit only after actual physical free");
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// A leaf and its retained parent use the same real retirement ordering.
    #[test]
    fn canonical_request_retires_pinned_state_and_preserves_parent_credit(
    ) -> Result<(), CancellationError> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = Cancellation::scope(None, budget.clone())?;
        let parent_credit = budget.used_bytes();
        let request = scope.request()?;
        let published = match &request.source {
            Source::Request(state) => ptr::from_ref::<RequestState>(state) as usize,
            _ => panic!("fixture must create a local native leaf"),
        };
        let observed = observer(Kind::Request);
        drop(request);
        clear_observer();
        assert!(observed.live_credit.load(Ordering::Acquire) > parent_credit);
        assert_eq!(
            observed.address.load(Ordering::Acquire),
            published,
            "leaf stays pinned while its actual shared allocator preserves credit"
        );
        assert_eq!(budget.used_bytes(), parent_credit);
        drop(scope);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
