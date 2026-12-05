//! Startup confirmation from the actual HTTP service on each worker and listener.

use actix_web::dev::{Service, Transform};
use ng_gateway_domain::{
    error::{lifecycle::StartupInterrupted, NGResult},
    lifecycle::StartupContext,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
};
use std::{
    alloc::Layout,
    cell::Cell,
    future::{ready, Ready},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    task::{Context, Poll},
};
use tokio::{
    runtime::Handle,
    sync::Notify,
    task::JoinSet,
    time::{self, Instant},
};

/// Each successfully polled service holds one readiness vote for its lifetime.
#[derive(Clone)]
pub(crate) struct WorkerReadiness {
    state: Shared<ReadinessState>,
}

struct ReadinessState {
    active: AtomicUsize,
    changed: Notify,
    runtimes: Mutex<Vec<(Handle, usize)>>,
    _credit: ByteLease,
}

impl WorkerReadiness {
    /// Allocate the shared startup witness from the host's original runtime budget.
    pub(crate) fn new(budget: &ByteBudget, workers: usize) -> StdResult<Self> {
        let layout =
            Layout::array::<(Handle, usize)>(workers).map_err(|_| StdErrorKind::InvalidInput)?;
        let credit = budget
            .reserve(layout.size())
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut runtimes = Vec::new();
        runtimes
            .try_reserve_exact(workers)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if runtimes.capacity() != workers {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        Ok(Self {
            state: Shared::try_new(budget, || ReadinessState {
                active: AtomicUsize::new(0),
                changed: Notify::new(),
                runtimes: Mutex::new(runtimes),
                _credit: credit,
            })?,
        })
    }

    /// Dispatch one side-effect-free challenge on each actual HTTP worker executor.
    /// A worker stalled in synchronous code cannot service this probe.
    pub(crate) async fn check(&self, expected: usize, deadline: Instant) -> StdResult<()> {
        let mut replies = JoinSet::new();
        {
            let workers = self
                .state
                .runtimes
                .lock()
                .map_err(|_| IoError::other("HTTP worker roster poisoned"))?;
            if workers.len() != expected {
                return Err(StdErrorKind::NotConnected.into());
            }
            for (runtime, _) in workers.iter() {
                replies.spawn_on(async {}, runtime);
            }
        }
        time::timeout_at(deadline, async {
            while let Some(result) = replies.join_next().await {
                result.map_err(IoError::other)?;
            }
            Ok(())
        })
        .await
        .map_err(|_| IoError::from(StdErrorKind::TimedOut))?
    }

    /// Wait for every bound listener on every configured worker using the original deadline.
    pub(crate) async fn wait(&self, expected: usize, startup: &StartupContext) -> NGResult<()> {
        loop {
            let changed = self.state.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            startup.check()?;
            if self.state.active.load(Ordering::Acquire) == expected {
                return Ok(());
            }
            tokio::select! {
                biased;
                _ = startup.cancellation.cancelled() => return Err(StartupInterrupted::Cancelled.into()),
                _ = time::sleep_until(Instant::from_std(startup.deadline)) =>
                    return Err(StartupInterrupted::Deadline { deadline: startup.deadline }.into()),
                _ = changed => {}
            }
        }
    }
}

impl<S, Req> Transform<S, Req> for WorkerReadiness
where
    S: Service<Req>,
{
    type Response = S::Response;
    type Error = S::Error;
    type InitError = ();
    type Transform = WorkerService<S>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(WorkerService {
            service,
            state: self.state.clone(),
            reported: Cell::new(false),
            runtime: Handle::current(),
        }))
    }
}

/// Actix owns this service on one worker. Replacing or dropping it withdraws its vote.
pub(crate) struct WorkerService<S> {
    service: S,
    state: Shared<ReadinessState>,
    reported: Cell<bool>,
    runtime: Handle,
}

impl<S> WorkerService<S> {
    fn withdraw(&self) {
        if self.reported.replace(false) {
            let mut workers = self
                .state
                .runtimes
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Some(index) = workers
                .iter()
                .position(|(runtime, _)| runtime.id() == self.runtime.id())
            {
                workers[index].1 -= 1;
                if workers[index].1 == 0 {
                    workers.swap_remove(index);
                }
            }
            self.state.active.fetch_sub(1, Ordering::AcqRel);
            self.state.changed.notify_waiters();
        }
    }
}

impl<S, Req> Service<Req> for WorkerService<S>
where
    S: Service<Req>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let result = self.service.poll_ready(cx);
        match &result {
            Poll::Ready(Ok(())) if !self.reported.get() => {
                let mut workers = self
                    .state
                    .runtimes
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if let Some((_, services)) = workers
                    .iter_mut()
                    .find(|(runtime, _)| runtime.id() == self.runtime.id())
                {
                    *services += 1;
                } else if workers.len() < workers.capacity() {
                    workers.push((self.runtime.clone(), 1));
                } else {
                    // A replacement worker may become ready while its predecessor is retiring.
                    // A live service can vote only when it owns a verified roster slot.
                    return result;
                }
                self.reported.set(true);
                self.state.active.fetch_add(1, Ordering::AcqRel);
                self.state.changed.notify_waiters();
            }
            Poll::Ready(Err(_)) => self.withdraw(),
            _ => {}
        }
        result
    }

    fn call(&self, request: Req) -> Self::Future {
        self.service.call(request)
    }
}

impl<S> Drop for WorkerService<S> {
    fn drop(&mut self) {
        self.withdraw();
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/worker_readiness.rs"]
mod tests;
