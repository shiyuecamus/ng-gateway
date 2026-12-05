//! Original response publication and allocation domain for native output.

use super::{blocking::BlockingWork, future::AdmittedFuture, ByteBudget, ByteLease};
use crate::allocation::Shared;
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    future::Future,
    io::{ErrorKind as StdErrorKind, Result as StdResult, Write},
    mem,
    ops::Deref,
    task::Context,
};

tokio::task_local! {
    /// The requestless native ResponseError interface observes this existing owner.
    static RENDER_OUTPUT: Output;
}

/// Shared response ownership survives middleware and native encoding until flush or teardown.
pub trait OutputOwner: Debug + Send + Sync + 'static {
    /// Fence a real native write against original authority and deadline.
    fn check_output(&self) -> StdResult<()>;
    /// Register the actual sending task for revocation while checking original authority.
    fn poll_output(&self, context: &mut Context<'_>) -> StdResult<()>;
    /// Borrow the producing byte domain; retained storage keeps its lease, not an operation permit.
    fn allocation_budget(&self) -> &ByteBudget;
    /// Register actual blocking work with the producing host's existing task owner.
    fn spawn_blocking(
        &self,
        work: BlockingWork,
    ) -> StdResult<AdmittedFuture<'static, StdResult<()>>>;
    /// Cancel the original observation when its pending native result is abandoned.
    fn cancel_output(&self);
}

/// Admitted shared native publication with private control-storage retirement.
/// Raw Arc and Weak handles never escape this owner.
#[derive(Clone)]
pub struct Output {
    state: Shared<dyn OutputOwner>,
}

impl Output {
    /// Bind native response rendering to this request's existing allocation domain.
    pub async fn scope<F: Future>(self, work: F) -> F::Output {
        RENDER_OUTPUT.scope(self, work).await
    }

    /// Synchronous Responder and ResponseError calls share the same rendering adapter.
    pub fn sync_scope<R>(self, work: impl FnOnce() -> R) -> R {
        RENDER_OUTPUT.sync_scope(self, work)
    }

    /// Missing request ownership never creates a replacement budget or ordinary route.
    pub fn current() -> StdResult<Self> {
        RENDER_OUTPUT
            .try_with(Clone::clone)
            .map_err(|_| StdErrorKind::NotConnected.into())
    }

    /// Admit/fallibly allocate the actual concrete delegate and shared control.
    /// The trait view shares that same pinned allocation, without an erased Box.
    pub fn new<T: OutputOwner>(owner: T) -> StdResult<Self> {
        let budget = owner.allocation_budget().clone();
        let concrete = Shared::try_new(&budget, move || owner)?;
        Ok(Self {
            state: Shared::map(concrete, |value| value as &dyn OutputOwner),
        })
    }

    /// Compare the actual publication owner rather than equal numeric quota values.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Shared::ptr_eq(&self.state, &other.state)
    }
}

/// A format-neutral native output writer with actual backing admission.
/// The producing owner and receipt remain live through the final backing alias.
pub struct Buffer {
    bytes: Vec<u8>,
    credit: ByteLease,
    owner: Output,
}

impl Buffer {
    /// Match the canonical JSON writer's small initial backing before serialization.
    pub fn new(owner: Output) -> StdResult<Self> {
        owner.check_output()?;
        let credit = ByteLease::new(owner.allocation_budget().clone());
        let mut value = Self {
            bytes: Vec::new(),
            credit,
            owner,
        };
        value.reserve(128)?;
        Ok(value)
    }

    /// Native body publication uses the same producing owner as byte construction.
    pub fn owner(&self) -> &Output {
        &self.owner
    }

