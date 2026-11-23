//! Attempt-owned native tasks using the original SDK domain and real join handles.

use ng_gateway_runtime::{
    admission::{
        blocking::{BlockingCompletion, BlockingJob, BlockingWork},
        task::TaskSet,
        ByteBudget,
    },
    allocation::Shared,
};
use pulsar::executor::{Delay, Executor, ExecutorKind, Interval, JoinHandle};
use std::{
    future::{poll_fn, Future},
    io,
    pin::Pin,
    sync::Mutex,
    task::Poll,
    time::Duration,
};
use tokio::{
    runtime::Handle,
    sync::{Mutex as AsyncMutex, Notify},
};
use tokio_util::sync::CancellationToken;

/// The plugin's native executor retains actual tasks after result observers leave.
#[derive(Clone)]
pub(crate) struct PulsarExecutor(Shared<Work>);

/// One original-domain registry, shared by the connector, session and native callbacks.
struct Work {
    /// Existing plugin runtime; no independent scheduler is created.
    runtime: Handle,
    /// Original SDK authority for registry, callback and result backing.
    budget: ByteBudget,
    /// Short synchronous registry mutation; never held across an await.
    state: Mutex<State>,
    /// A single drain owner keeps real join wakers stable across concurrent shutdowns.
    drain: AsyncMutex<()>,
    /// Wake the sole blocking reaper when a previously empty registry gains work.
    changed: Notify,
    /// Native spawn refusals stop the attempt even when upstream ignores their Result.
    failed: CancellationToken,
}

/// All task admission and join-handle mutation uses one short synchronous guard.
struct State {
    /// Actual native async handles, including completed but unreaped tasks.
    tasks: TaskSet<()>,
    /// The reaper has a separate real handle and never polls its own completion.
    supervisor: TaskSet<()>,
    /// Actual queued or running blocking handles and their publication barriers.
    blocking: TaskSet<BlockingCompletion>,
    /// Admission is terminal once shutdown starts.
    closed: bool,
    /// Preserve any actual task failure through repeated shutdown calls.
    join_failed: bool,
}

impl PulsarExecutor {
    /// Admit fixed native async, blocking and reaper registries before any connection.
    pub(crate) fn new(
        budget: &ByteBudget,
        async_capacity: usize,
        blocking_capacity: usize,
    ) -> io::Result<Self> {
        if async_capacity == 0 || blocking_capacity == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let tasks = TaskSet::new(budget, async_capacity)?;
        let blocking = TaskSet::new(budget, blocking_capacity)?;
        let supervisor = TaskSet::new(budget, 1)?;
        let executor = Self(Shared::try_new(budget, || Work {
            runtime: Handle::current(),
            budget: budget.clone(),
            state: Mutex::new(State {
                tasks,
                supervisor,
                blocking,
                closed: false,
                join_failed: false,
            }),
            drain: AsyncMutex::new(()),
            changed: Notify::new(),
            failed: CancellationToken::new(),
        })?);
        {
            let mut state = executor.0.state.lock().map_err(|_| io::ErrorKind::Other)?;
            let reaper = executor.clone();
            state
                .supervisor
                .try_spawn_on(&executor.0.runtime, move || async move {
                    reaper.reap_blocking().await;
                })?;
        }
        Ok(executor)
    }

    /// A spawn refusal is an observable attempt failure, never a silent Ready client.
    pub(crate) fn check(&self) -> io::Result<()> {
        if self.0.failed.is_cancelled() {
            Err(io::ErrorKind::OutOfMemory.into())
        } else {
            Ok(())
        }
    }

    /// Expose failure notification without replacing the caller's cancellation authority.
    pub(crate) async fn failed(&self) {
        self.0.failed.cancelled().await;
    }

    /// Reap only finished async tasks; pending handles keep their current real wakers.
    fn reap_async(state: &mut State) {
        while let Some(result) = state.tasks.try_join_next() {
            if result.is_err() {
                state.join_failed = true;
            }
        }
    }

