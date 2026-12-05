//! Original-domain supervision of actual native thread join permissions.
#![forbid(unsafe_code)]

use crate::{
    admission::{task::TaskSet, ByteBudget},
    allocation::Shared,
};
use oneshot::{Receiver, Sender};
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, OnceLock,
    },
    thread::{Builder, JoinHandle},
    time::Duration,
};
use tokio::{
    runtime::{Handle, PreparedBlockingTask},
    sync::{oneshot, Mutex, Notify},
    task::JoinError,
    time,
};

/// One fixed original host registry, retained by every accepted native operation.
pub struct NativeJoinScope(Shared<Scope>);

/// Registry state is real admitted storage, not a replacement budget or executor.
struct Scope {
    /// Original runtime which owns the asynchronous supervisors and blocking joins.
    runtime: Handle,
    /// Original process domain shared with actual worker transport.
    budget: ByteBudget,
    /// Fixed real task-handle backing in the same domain.
    tasks: Mutex<TaskSet<StdResult<()>>>,
    /// Accepted native reservations whose actual workers and cleanup have not retired.
    active: AtomicUsize,
    /// Wake the single drainer when the last native reservation retires.
    retired: Notify,
    /// Admission closes before the actual registry drain begins.
    stopping: AtomicBool,
    /// Any actual supervisor failure remains visible through final scope drain.
    failed: AtomicBool,
    /// Optional installation resource pinned by all native admissions through OS join.
    retirement_owner: OnceLock<Arc<dyn Send + Sync>>,
}

impl Scope {
    /// Retain supervisor failures even when no active caller received the native result.
    fn record_exit(&self, result: Result<StdResult<()>, JoinError>) {
        if !matches!(result, Ok(Ok(()))) {
            self.failed.store(true, Ordering::Release);
        }
    }
}

impl Clone for NativeJoinScope {
    /// Clones retain the same admitted scope cell and real registry.
    fn clone(&self) -> Self {
        Self(Shared::clone(&self.0))
    }
}

/// Hold actual native admission from registration through OS join and cleanup.
struct NativeAdmission(Option<Shared<Scope>>);

impl NativeAdmission {
    /// Release capacity before publishing completion to the native client.
    fn retire(&mut self, failed: bool) {
        if let Some(scope) = self.0.take() {
            if failed {
                scope.failed.store(true, Ordering::Release);
            }
            if scope.active.fetch_sub(1, Ordering::Release) == 1 {
                scope.retired.notify_one();
            }
        }
    }
}

impl Drop for NativeAdmission {
    /// Return unpublished admission if native creation or registration fails.
    fn drop(&mut self) {
        self.retire(false);
    }
}

/// A native permission always retains its actual control through full OS/TLS join.
struct NativePermission<K: Fn()> {
    /// Taken once by normal join or final runtime-teardown fallback.
    thread: Option<JoinHandle<()>>,
    /// Actual native input revocation, retained until after full native join.
    cancel: Option<K>,
    /// Only the actual join owner can publish or close native completion.
    completion: Option<Sender<StdResult<()>>>,
    /// Registry ownership survives cancellation of its asynchronous observer.
    admission: NativeAdmission,
}

impl<K: Fn()> NativePermission<K> {
    /// Publish only after the real thread join has returned, including TLS retirement.
    fn complete(&mut self, result: StdResult<()>) -> StdResult<()> {
        // User-owned cancellation captures retire before admission and notification.
        let cleanup = catch_unwind(AssertUnwindSafe(|| drop(self.cancel.take())));
        let result = result.and(cleanup.map_err(|_| StdErrorKind::Other.into()));
        let failed = result.as_ref().err().map(IoError::kind);
        self.admission.retire(failed.is_some());
        if let Some(completion) = self.completion.take() {
            let _unobserved = completion.send(result);
        }
        failed.map_or(Ok(()), |kind| Err(kind.into()))
    }

    /// Consume the exact native permission after all thread-local destruction.
    fn join(mut self) -> StdResult<()> {
        let result = match self.thread.take() {
            Some(thread) => thread.join().map_err(|_| StdErrorKind::Other.into()),
            None => Ok(()),
        };
        self.complete(result)
    }
}

impl<K: Fn()> Drop for NativePermission<K> {
    /// Abandoned supervision still revokes, joins and publishes the actual result.
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            // Retain a cancellation panic until after join; it cannot detach native work.
            let cancelled = catch_unwind(AssertUnwindSafe(|| {
                if let Some(cancel) = &self.cancel {
                    cancel();
                }
            }));
            let joined = thread.join().map_err(|_| StdErrorKind::Other.into());
            let result = if cancelled.is_err() {
                Err(StdErrorKind::Other.into())
            } else {
                joined
            };
            let _published = self.complete(result);
        }
    }
}

/// Worker-main retirement triggers submission; it never claims that TLS already ended.
struct MainExited(Option<Sender<()>>);

impl Drop for MainExited {
    /// Wake the real supervisor on normal return, startup error or unwinding.
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _sent = sender.send(());
        }
    }
}

impl NativeJoinScope {
    /// Pin the original resource shared by the native workers, even when their
    /// caller and its pool have already disappeared. A second binding is rejected.
    pub fn retain_until_joined(&self, owner: Arc<dyn Send + Sync>) -> StdResult<()> {
        self.0
            .retirement_owner
            .set(owner)
            .map_err(|_| StdErrorKind::AlreadyExists.into())
    }