    fn reserve(&mut self, additional: usize) -> StdResult<()> {
        self.owner.check_output()?;
        let needed = self
            .bytes
            .len()
            .checked_add(additional)
            .ok_or(StdErrorKind::OutOfMemory)?;
        if needed <= self.bytes.capacity() {
            return Ok(());
        }
        let capacity = needed.max(
            self.bytes
                .capacity()
                .checked_mul(2)
                .ok_or(StdErrorKind::OutOfMemory)?,
        );
        let credit = self
            .owner
            .allocation_budget()
            .reserve(capacity)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(capacity)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if bytes.capacity() != capacity {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        bytes.extend_from_slice(&self.bytes);
        drop(mem::replace(&mut self.bytes, bytes));
        self.credit = credit;
        Ok(())
    }
}

impl AsRef<[u8]> for Buffer {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.reserve(bytes.len())?;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> StdResult<()> {
        self.owner.check_output()
    }
}
impl Deref for Output {
    type Target = dyn OutputOwner;
    fn deref(&self) -> &Self::Target {
        &*self.state
    }
}
impl Debug for Output {
    fn fmt(&self, out: &mut Formatter<'_>) -> FmtResult {
        out.debug_struct("Output").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        io::{ErrorKind as StdErrorKind, Result as StdResult},
        ptr,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Barrier,
        },
        thread,
    };

    thread_local! { static RETIRED_STATE: Cell<usize> = const { Cell::new(0) }; }
    pub(super) fn observe_state(address: usize) {
        RETIRED_STATE.with(|value| value.set(address));
    }

    #[derive(Debug)]
    struct Delegate {
        budget: ByteBudget,
        drops: Arc<AtomicUsize>,
        live_credit_at_drop: Arc<AtomicUsize>,
    }
    impl OutputOwner for Delegate {
        fn spawn_blocking(
            &self,
            _work: BlockingWork,
        ) -> StdResult<AdmittedFuture<'static, StdResult<()>>> {
            Err(StdErrorKind::Unsupported.into())
        }
        fn cancel_output(&self) {
            // Metadata-only fixtures never start an invocation or native task.
        }

        fn check_output(&self) -> StdResult<()> {
            Ok(())
        }
        fn poll_output(&self, _: &mut Context<'_>) -> StdResult<()> {
            Ok(())
        }
        fn allocation_budget(&self) -> &ByteBudget {
            &self.budget
        }
    }
    impl Drop for Delegate {
        fn drop(&mut self) {
            observe_state(ptr::from_ref(self) as usize);
            self.live_credit_at_drop
                .store(self.budget.used_bytes(), Ordering::Release);
            self.drops.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn output_metadata_refuses_before_shared_storage_and_keeps_credit_through_delegate_retirement(
    ) -> StdResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let drops = Arc::new(AtomicUsize::new(0));
        let live = Arc::new(AtomicUsize::new(0));
        let occupied = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or(StdErrorKind::OutOfMemory)?;
        assert!(
            matches!(Output::new(Delegate { budget: budget.clone(), drops: Arc::clone(&drops), live_credit_at_drop: Arc::clone(&live) }), Err(error) if error.kind() == StdErrorKind::OutOfMemory)
        );
        assert_eq!(drops.load(Ordering::Acquire), 1);
        drop(occupied);
        let output = Output::new(Delegate {
            budget: budget.clone(),
            drops: Arc::clone(&drops),
            live_credit_at_drop: Arc::clone(&live),
        })?;
        let retained = budget.used_bytes();
        let shared_address = ptr::from_ref::<dyn OutputOwner>(&*output.state) as *const () as usize;
        let alias = output.clone();
        assert!(output.ptr_eq(&alias));
        drop(output);
        assert_eq!(budget.used_bytes(), retained);
        drop(alias);
        assert_eq!(
            RETIRED_STATE.with(Cell::get),
            shared_address,
            "the actual concrete delegate stays pinned through final shared allocation retirement"
        );
        assert_eq!(drops.load(Ordering::Acquire), 2);
        assert_eq!(live.load(Ordering::Acquire), retained);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn concurrent_output_clones_retire_the_delegate_once_and_recover_original_credit(
    ) -> StdResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let drops = Arc::new(AtomicUsize::new(0));
        let live = Arc::new(AtomicUsize::new(0));
        let output = Output::new(Delegate {
            budget: budget.clone(),
            drops: Arc::clone(&drops),
            live_credit_at_drop: Arc::clone(&live),
        })?;
        let barrier = Arc::new(Barrier::new(9));
        thread::scope(|scope| {
            for _ in 0..8 {
                let alias = output.clone();
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    barrier.wait();
                    drop(alias);
                });
            }
            drop(output);
            barrier.wait();
        });
        assert_eq!(drops.load(Ordering::Acquire), 1);
        assert!(live.load(Ordering::Acquire) > 0);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
