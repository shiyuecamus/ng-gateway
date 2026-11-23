//! Bounded connection slots, admitted task bodies, and observed task joins.

use ng_gateway_runtime::admission::{future::AdmittedFuture, ByteBudget};
use opcua_types::{
    admission::{buffer::StagedVec, shared::SharedDecoded, DecodeScope},
    EncodingResult, StatusCode,
};
use std::{
    future::Future,
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::{
    sync::Notify,
    task::{Id, JoinError, JoinSet},
};

/// One idempotent close intent needs no separately allocated command mailbox.
pub(crate) struct ConnectionControl {
    close: AtomicBool,
    changed: Notify,
}
impl ConnectionControl {
    fn new(budget: &ByteBudget) -> EncodingResult<SharedDecoded<Self>> {
        SharedDecoded::build(DecodeScope::new(budget), |_| {
            Ok(Self {
                close: AtomicBool::new(false),
                changed: Notify::new(),
            })
        })
    }
    pub(crate) fn close(&self) {
        self.close.store(true, Ordering::Release);
        self.changed.notify_waiters();
    }
    pub(crate) async fn closed(&self) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.close.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}

struct ConnectionEntry {
    id: Id,
    control: SharedDecoded<ConnectionControl>,
    abort: tokio::task::AbortHandle,
}
impl Drop for ConnectionEntry {
    fn drop(&mut self) {
        self.control.close();
        self.abort.abort();
    }
}

/// A finite parent owns entries until the actual join is observed, including completed tasks.
pub(crate) struct ConnectionTasks {
    tasks: JoinSet<()>,
    entries: StagedVec<ConnectionEntry>,
    limit: usize,
}
impl ConnectionTasks {
    pub(crate) fn new(budget: &ByteBudget, limit: NonZeroUsize) -> EncodingResult<Self> {
        let scope = DecodeScope::new(budget);
        let mut entries = StagedVec::new(&scope, limit.get())?;
        entries.reserve(limit.get())?;
        Ok(Self {
            tasks: JoinSet::new(),
            entries,
            limit: limit.get(),
        })
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }
    pub(crate) fn is_full(&self) -> bool {
        self.tasks.len() >= self.limit
    }

    /// Count and exact concrete body admission precede the factory and scheduler publication.
    /// Tokio Cell/header/waker metadata is separate fixed infrastructure bounded by this limit.
    pub(crate) fn spawn<F>(
        &mut self,
        make: impl FnOnce(SharedDecoded<ConnectionControl>) -> F,
    ) -> EncodingResult<Id>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if self.is_full() {
            return Err(StatusCode::BadTcpServerTooBusy.into());
        }
        let budget = self.entries.allocation_budget().clone();
        let control = ConnectionControl::new(&budget)?;
        let observer = control.clone();
        let future = AdmittedFuture::new(&budget, move || make(observer))
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let task = self.tasks.spawn(future);
        let id = task.id();
        let abort = task.clone();
        if let Err(error) = self
            .entries
            .push_with(|| Ok(ConnectionEntry { id, control, abort }))
        {
            task.abort();
            return Err(error);
        }
        Ok(id)
    }

    #[cfg(test)]
    pub(crate) fn abort(&self, id: Id) -> bool {
        let Some(entry) = self.entries.as_slice().iter().find(|entry| entry.id == id) else {
            return false;
        };
        // Inject raw task abortion; association retirement is observed only when its entry drops.
        entry.abort.abort();
        true
    }

    /// Joining is cancellation safe; metadata retires only after that task's result is observed.
    pub(crate) async fn join_next_with_id(&mut self) -> Option<Result<(Id, ()), JoinError>> {
        let result = self.tasks.join_next_with_id().await?;
        let id = match &result {
            Ok((id, ())) => *id,
            Err(error) => error.id(),
        };
        if let Some(index) = self
            .entries
            .as_slice()
            .iter()
            .position(|entry| entry.id == id)
        {
            drop(self.entries.swap_remove(index));
        }
        Some(result)
    }
    pub(crate) fn request_close_all(&self) {
        for entry in self.entries.as_slice() {
            entry.control.close();
        }
    }
    pub(crate) fn abort_all(&mut self) {
        self.request_close_all();
        self.tasks.abort_all();
    }
}
impl Drop for ConnectionTasks {
    fn drop(&mut self) {
        self.abort_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use std::{cell::Cell, time::Duration};
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn actual_physical_slot_refuses_before_factory_and_retains_until_real_join(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut tasks = ConnectionTasks::new(&budget, NonZeroUsize::MIN)?;
        let baseline = budget.used_bytes();
        let full = budget
            .reserve(budget.limit() - baseline)
            .ok_or(StatusCode::BadInternalError)?;
        let rejected = Cell::new(false);
        let result = tasks.spawn(|_| {
            rejected.set(true);
            async {}
        });
        assert!(
            matches!(result,Err(error)if error.status()==StatusCode::BadEncodingLimitsExceeded)
        );
        assert!(!rejected.get());
        assert!(tasks.is_empty());
        drop(full);
        let (waiter_registered, registered) = oneshot::channel();
        let (waiter_finished, finished) = oneshot::channel();
        tasks.spawn(|control| async move {
            let closed = control.closed();
            tokio::pin!(closed);
            assert!(futures::poll!(closed.as_mut()).is_pending());
            let _ = waiter_registered.send(());
            closed.await;
            let _ = waiter_finished.send(());
        })?;
        tokio::time::timeout(Duration::from_secs(1), registered)
            .await
            .map_err(|_| StatusCode::BadTimeout)?
            .map_err(|_| StatusCode::BadInternalError)?;
        assert!(tasks.is_full());
        let called = Cell::new(false);
        let result = tasks.spawn(|_| {
            called.set(true);
            async {}
        });
        assert!(matches!(result,Err(error)if error.status()==StatusCode::BadTcpServerTooBusy));
        assert!(!called.get());
        tasks.request_close_all();
        tokio::time::timeout(Duration::from_secs(1), finished)
            .await
            .map_err(|_| StatusCode::BadTimeout)?
            .map_err(|_| StatusCode::BadInternalError)?;
        assert!(tasks.is_full());
        let outcome = tokio::time::timeout(Duration::from_secs(1), tasks.join_next_with_id())
            .await
            .map_err(|_| StatusCode::BadTimeout)?;
        assert!(matches!(outcome, Some(Ok(_))));
        assert!(tasks.is_empty());
        assert_eq!(budget.used_bytes(), baseline);
        tasks.spawn(|_| async {})?;
        assert!(matches!(tasks.join_next_with_id().await, Some(Ok(_))));
        drop(tasks);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[tokio::test]
    async fn zero_domain_refusal_and_preexisting_close_preserve_real_final_observer_credit(
    ) -> EncodingResult<()> {
        let zero = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        assert!(
            matches!(ConnectionTasks::new(&zero,NonZeroUsize::MIN),Err(error)if error.status()==StatusCode::BadEncodingLimitsExceeded)
        );
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let baseline = budget.used_bytes();
        let control = ConnectionControl::new(&budget)?;
        let observer = control.clone();
        assert!(control.closed().now_or_never().is_none());
        control.close();
        control.close();
        drop(control);
        assert!(observer.is_admitted_by(&budget));
        assert!(observer.closed().now_or_never().is_some());
        drop(observer);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }
}
