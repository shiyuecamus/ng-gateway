//! Original-domain supervision of actual native thread join permissions.
#![forbid(unsafe_code)]

use crate::{
    admission::{task::TaskSet, ByteBudget},
    allocation::Shared,
};
use std::{
    io,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::atomic::{AtomicBool, Ordering},
    thread::{Builder, JoinHandle},
    time::Duration,
};
use tokio::{
    runtime::{Handle, PreparedBlockingTask},
    sync::{oneshot, Mutex},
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
    tasks: Mutex<TaskSet<io::Result<()>>>,
    /// Admission closes before the actual registry drain begins.
    stopping: AtomicBool,
    /// Any actual supervisor failure remains visible through final scope drain.
    failed: AtomicBool,
}

impl Clone for NativeJoinScope {
    /// Clones retain the same admitted scope cell and real registry.
    fn clone(&self) -> Self {
        Self(Shared::clone(&self.0))
    }
}

/// A native permission always retains its actual control through full OS/TLS join.
struct NativePermission<K: Fn()> {
    /// Taken once by normal join or final runtime-teardown fallback.
    thread: Option<JoinHandle<()>>,
    /// Actual native input revocation, retained until after full native join.
    cancel: K,
    /// Only the actual join owner can publish or close native completion.
    completion: Option<oneshot::Sender<io::Result<()>>>,
    /// Registry ownership survives cancellation of its asynchronous observer.
    scope: Shared<Scope>,
}

impl<K: Fn()> NativePermission<K> {
    /// Publish only after the real thread join has returned, including TLS retirement.
    fn complete(&mut self, result: io::Result<()>) -> io::Result<()> {
        let failed = result.as_ref().err().map(io::Error::kind);
        if failed.is_some() {
            self.scope.failed.store(true, Ordering::Release);
        }
        if let Some(completion) = self.completion.take() {
            let _unobserved = completion.send(result);
        }
        failed.map_or(Ok(()), |kind| Err(kind.into()))
    }

    /// Consume the exact native permission after all thread-local destruction.
    fn join(mut self) -> io::Result<()> {
        let result = match self.thread.take() {
            Some(thread) => thread.join().map_err(|_| io::ErrorKind::Other.into()),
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
            let cancelled = catch_unwind(AssertUnwindSafe(|| (self.cancel)()));
            let joined = thread.join().map_err(|_| io::ErrorKind::Other.into());
            let result = if cancelled.is_err() {
                Err(io::ErrorKind::Other.into())
            } else {
                joined
            };
            let _published = self.complete(result);
        }
    }
}

/// Worker-main retirement triggers submission; it never claims that TLS already ended.
struct MainExited(Option<oneshot::Sender<()>>);

impl Drop for MainExited {
    /// Wake the real supervisor on normal return, startup error or unwinding.
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _sent = sender.send(());
        }
    }
}

impl NativeJoinScope {
    /// Admit a fixed registry before any worker or native callback may start.
    /// Close native clients and drain this scope before shutting down its runtime.
    /// Abandoning the runtime uses a synchronous final join to prevent detachment.
    pub fn new(runtime: &Handle, budget: &ByteBudget, capacity: usize) -> io::Result<Self> {
        let tasks = TaskSet::new(budget, capacity)?;
        Ok(Self(Shared::try_new(budget, || Scope {
            runtime: runtime.clone(),
            budget: budget.clone(),
            tasks: Mutex::new(tasks),
            stopping: AtomicBool::new(false),
            failed: AtomicBool::new(false),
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
    ) -> io::Result<oneshot::Receiver<io::Result<()>>>
    where
        K: Fn() + Send + 'static,
        F: FnOnce() + Send + 'static,
    {
        if self.0.stopping.load(Ordering::Acquire) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let (native_tx, native_rx) = oneshot::channel::<NativePermission<K>>();
        let (exit_tx, exit_rx) = oneshot::channel();
        let (start_tx, start_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        let prepared =
            PreparedBlockingTask::new(&self.0.runtime, move || match native_rx.blocking_recv() {
                Ok(native) => native.join(),
                Err(_) => Ok(()),
            });
        {
            let mut tasks = self.0.tasks.lock().await;
            while let Some(completed) = tasks.try_join_next() {
                if !matches!(completed, Ok(Ok(()))) {
                    self.0.failed.store(true, Ordering::Release);
                }
            }
            if self.0.stopping.load(Ordering::Acquire) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            tasks.try_spawn_on(&self.0.runtime, move || async move {
                let _main_returned = exit_rx.await;
                let mut preparation = prepared;
                let native = loop {
                    match preparation.try_spawn() {
                        Ok(handle) => break handle,
                        Err((_error, same_owner)) => {
                            preparation = same_owner;
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }
                };
                native
                    .await
                    .unwrap_or_else(|_| Err(io::ErrorKind::Other.into()))
            })?;
        }
        // Reject an already cancelled host before any native side effect.
        if native_tx.is_closed() {
            return Err(io::ErrorKind::BrokenPipe.into());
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
            cancel,
            completion: Some(done_tx),
            scope: Shared::clone(&self.0),
        };
        if let Err(permission) = native_tx.send(permission) {
            // Cancel native startup before joining a refused publication.
            drop(start_tx);
            permission.join()?;
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        start_tx.send(()).map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(done_rx)
    }

    /// Join currently accepted native work without replacing or closing this fixed owner.
    /// Cancellation keeps every remaining real handle for a later drain or shutdown.
    pub async fn drain(&self) -> io::Result<()> {
        let mut tasks = self.0.tasks.lock().await;
        while let Some(result) = tasks.join_next().await {
            if !matches!(result, Ok(Ok(()))) {
                self.0.failed.store(true, Ordering::Release);
            }
        }
        if self.0.failed.load(Ordering::Acquire) {
            Err(io::ErrorKind::Other.into())
        } else {
            Ok(())
        }
    }

    /// Revoke new workers and join every real supervisor before releasing registry backing.
    pub async fn shutdown(&self) -> io::Result<()> {
        self.0.stopping.store(true, Ordering::Release);
        let result = self.drain().await;
        self.0.tasks.lock().await.close()?;
        result
    }
}

impl std::fmt::Debug for NativeJoinScope {
    /// Describe ownership without exposing retained native or business data.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeJoinScope").finish_non_exhaustive()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/admission/native.rs"]
mod tests;