    /// One stable owner joins blocking tasks before publishing their typed results.
    async fn reap_blocking(&self) {
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let joined = tokio::select! {
                _ = changed => continue,
                result = poll_fn(|context| {
                    let mut state = match self.0.state.lock() {
                        Ok(state) => state,
                        Err(_) => { self.0.failed.cancel(); return Poll::Pending; }
                    };
                    match state.blocking.poll_join_next(context) {
                        Poll::Ready(Some(Ok(completion))) => return Poll::Ready(Some(completion)),
                        Poll::Ready(Some(Err(_))) => {
                            state.join_failed = true;
                            self.0.failed.cancel();
                            return Poll::Ready(None);
                        }
                        Poll::Ready(None) | Poll::Pending => {},
                    }
                    match state.tasks.poll_join_next(context) {
                        Poll::Ready(Some(Err(error))) => {
                            // An already polling reaper can observe the shutdown owner's
                            // abort before Tokio retires this reaper itself.
                            if state.closed && error.is_cancelled() {
                                return Poll::Ready(None);
                            }
                            state.join_failed = true;
                            self.0.failed.cancel();
                            Poll::Ready(None)
                        }
                        Poll::Ready(Some(Ok(()))) => Poll::Ready(None),
                        Poll::Ready(None) | Poll::Pending => Poll::Pending,
                    }
                }) => result,
            };
            if let Some(completion) = joined {
                completion.finish();
            }
        }
    }

    /// Refuse before executing the caller, retaining result backing until real join.
    fn blocking<F, T>(
        &self,
        work: F,
    ) -> io::Result<ng_gateway_runtime::admission::blocking::BlockingResult<T>>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let mut state = self.0.state.lock().map_err(|_| io::ErrorKind::Other)?;
        if state.closed || self.0.failed.is_cancelled() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let (work, result) = BlockingWork::new(&self.0.budget, || move || Ok(work()))?;
        let (job, completion): (BlockingJob, BlockingCompletion) = work.into();
        state
            .blocking
            .try_spawn_blocking_on(&self.0.runtime, move || {
                move || {
                    job.run_to_completion();
                    completion
                }
            })?;
        self.0.changed.notify_one();
        Ok(result)
    }

    /// Close admission, cancel async work and join every actual task, including DNS.
    /// A cancelled waiter leaves handles and backing in this same retained registry.
    pub(crate) async fn shutdown(&self) -> io::Result<()> {
        let _drain = self.0.drain.lock().await;
        {
            let mut state = self.0.state.lock().map_err(|_| io::ErrorKind::Other)?;
            state.closed = true;
            state.tasks.abort_all();
            state.supervisor.abort_all();
        }
        poll_fn(|context| {
            let mut state = match self.0.state.lock() {
                Ok(state) => state,
                Err(_) => return Poll::Ready(Err(io::ErrorKind::Other.into())),
            };
            loop {
                match state.tasks.poll_join_next(context) {
                    Poll::Ready(Some(Err(error))) if !error.is_cancelled() => {
                        state.join_failed = true
                    }
                    Poll::Ready(Some(_)) => {}
                    Poll::Ready(None) | Poll::Pending => break,
                }
            }
            loop {
                match state.supervisor.poll_join_next(context) {
                    Poll::Ready(Some(Err(error))) if !error.is_cancelled() => {
                        state.join_failed = true
                    }
                    Poll::Ready(Some(_)) => {}
                    Poll::Ready(None) | Poll::Pending => break,
                }
            }
            loop {
                match state.blocking.poll_join_next(context) {
                    Poll::Ready(Some(Ok(completion))) => completion.finish(),
                    Poll::Ready(Some(Err(_))) => state.join_failed = true,
                    Poll::Ready(None) | Poll::Pending => break,
                }
            }
            if state.tasks.is_empty() && state.blocking.is_empty() && state.supervisor.is_empty() {
                state.tasks.close()?;
                state.supervisor.close()?;
                state.blocking.close()?;
                Poll::Ready(if state.join_failed {
                    Err(io::ErrorKind::Other.into())
                } else {
                    Ok(())
                })
            } else {
                Poll::Pending
            }
        })
        .await
    }
}

impl Executor for PulsarExecutor {
    fn payload_admission(&self) -> Option<pulsar::executor::PayloadAdmission> {
        let original = self.0.budget.clone();
        Some(std::sync::Arc::new(move |capacity| {
            let credit = original
                .reserve(capacity)
                .ok_or(io::ErrorKind::OutOfMemory)?;
            Ok(bytes::Bytes::from_owner(
                ng_gateway_runtime::allocation::BackingOwner::new([0u8], credit),
            ))
        }))
    }

    /// Register the actual native future before it can run.
    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) -> Result<(), ()> {
        let result = (|| {
            let mut state = self.0.state.lock().map_err(|_| io::ErrorKind::Other)?;
            if state.closed || self.0.failed.is_cancelled() {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            Self::reap_async(&mut state);
            if state.join_failed {
                self.0.failed.cancel();
                return Err(io::ErrorKind::Other.into());
            }
            state.tasks.try_spawn_on(&self.0.runtime, move || future)
        })();
        if result.is_err() {
            self.0.failed.cancel();
        } else {
            self.0.changed.notify_one();
        }
        result.map_err(|_| ())
    }

    /// Keep actual blocking work independent from its optional result observer.
    fn spawn_blocking<F, T>(&self, work: F) -> JoinHandle<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let result = self.blocking(work);
        if result.is_err() {
            self.0.failed.cancel();
        }
        JoinHandle::External(Box::pin(async move {
            match result {
                Ok(result) => result.await.ok(),
                Err(_) => None,
            }
        }))
    }

    /// Use the existing plugin runtime timer.
    fn interval(&self, duration: Duration) -> Interval {
        Interval::Tokio(tokio::time::interval(duration))
    }
    /// Use the existing plugin runtime delay.
    fn delay(&self, duration: Duration) -> Delay {
        Delay::Tokio(tokio::time::sleep(duration))
    }
    /// Native connection I/O uses the Tokio backend.
    fn kind(&self) -> ExecutorKind {
        ExecutorKind::Tokio
    }
}

#[cfg(test)]
#[path = "../tests/unit/executor/mod.rs"]
mod tests;