    /// Admit a fixed registry before any worker or native callback may start.
    /// Close native clients and drain this scope before shutting down its runtime.
    /// Abandoning the runtime uses a synchronous final join to prevent detachment.
    pub fn new(runtime: &Handle, budget: &ByteBudget, capacity: usize) -> StdResult<Self> {
        let tasks = TaskSet::new(budget, capacity)?;
        Ok(Self(Shared::try_new(budget, || Scope {
            runtime: runtime.clone(),
            budget: budget.clone(),
            tasks: Mutex::new(tasks),
            active: AtomicUsize::new(0),
            retired: Notify::new(),
            stopping: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            retirement_owner: OnceLock::new(),
        })?))
    }

    /// Borrow the same domain; equal numeric limits never substitute for its identity.
    pub fn budget(&self) -> &ByteBudget {
        &self.0.budget
    }

    /// Register the actual host supervisor before invoking native spawn.
    /// Dropping the completion waiter never drops the registered native permission.
    pub async fn spawn<K, F>(
        &self,
        builder: Builder,
        cancel: K,
        work: F,
    ) -> StdResult<Receiver<StdResult<()>>>
    where
        K: Fn() + Send + 'static,
        F: FnOnce() + Send + 'static,
    {
        if self.0.stopping.load(Ordering::Acquire) {
            return Err(StdErrorKind::BrokenPipe.into());
        }
        let (native_tx, native_rx) = oneshot::channel::<NativePermission<K>>();
        let (exit_tx, exit_rx) = oneshot::channel();
        let (start_tx, start_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        let admission = {
            let mut tasks = self.0.tasks.lock().await;
            while let Some(completed) = tasks.try_join_next() {
                self.0.record_exit(completed);
            }
            // A client can reopen before the previous supervisor wakes following
            // its blocking join. Only wait at capacity when native retirement has
            // already guaranteed at least one remaining handle can complete.
            if tasks.len() == tasks.capacity()
                && self.0.active.load(Ordering::Acquire) < tasks.len()
            {
                if let Some(completed) = tasks.join_next().await {
                    self.0.record_exit(completed);
                }
            }
            if self.0.stopping.load(Ordering::Acquire) {
                return Err(StdErrorKind::BrokenPipe.into());
            }
            // A cancelled supervisor's blocking join can still own its native work.
            if self.0.active.load(Ordering::Acquire) >= tasks.capacity() {
                return Err(StdErrorKind::OutOfMemory.into());
            }
            let runtime = self.0.runtime.clone();
            tasks.try_spawn_on(&self.0.runtime, move || async move {
                let _main_returned = exit_rx.await;
                let Ok(permission) = native_rx.await else {
                    return Ok(());
                };
                let mut preparation =
                    PreparedBlockingTask::new(&runtime, move || permission.join());
                let native = loop {
                    match preparation.try_spawn() {
                        Ok(handle) => break handle,
                        Err((_error, same_owner)) => {
                            preparation = same_owner;
                            time::sleep(Duration::from_millis(10)).await;
                        }
                    }
                };
                native
                    .await
                    .unwrap_or_else(|_| Err(StdErrorKind::Other.into()))
            })?;
            self.0.active.fetch_add(1, Ordering::Relaxed);
            NativeAdmission(Some(Shared::clone(&self.0)))
        };
        // Reject an already cancelled host before any native side effect.
        if native_tx.is_closed() {
            return Err(StdErrorKind::BrokenPipe.into());
        }
        // No await separates accepted supervisor registration and native publication.
        let exited = MainExited(Some(exit_tx));
        let thread = builder.spawn(move || {
            let _exited = exited;
            if start_rx.blocking_recv().is_ok() {
                work();
            }
        })?;
        let permission = NativePermission {
            thread: Some(thread),
            cancel: Some(cancel),
            completion: Some(done_tx),
            admission,
        };
        if let Err(permission) = native_tx.send(permission) {
            // Cancel native startup before joining a refused publication.
            drop(start_tx);
            permission.join()?;
            return Err(StdErrorKind::BrokenPipe.into());
        }
        start_tx.send(()).map_err(|_| StdErrorKind::BrokenPipe)?;
        Ok(done_rx)
    }

    /// Join currently accepted native work without replacing or closing this fixed owner.
    /// Cancellation keeps every remaining real handle for a later drain or shutdown.
    pub async fn drain(&self) -> StdResult<()> {
        let mut tasks = self.0.tasks.lock().await;
        while let Some(result) = tasks.join_next().await {
            self.0.record_exit(result);
        }
        while self.0.active.load(Ordering::Acquire) != 0 {
            self.0.retired.notified().await;
        }
        if self.0.failed.load(Ordering::Acquire) {
            Err(StdErrorKind::Other.into())
        } else {
            Ok(())
        }
    }

    /// Revoke new workers and join every real supervisor before releasing registry backing.
    pub async fn shutdown(&self) -> StdResult<()> {
        self.0.stopping.store(true, Ordering::Release);
        let result = self.drain().await;
        self.0.tasks.lock().await.close()?;
        result
    }
}

impl Debug for NativeJoinScope {
    /// Describe ownership without exposing retained native or business data.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("NativeJoinScope").finish_non_exhaustive()
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/admission/native.rs"]
mod tests;
