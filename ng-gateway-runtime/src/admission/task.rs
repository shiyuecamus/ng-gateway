//! Admitted real task registry without per-entry Arc/waker allocations.

use super::{future::AdmittedFuture, ByteBudget, ByteLease};
use std::{
    alloc::Layout,
    future::{poll_fn, Future},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    pin::Pin,
    task::{Context, Poll, Waker},
};
use tokio::{
    runtime::{Handle, PreparedBlockingTask},
    task::{Id, JoinError, JoinHandle},
};

/// Identifies the actual task instance retained by a join owner.
#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq)]
pub struct RuntimeTaskId(Id);

impl<T> From<&JoinHandle<T>> for RuntimeTaskId {
    fn from(task: &JoinHandle<T>) -> Self {
        Self(task.id())
    }
}

/// A host's actual bounded task handles and their physical registry backing.
///
/// Every handle is polled with the caller's real waker. No per-entry notifier,
/// independently allocated queue or replacement budget is introduced. Concrete
/// future storage is admitted by the host before its factory runs. This registry
/// bounds admitted jobs and unreaped handles, not Tokio's private control bytes.
/// Variable-sized inputs
/// and results retain their own original data owners across this scheduling boundary.
pub struct TaskSet<T> {
    /// Fixed backing retires before its original registry storage receipt.
    slots: Vec<Option<JoinHandle<T>>>,
    /// All slots, including currently empty registry slots, remain charged.
    credit: Option<ByteLease>,
    /// Live handles, rather than an independent operation admission count.
    len: usize,
    /// Rotate ready-handle selection without starving a later slot.
    cursor: usize,
}

