//! A fixed pool for synchronous CPU work, joined through the host's native thread owner.

use crate::{
    admission::{
        blocking::{BlockingCompletion, BlockingJob, BlockingResult, BlockingWork},
        native::NativeJoinScope,
        ByteBudget, ByteLease,
    },
    allocation::Shared,
};
use std::{
    alloc::Layout,
    collections::VecDeque,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{Condvar, Mutex},
    thread::Builder,
};
use tokio::runtime::Handle;

struct Accepted {
    work: BlockingWork,
    permit: CpuSlot,
}

struct CpuSlot(Shared<Queue>);

impl Drop for CpuSlot {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .outstanding -= 1;
    }
}

struct State {
    jobs: VecDeque<Accepted>,
    outstanding: usize,
    closed: bool,
    failed: bool,
}

struct Queue {
    state: Mutex<State>,
    changed: Condvar,
    _storage: ByteLease,
}

impl Queue {
    fn close(&self, failed: bool) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.closed = true;
        state.failed |= failed;
        self.changed.notify_all();
    }

    fn next(&self) -> Option<Accepted> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut state = self
            .changed
            .wait_while(state, |state| state.jobs.is_empty() && !state.closed)
            .unwrap_or_else(|poison| poison.into_inner());
        state.jobs.pop_front()
    }

    fn run(&self) {
        while let Some(Accepted { work, permit }) = self.next() {
            let (job, completion): (BlockingJob, BlockingCompletion) = work.into();
            let result = catch_unwind(AssertUnwindSafe(|| job.run()));
            if result.is_err() {
                self.close(true);
                let pending = {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    mem::take(&mut state.jobs)
                };
                for pending in pending {
                    let (job, done): (BlockingJob, BlockingCompletion) = pending.work.into();
                    drop(job);
                    drop(pending.permit);
                    done.reject(StdErrorKind::BrokenPipe.into());
                }
                drop(permit);
                completion.reject(IoError::other("CPU job panicked"));
                return;
            }
            drop(permit);
            completion.finish();
        }
    }
}

/// The application owns a fixed set of native workers. Count permits cover queued and
/// executing jobs together. Each submission and its result hold their original byte credit.
pub struct CpuPool {
    queue: Shared<Queue>,
    threads: NativeJoinScope,
}

impl CpuPool {
    /// Register each native join before its thread starts. A partial startup closes and joins
    /// the workers already registered before returning the original failure.
    pub async fn start(runtime: &Handle, original: &ByteBudget, workers: usize) -> StdResult<Self> {
        if workers == 0 {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let bytes = Layout::array::<Accepted>(workers)
            .map_err(|_| StdErrorKind::InvalidInput)?
            .size();
        let storage = original.reserve(bytes).ok_or(StdErrorKind::OutOfMemory)?;
        let mut jobs = VecDeque::new();
        jobs.try_reserve_exact(workers)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if jobs.capacity() != workers {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let pool = Self {
            queue: Shared::try_new(original, || Queue {
                state: Mutex::new(State {
                    jobs,
                    outstanding: 0,
                    closed: false,
                    failed: false,
                }),
                changed: Condvar::new(),
                _storage: storage,
            })?,
            threads: NativeJoinScope::new(runtime, original, workers)?,
        };
        for index in 0..workers {
            let work = pool.queue.clone();
            let stop = pool.queue.clone();
            let thread = Builder::new().name(format!("gateway-cpu-{index}"));
            if let Err(start) = pool
                .threads
                .spawn(thread, move || stop.close(false), move || work.run())
                .await
            {
                pool.shutdown().await.map_err(|cleanup| {
                    IoError::other(format!(
                        "CPU worker startup failed ({start}); rollback failed ({cleanup})"
                    ))
                })?;
                return Err(start);
            }
        }
        Ok(pool)
    }

    /// Refuse before constructing the callback if all work slots are owned. Variable-size
    /// captures must carry their input leases. A departed waiter can skip work still queued;
    /// once the callback starts only its real return (or unwind) can release its permit.
    pub fn submit<F, T>(&self, make: impl FnOnce() -> F) -> StdResult<BlockingResult<T>>
    where
        F: FnOnce() -> StdResult<T> + Send + 'static,
        T: Send + 'static,
    {
        let permit = {
            let mut state = self
                .queue
                .state
                .lock()
                .map_err(|_| IoError::other("CPU work queue poisoned"))?;
            if state.closed {
                return Err(StdErrorKind::BrokenPipe.into());
            }
            if state.outstanding >= state.jobs.capacity() {
                return Err(StdErrorKind::WouldBlock.into());
            }
            state.outstanding += 1;
            CpuSlot(self.queue.clone())
        };
        let (work, result) = BlockingWork::new(self.threads.budget(), make)?;
        {
            let mut state = self
                .queue
                .state
                .lock()
                .map_err(|_| IoError::other("CPU work queue poisoned"))?;
            if state.closed {
                return Err(StdErrorKind::BrokenPipe.into());
            }
            state.jobs.push_back(Accepted { work, permit });
        }
        self.queue.changed.notify_one();
        Ok(result)
    }

    /// Close admission, drain accepted callbacks and join through OS thread-local destruction.
    /// Dropping a shutdown waiter leaves the native join permissions in this same pool.
    pub async fn shutdown(&self) -> StdResult<()> {
        self.queue.close(false);
        self.threads.shutdown().await?;
        if self
            .queue
            .state
            .lock()
            .map_err(|_| IoError::other("CPU work queue poisoned"))?
            .failed
        {
            return Err(IoError::other("CPU worker failed"));
        }
        Ok(())
    }
}

impl Drop for CpuPool {
    fn drop(&mut self) {
        self.queue.close(false);
    }
}