impl<T: Send + 'static> TaskSet<T> {
    /// Number of actual registered handles, including completed but unreaped tasks.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Number of physically admitted handle slots.
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Increase the original registry's capacity without cancelling or detaching its tasks.
    ///
    /// Called on a policy edit rather than on task admission. Both allocations stay
    /// charged through the move; a failed reserve leaves every original handle installed.
    pub fn try_grow(&mut self, capacity: usize) -> StdResult<()> {
        let credit = self.credit.as_ref().ok_or(StdErrorKind::BrokenPipe)?;
        if capacity <= self.capacity() {
            return Ok(());
        }
        let mut replacement = Self::new(credit.budget(), capacity)?;
        for (slot, prior) in replacement.slots.iter_mut().zip(&mut self.slots) {
            *slot = prior.take();
        }
        replacement.cursor = self.cursor;
        replacement.len = self.len;
        drop(mem::replace(self, replacement));
        Ok(())
    }

    /// Whether this registry retains no accepted task handles.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Request cancellation without removing any real handle or releasing its registry.
    pub fn abort_all(&self) {
        for handle in self.slots.iter().flatten() {
            handle.abort();
        }
    }

    /// Join cancelled tasks; dropping this waiter retains every remaining handle.
    pub async fn shutdown(&mut self) {
        self.abort_all();
        while self.join_next().await.is_some() {}
    }

    /// Exact original backing required for a nonempty registry.
    pub fn storage_bytes(capacity: usize) -> StdResult<usize> {
        if capacity == 0 {
            return Err(StdErrorKind::InvalidInput.into());
        }
        Layout::array::<Option<JoinHandle<T>>>(capacity)
            .map(|layout| layout.size())
            .map_err(|_| StdErrorKind::OutOfMemory.into())
    }

    /// Admit and allocate a fixed host registry before any task factory.
    pub fn new(budget: &ByteBudget, capacity: usize) -> StdResult<Self> {
        let credit = budget
            .reserve(Self::storage_bytes(capacity)?)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(capacity)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if slots.capacity() != capacity {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        slots.resize_with(capacity, || None);
        Ok(Self {
            slots,
            credit: Some(credit),
            len: 0,
            cursor: 0,
        })
    }

    /// Admit a fixed slot and the actual future before its factory, then register its real handle.
    pub fn try_spawn_on<F, Make>(&mut self, handle: &Handle, make: Make) -> StdResult<()>
    where
        F: Future<Output = T> + Send + 'static,
        Make: FnOnce() -> F,
    {
        let credit = self.credit.as_ref().ok_or(StdErrorKind::BrokenPipe)?;
        let slot = self
            .slots
            .iter()
            .position(Option::is_none)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let future = AdmittedFuture::new(credit.budget(), make).ok_or(StdErrorKind::OutOfMemory)?;
        let task = handle.spawn(future);
        self.slots[slot] = Some(task);
        self.len += 1;
        Ok(())
    }

    /// Admit a blocking callback before its factory and retain its actual join handle.
    ///
    /// The fixed registry bounds queued and running work together. The concrete callback
    /// remains charged through execution, including unwinding; variable inputs/results
    /// retain their own original owners. Aborting a running blocking task does not end
    /// its execution: shutdown still awaits the real handle before releasing this slot.
    pub fn try_spawn_blocking_on<F, Make>(&mut self, handle: &Handle, make: Make) -> StdResult<()>
    where
        F: FnOnce() -> T + Send + 'static,
        Make: FnOnce() -> F,
    {
        let budget = self
            .credit
            .as_ref()
            .ok_or(StdErrorKind::BrokenPipe)?
            .budget();
        let slot = self
            .slots
            .iter()
            .position(Option::is_none)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let credit = budget
            .reserve(Layout::new::<F>().size())
            .ok_or(StdErrorKind::OutOfMemory)?;
        let work = make();
        let prepared = PreparedBlockingTask::new(handle, move || {
            // Capture destruction and unwinding precede the original callback credit.
            let _credit = credit;
            work()
        });
        let task = prepared.try_spawn().map_err(|(error, same_owner)| {
            // Backend refusal destroys the unqueued callback before returning its error.
            drop(same_owner);
            error
        })?;
        self.slots[slot] = Some(task);
        self.len += 1;
        Ok(())
    }

    /// Retire empty registry storage before its receipt; live handles require a drain.
    /// A closed registry is terminal and refuses all subsequent task factories.
    pub fn close(&mut self) -> StdResult<()> {
        if self.len != 0 {
            return Err(StdErrorKind::WouldBlock.into());
        }
        drop(mem::take(&mut self.slots));
        drop(self.credit.take());
        self.cursor = 0;
        Ok(())
    }

    /// Reap only a completed handle; do not replace a pending task's real waker.
    pub fn try_join_next(&mut self) -> Option<Result<T, JoinError>> {
        let slot = self
            .slots
            .iter()
            .position(|entry| entry.as_ref().is_some_and(JoinHandle::is_finished))?;
        let mut context = Context::from_waker(Waker::noop());
        self.poll_slot(slot, &mut context)
    }

    /// A cancelled drain waiter leaves every actual handle in this registry.
    pub async fn join_next(&mut self) -> Option<Result<T, JoinError>> {
        poll_fn(|context| self.poll_join_next(context)).await
    }

    /// Poll real handles using the current drain owner's real task waker.
    /// A host can release its registry guard between polls without detaching handles.
    pub fn poll_join_next(
        &mut self,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<T, JoinError>>> {
        if self.len == 0 {
            return Poll::Ready(None);
        }
        let mut slot = self.cursor;
        for _ in 0..self.slots.len() {
            if let Some(result) = self.poll_slot(slot, context) {
                self.cursor = if slot + 1 == self.slots.len() {
                    0
                } else {
                    slot + 1
                };
                return Poll::Ready(Some(result));
            }
            slot = if slot + 1 == self.slots.len() {
                0
            } else {
                slot + 1
            };
        }
        Poll::Pending
    }

    /// Consuming a ready output drops its real JoinHandle before returning it.
    fn poll_slot(
        &mut self,
        slot: usize,
        context: &mut Context<'_>,
    ) -> Option<Result<T, JoinError>> {
        let handle = self.slots.get_mut(slot)?.as_mut()?;
        match Pin::new(handle).poll(context) {
            Poll::Pending => None,
            Poll::Ready(result) => {
                drop(self.slots[slot].take());
                self.len -= 1;
                Some(result)
            }
        }
    }
}

impl<T> Drop for TaskSet<T> {
    /// Preserve JoinSet's abort-on-abandon behavior; normal host shutdown joins
    /// explicitly. Pending tasks retain their admitted future and input owners
    /// until Tokio actually destroys them; a cancellation request is not retirement.
    fn drop(&mut self) {
        for handle in self.slots.iter().flatten() {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        future,
        io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    };
    use tokio::{runtime::Builder, sync::oneshot};

    #[test]
    fn registry_storage_and_task_refusal_keep_the_same_original_domain() -> StdResult<()> {
        let bytes = Layout::array::<Option<JoinHandle<()>>>(2)
            .map_err(|_| StdErrorKind::OutOfMemory)?
            .size();
        let root = ByteBudget::control_bytes()?;
        let original = ByteBudget::try_new(root.checked_add(bytes).expect("test quota total"))
            .expect("test budget admission");
        let mut tasks = TaskSet::new(&original, 2)?;
        assert_eq!(original.used_bytes(), root + bytes);
        let runtime = Builder::new_current_thread().build()?;
        let called = Cell::new(false);
        assert!(matches!(tasks.try_spawn_on(runtime.handle(), || {
            called.set(true);
            future::ready(())
        }), Err(error) if error.kind() == StdErrorKind::OutOfMemory));
        assert!(!called.get());
        assert_eq!(original.used_bytes(), root + bytes);
        drop(tasks);
        assert_eq!(
            original.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn registry_growth_preserves_live_handles_and_retires_the_original_backing() -> StdResult<()> {
        let rt = Builder::new_current_thread().build()?;
        let original = ByteBudget::try_new(65536)?;
        let root = original.used_bytes();
        let mut tasks = TaskSet::new(&original, 1)?;
        let (release, wait) = oneshot::channel();
        tasks.try_spawn_on(rt.handle(), || async move { wait.await.ok() })?;
        let occupied = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - occupied)
            .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
        assert!(matches!(tasks.try_grow(2), Err(err) if err.kind() == StdErrorKind::OutOfMemory));
        assert_eq!((tasks.len(), tasks.capacity()), (1, 1));
        drop(pressure);
        assert_eq!(original.used_bytes(), occupied);
        tasks.try_grow(2)?;
        assert_eq!((tasks.len(), tasks.capacity()), (1, 2));
        tasks.try_spawn_on(rt.handle(), || future::ready(Some(9)))?;
        release
            .send(7)
            .map_err(|_| IoError::from(StdErrorKind::BrokenPipe))?;
        let mut values = rt.block_on(async {
            let mut values = Vec::new();
            while let Some(result) = tasks.join_next().await {
                values.push(result.map_err(IoError::other)?);
            }
            Ok::<_, IoError>(values)
        })?;
        values.sort_unstable();
        assert_eq!(values, [Some(7), Some(9)]);
        tasks.close()?;
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    #[test]
    fn full_registry_refuses_before_factory_and_reuses_physically_joined_slot() -> StdResult<()> {
        let runtime = Builder::new_current_thread().build()?;
        let original = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut tasks = TaskSet::new(&original, 1)?;
        let baseline = original.used_bytes();
        tasks.try_spawn_on(runtime.handle(), || future::ready(17usize))?;
        let called = Cell::new(false);
        assert!(tasks
            .try_spawn_on(runtime.handle(), || {
                called.set(true);
                future::ready(19usize)
            })
            .is_err());
        assert!(!called.get());
        assert!(matches!(runtime.block_on(tasks.join_next()), Some(Ok(17))));
        assert_eq!(original.used_bytes(), baseline);
        tasks.try_spawn_on(runtime.handle(), || future::ready(23usize))?;
        assert!(matches!(runtime.block_on(tasks.join_next()), Some(Ok(23))));
        assert!(tasks.try_join_next().is_none());
        drop(tasks);
        drop(runtime);
        assert_eq!(
            original.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn cancelled_drain_waiter_keeps_pending_real_task_and_recovers() -> StdResult<()> {
        let runtime = Builder::new_current_thread().build()?;
        let original = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut tasks = TaskSet::new(&original, 2)?;
        let baseline = original.used_bytes();
        let (release, receiver) = oneshot::channel::<usize>();
        tasks.try_spawn_on(runtime.handle(), move || receiver)?;
        let retained = original.used_bytes();
        let mut waiter = Box::pin(tasks.join_next());
        let mut context = Context::from_waker(Waker::noop());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        drop(waiter);
        assert_eq!(original.used_bytes(), retained);
        release.send(29usize).map_err(|_| StdErrorKind::Other)?;
        let result = runtime
            .block_on(tasks.join_next())
            .ok_or(StdErrorKind::Other)?;
        assert!(matches!(result, Ok(Ok(29))));
        assert_eq!(original.used_bytes(), baseline);
        drop(tasks);
        drop(runtime);
        assert_eq!(
            original.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn close_requires_real_drain_then_releases_backing_and_refuses_factories() -> StdResult<()> {
        let runtime = Builder::new_current_thread().build()?;
        let original = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut tasks = TaskSet::new(&original, 2)?;
        let baseline = original.used_bytes();
        let (release, receiver) = oneshot::channel::<usize>();
        tasks.try_spawn_on(runtime.handle(), move || receiver)?;
        let retained = original.used_bytes();
        assert!(matches!(tasks.close(), Err(error) if error.kind() == StdErrorKind::WouldBlock));
        assert_eq!(original.used_bytes(), retained);
        release.send(31usize).map_err(|_| StdErrorKind::Other)?;
        assert!(matches!(
            runtime.block_on(tasks.join_next()),
            Some(Ok(Ok(31)))
        ));
        assert_eq!(original.used_bytes(), baseline);
        tasks.close()?;
        assert_eq!(
            original.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let called = Cell::new(false);
        assert!(matches!(tasks.try_spawn_on(runtime.handle(), || {
            called.set(true);
            future::ready(Ok(37usize))
        }), Err(error) if error.kind() == StdErrorKind::BrokenPipe));
        assert!(!called.get());
        tasks.close()?;
        assert!(runtime.block_on(tasks.join_next()).is_none());
        assert_eq!(
            original.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
