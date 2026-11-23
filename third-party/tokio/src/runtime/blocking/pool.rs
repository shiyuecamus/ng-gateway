//! Thread pool for blocking operations

use crate::loom::sync::{Arc, Condvar, Mutex};
use crate::loom::thread;
use crate::runtime::blocking::schedule::BlockingSchedule;
use crate::runtime::blocking::{shutdown, BlockingTask};
use crate::runtime::builder::ThreadNameFn;
use crate::runtime::task::{self, JoinHandle};
use crate::runtime::{Builder, Callback, Handle, BOX_FUTURE_THRESHOLD};
use crate::util::metric_atomics::MetricAtomicUsize;
use crate::util::trace::{blocking_task, SpawnMeta};

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::sync::atomic::Ordering;
use std::time::Duration;

pub(crate) struct BlockingPool {
    spawner: Spawner,
    shutdown_rx: shutdown::Receiver,
}

#[derive(Clone)]
pub(crate) struct Spawner {
    inner: Arc<Inner>,
}

#[derive(Default)]
pub(crate) struct SpawnerMetrics {
    num_threads: MetricAtomicUsize,
    num_idle_threads: MetricAtomicUsize,
    queue_depth: MetricAtomicUsize,
}

impl SpawnerMetrics {
    fn num_threads(&self) -> usize {
        self.num_threads.load(Ordering::Relaxed)
    }

    fn num_idle_threads(&self) -> usize {
        self.num_idle_threads.load(Ordering::Relaxed)
    }

    cfg_unstable_metrics! {
        fn queue_depth(&self) -> usize {
            self.queue_depth.load(Ordering::Relaxed)
        }
    }

    fn inc_num_threads(&self) {
        self.num_threads.increment();
    }

    fn dec_num_threads(&self) {
        self.num_threads.decrement();
    }

    fn inc_num_idle_threads(&self) {
        self.num_idle_threads.increment();
    }

    fn dec_num_idle_threads(&self) -> usize {
        self.num_idle_threads.decrement()
    }

    fn inc_queue_depth(&self) {
        self.queue_depth.increment();
    }

    fn dec_queue_depth(&self) {
        self.queue_depth.decrement();
    }
}

struct Inner {
    /// State shared between worker threads.
    shared: Mutex<Shared>,

    /// Pool threads wait on this.
    condvar: Condvar,

    /// Spawned threads use this name.
    thread_name: ThreadNameFn,

    /// Spawned thread stack size.
    stack_size: Option<usize>,

    /// Call after a thread starts.
    after_start: Option<Callback>,

    /// Call before a thread stops.
    before_stop: Option<Callback>,

    // Maximum number of threads.
    thread_cap: usize,

    // Customizable wait timeout.
    keep_alive: Duration,

    // Metrics about the pool.
    metrics: SpawnerMetrics,
}

struct Shared {
    queue: VecDeque<Task>,
    num_notify: u32,
    shutdown: bool,
    shutdown_tx: Option<shutdown::Sender>,
    /// Prior to shutdown, we clean up `JoinHandles` by having each timed-out
    /// thread join on the previous timed-out thread. This is not strictly
    /// necessary but helps avoid Valgrind false positives, see
    /// <https://github.com/tokio-rs/tokio/commit/646fbae76535e397ef79dbcaacb945d4c829f666>
    /// for more information.
    last_exiting_thread: Option<thread::JoinHandle<()>>,
    /// This holds the `JoinHandles` for all running threads; on shutdown, the thread
    /// calling shutdown handles joining on these.
    worker_threads: HashMap<usize, thread::JoinHandle<()>>,
    /// This is a counter used to iterate `worker_threads` in a consistent order (for loom's
    /// benefit).
    worker_thread_index: usize,
}

/// A blocking task prepared without entering the pool queue.
#[must_use = "submit or drop the owned blocking preparation"]
pub struct PreparedBlockingTask<R> {
    execution: PreparedExecution,
    handle: JoinHandle<R>,
    runtime: Handle,
}

/// Cancel unsubmitted work before releasing its join reference.
struct PreparedExecution(Option<Task>);

impl Drop for PreparedExecution {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            // This guard lives outside the pool's shared-lock scope.
            task.task.shutdown();
        }
    }
}

impl<R: Send + 'static> PreparedBlockingTask<R> {
    /// Prepare the actual task and join handle without scheduling work.
    #[track_caller]
    pub fn new<F>(runtime: &Handle, work: F) -> Self
    where
        F: FnOnce() -> R + Send + 'static,
    {
        let size = std::mem::size_of::<F>();
        let meta = SpawnMeta::new_unnamed(size);
        if size > BOX_FUTURE_THRESHOLD {
            Self::new_inner(runtime, Box::new(work), meta)
        } else {
            Self::new_inner(runtime, work, meta)
        }
    }

    #[track_caller]
    fn new_inner<F>(runtime: &Handle, work: F, meta: SpawnMeta<'_>) -> Self
    where
        F: FnOnce() -> R + Send + 'static,
    {
        let id = task::Id::next();
        let future =
            blocking_task::<F, BlockingTask<F>>(BlockingTask::new(work), meta, id.as_u64());
        let (task, handle) = task::unowned(
            future,
            BlockingSchedule::new(runtime),
            id,
            task::SpawnLocation::capture(),
        );
        Self {
            execution: PreparedExecution(Some(Task::new(task, Mandatory::NonMandatory))),
            handle,
            runtime: runtime.clone(),
        }
    }

    /// Submit once, retaining the same unqueued owner on refusal.
    /// Pool shutdown returns `BrokenPipe`; native thread errors retain their kind.
    /// Dropping a refused preparation destroys its callback outside the pool lock.
    pub fn try_spawn(mut self) -> Result<JoinHandle<R>, (io::Error, Self)> {
        let result = self
            .runtime
            .inner
            .blocking_spawner()
            .try_enqueue_task(&mut self.execution.0, &self.runtime);
        match result {
            Ok(()) => Ok(self.handle),
            Err(error) => {
                let error = match error {
                    SpawnError::ShuttingDown => {
                        io::Error::new(io::ErrorKind::BrokenPipe, "blocking pool shutting down")
                    }
                    SpawnError::NoThreads(error) => error,
                };
                Err((error, self))
            }
        }
    }
}

impl<R> fmt::Debug for PreparedBlockingTask<R> {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("PreparedBlockingTask")
            .field("task_id", &self.handle.id())
            .finish_non_exhaustive()
    }
}

pub(crate) struct Task {
    task: task::UnownedTask<BlockingSchedule>,
    mandatory: Mandatory,
}

#[derive(PartialEq, Eq)]
pub(crate) enum Mandatory {
    #[cfg_attr(not(feature = "fs"), allow(dead_code))]
    Mandatory,
    NonMandatory,
}

pub(crate) enum SpawnError {
    /// Pool is shutting down and the task was not scheduled
    ShuttingDown,
    /// There are no worker threads available to take the task
    /// and the OS failed to spawn a new one
    NoThreads(io::Error),
}

impl From<SpawnError> for io::Error {
    fn from(e: SpawnError) -> Self {
        match e {
            SpawnError::ShuttingDown => {
                io::Error::new(io::ErrorKind::Other, "blocking pool shutting down")
            }
            SpawnError::NoThreads(e) => e,
        }
    }
}

impl Task {
    pub(crate) fn new(task: task::UnownedTask<BlockingSchedule>, mandatory: Mandatory) -> Task {
        Task { task, mandatory }
    }

    fn run(self) {
        self.task.run();
    }

    fn shutdown_or_run_if_mandatory(self) {
        match self.mandatory {
            Mandatory::NonMandatory => self.task.shutdown(),
            Mandatory::Mandatory => self.task.run(),
        }
    }
}

const KEEP_ALIVE: Duration = Duration::from_secs(10);

/// Runs the provided function on an executor dedicated to blocking operations.
/// Tasks will be scheduled as non-mandatory, meaning they may not get executed
/// in case of runtime shutdown.
#[track_caller]
#[cfg_attr(target_os = "wasi", allow(dead_code))]
pub(crate) fn spawn_blocking<F, R>(func: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let rt = Handle::current();
    rt.spawn_blocking(func)
}

cfg_fs! {
    #[cfg_attr(any(
        all(loom, not(test)), // the function is covered by loom tests
        test
    ), allow(dead_code))]
    /// Runs the provided function on an executor dedicated to blocking
    /// operations. Tasks will be scheduled as mandatory, meaning they are
    /// guaranteed to run unless a shutdown is already taking place. In case a
    /// shutdown is already taking place, `None` will be returned.
    pub(crate) fn spawn_mandatory_blocking<F, R>(func: F) -> Option<JoinHandle<R>>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let rt = Handle::current();
        rt.inner.blocking_spawner().spawn_mandatory_blocking(&rt, func)
    }
}

// ===== impl BlockingPool =====

impl BlockingPool {
    pub(crate) fn new(builder: &Builder, thread_cap: usize) -> BlockingPool {
        let (shutdown_tx, shutdown_rx) = shutdown::channel();
        let keep_alive = builder.keep_alive.unwrap_or(KEEP_ALIVE);

        BlockingPool {
            spawner: Spawner {
                inner: Arc::new(Inner {
                    shared: Mutex::new(Shared {
                        queue: VecDeque::new(),
                        num_notify: 0,
                        shutdown: false,
                        shutdown_tx: Some(shutdown_tx),
                        last_exiting_thread: None,
                        worker_threads: HashMap::new(),
                        worker_thread_index: 0,
                    }),
                    condvar: Condvar::new(),
                    thread_name: builder.thread_name.clone(),
                    stack_size: builder.thread_stack_size,
                    after_start: builder.after_start.clone(),
                    before_stop: builder.before_stop.clone(),
                    thread_cap,
                    keep_alive,
                    metrics: SpawnerMetrics::default(),
                }),
            },
            shutdown_rx,
        }
    }

    pub(crate) fn spawner(&self) -> &Spawner {
        &self.spawner
    }

    pub(crate) fn shutdown(&mut self, timeout: Option<Duration>) {
        let mut shared = self.spawner.inner.shared.lock();

        // The function can be called multiple times. First, by explicitly
        // calling `shutdown` then by the drop handler calling `shutdown`. This
        // prevents shutting down twice.
        if shared.shutdown {
            return;
        }

        shared.shutdown = true;
        shared.shutdown_tx = None;
        self.spawner.inner.condvar.notify_all();

        let last_exited_thread = std::mem::take(&mut shared.last_exiting_thread);
        let workers = std::mem::take(&mut shared.worker_threads);

        drop(shared);

        if self.shutdown_rx.wait(timeout) {
            let _ = last_exited_thread.map(thread::JoinHandle::join);

            // Loom requires that execution be deterministic, so sort by thread ID before joining.
            // (HashMaps use a randomly-seeded hash function, so the order is nondeterministic)
            #[cfg(loom)]
            let workers: Vec<(usize, thread::JoinHandle<()>)> = {
                let mut workers: Vec<_> = workers.into_iter().collect();
                workers.sort_by_key(|(id, _)| *id);
                workers
            };

            for (_id, handle) in workers {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for BlockingPool {
    fn drop(&mut self) {
        self.shutdown(None);
    }
}

impl fmt::Debug for BlockingPool {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("BlockingPool").finish()
    }
}

// ===== impl Spawner =====

impl Spawner {
    #[track_caller]
    pub(crate) fn spawn_blocking<F, R>(&self, rt: &Handle, func: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let fn_size = std::mem::size_of::<F>();
        let (join_handle, spawn_result) = if fn_size > BOX_FUTURE_THRESHOLD {
            self.spawn_blocking_inner(
                Box::new(func),
                Mandatory::NonMandatory,
                SpawnMeta::new_unnamed(fn_size),
                rt,
            )
        } else {
            self.spawn_blocking_inner(
                func,
                Mandatory::NonMandatory,
                SpawnMeta::new_unnamed(fn_size),
                rt,
            )
        };

        match spawn_result {
            Ok(()) => join_handle,
            // Compat: do not panic here, return the join_handle even though it will never resolve
            Err(SpawnError::ShuttingDown) => join_handle,
            Err(SpawnError::NoThreads(e)) => {
                panic!("OS can't spawn worker thread: {e}")
            }
        }
    }

    cfg_fs! {
        #[track_caller]
        #[cfg_attr(any(
            all(loom, not(test)), // the function is covered by loom tests
            test
        ), allow(dead_code))]
        pub(crate) fn spawn_mandatory_blocking<F, R>(&self, rt: &Handle, func: F) -> Option<JoinHandle<R>>
        where
            F: FnOnce() -> R + Send + 'static,
            R: Send + 'static,
        {
            let fn_size = std::mem::size_of::<F>();
            let (join_handle, spawn_result) = if fn_size > BOX_FUTURE_THRESHOLD {
                self.spawn_blocking_inner(
                    Box::new(func),
                    Mandatory::Mandatory,
                    SpawnMeta::new_unnamed(fn_size),
                    rt,
                )
            } else {
                self.spawn_blocking_inner(
                    func,
                    Mandatory::Mandatory,
                    SpawnMeta::new_unnamed(fn_size),
                    rt,
                )
            };

            if spawn_result.is_ok() {
                Some(join_handle)
            } else {
                None
            }
        }
    }

    #[track_caller]
    pub(crate) fn spawn_blocking_inner<F, R>(
        &self,
        func: F,
        is_mandatory: Mandatory,
        spawn_meta: SpawnMeta<'_>,
        rt: &Handle,
    ) -> (JoinHandle<R>, Result<(), SpawnError>)
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let id = task::Id::next();
        let fut =
            blocking_task::<F, BlockingTask<F>>(BlockingTask::new(func), spawn_meta, id.as_u64());

        let (task, handle) = task::unowned(
            fut,
            BlockingSchedule::new(rt),
            id,
            task::SpawnLocation::capture(),
        );

        let spawned = self.spawn_task(Task::new(task, is_mandatory), rt);
        (handle, spawned)
    }

    fn spawn_task(&self, task: Task, rt: &Handle) -> Result<(), SpawnError> {
        let mut execution = PreparedExecution(Some(task));
        let result = self.try_enqueue_task(&mut execution.0, rt);
        // Refusal and unwinding cancel only after the helper releases its mutex.
        drop(execution);
        result
    }

    fn try_enqueue_task(&self, pending: &mut Option<Task>, rt: &Handle) -> Result<(), SpawnError> {
        if pending.is_none() {
            return Err(SpawnError::NoThreads(io::ErrorKind::InvalidInput.into()));
        }
        let mut shared = self.inner.shared.lock();
        if shared.shutdown {
            return Err(SpawnError::ShuttingDown);
        }
        let notify_idle = self.inner.metrics.num_idle_threads() != 0;
        if !notify_idle && self.inner.metrics.num_threads() < self.inner.thread_cap {
            let Some(shutdown_tx) = shared.shutdown_tx.clone() else {
                return Err(SpawnError::ShuttingDown);
            };
            let id = shared.worker_thread_index;
            // User thread-name callbacks and native creation precede taking
            // the task from its caller-owned cancellation guard.
            match self.spawn_thread(shutdown_tx, rt, id) {
                Ok(handle) => {
                    self.inner.metrics.inc_num_threads();
                    shared.worker_thread_index += 1;
                    shared.worker_threads.insert(id, handle);
                }
                Err(ref error)
                    if is_temporary_os_thread_error(error)
                        && self.inner.metrics.num_threads() > 0 =>
                {
                    // An existing busy worker can still accept this task.
                }
                Err(error) => return Err(SpawnError::NoThreads(error)),
            }
        }
        // No user callback or thread-creation refusal remains after this point.
        let Some(task) = pending.take() else {
            return Err(SpawnError::NoThreads(io::ErrorKind::InvalidInput.into()));
        };
        shared.queue.push_back(task);
        self.inner.metrics.inc_queue_depth();
        if notify_idle {
            self.inner.metrics.dec_num_idle_threads();
            shared.num_notify += 1;
            self.inner.condvar.notify_one();
        }
        Ok(())
    }

    fn spawn_thread(
        &self,
        shutdown_tx: shutdown::Sender,
        rt: &Handle,
        id: usize,
    ) -> io::Result<thread::JoinHandle<()>> {
        let mut builder = thread::Builder::new().name((self.inner.thread_name)());

        if let Some(stack_size) = self.inner.stack_size {
            builder = builder.stack_size(stack_size);
        }

        let rt = rt.clone();

        builder.spawn(move || {
            // Only the reference should be moved into the closure
            let _enter = rt.enter();
            rt.inner.blocking_spawner().inner.run(id);
            drop(shutdown_tx);
        })
    }
}

cfg_unstable_metrics! {
    impl Spawner {
        pub(crate) fn num_threads(&self) -> usize {
            self.inner.metrics.num_threads()
        }

        pub(crate) fn num_idle_threads(&self) -> usize {
            self.inner.metrics.num_idle_threads()
        }

        pub(crate) fn queue_depth(&self) -> usize {
            self.inner.metrics.queue_depth()
        }
    }
}

// Tells whether the error when spawning a thread is temporary.
#[inline]
fn is_temporary_os_thread_error(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::WouldBlock)
}

impl Inner {
    fn run(&self, worker_thread_id: usize) {
        if let Some(f) = &self.after_start {
            f();
        }

        let mut shared = self.shared.lock();
        let mut join_on_thread = None;
        // is this thread currently counted in `num_idle_threads`?
        let mut is_counted_idle;

        'main: loop {
            // BUSY
            while let Some(task) = shared.queue.pop_front() {
                self.metrics.dec_queue_depth();
                drop(shared);
                task.run();

                shared = self.shared.lock();
            }

            // IDLE
            self.metrics.inc_num_idle_threads();
            // mark this thread as currently counted in `num_idle_threads`.
            is_counted_idle = true;

            while !shared.shutdown {
                let lock_result = self.condvar.wait_timeout(shared, self.keep_alive).unwrap();

                shared = lock_result.0;
                let timeout_result = lock_result.1;

                if shared.num_notify != 0 {
                    // We have received a legitimate wakeup,
                    // acknowledge it by decrementing the counter
                    // and transition to the BUSY state.
                    shared.num_notify -= 1;
                    // since this is a legitimate wakeup,
                    // the `Spawner::spawn_task` has already decremented `num_idle_threads`.
                    is_counted_idle = false;
                    break;
                }

                // Even if the condvar "timed out", if the pool is entering the
                // shutdown phase, we want to perform the cleanup logic.
                if !shared.shutdown && timeout_result.timed_out() {
                    // We'll join the prior timed-out thread's JoinHandle after dropping the lock.
                    // This isn't done when shutting down, because the thread calling shutdown will
                    // handle joining everything.
                    let my_handle = shared.worker_threads.remove(&worker_thread_id);
                    join_on_thread = std::mem::replace(&mut shared.last_exiting_thread, my_handle);

                    break 'main;
                }

                // Spurious wakeup detected, go back to sleep.
            }

            if shared.shutdown {
                // Drain the queue
                while let Some(task) = shared.queue.pop_front() {
                    self.metrics.dec_queue_depth();
                    drop(shared);

                    task.shutdown_or_run_if_mandatory();

                    shared = self.shared.lock();
                }

                break;
            }
        }

        // Thread exit
        self.metrics.dec_num_threads();

        // Is this thread currently counted in `num_idle_threads`?
        if is_counted_idle {
            // `num_idle_threads` should now be tracked exactly, panic
            // with a descriptive message if it is not the
            // case.
            let prev_idle = self.metrics.dec_num_idle_threads();
            assert_ne!(
                prev_idle, 0,
                "`num_idle_threads` underflowed on thread exit"
            );
        }

        if shared.shutdown && self.metrics.num_threads() == 0 {
            self.condvar.notify_one();
        }

        drop(shared);

        if let Some(f) = &self.before_stop {
            f();
        }

        if let Some(handle) = join_on_thread {
            let _ = handle.join();
        }
    }
}

impl fmt::Debug for Spawner {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("blocking::Spawner").finish()
    }
}

#[cfg(all(test, not(loom)))]
mod prepared_tests {
    use super::{Mandatory, PreparedBlockingTask};
    use crate::runtime::Builder;
    use std::{
        collections::VecDeque,
        io,
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc, Arc,
        },
        thread,
        time::{Duration, Instant},
    };

    struct Retained(mpsc::Sender<()>);
    impl Drop for Retained {
        fn drop(&mut self) {
            let _delivered = self.0.send(());
        }
    }

    #[test]
    fn unsubmitted_and_refused_owners_retire_captures_without_running() -> io::Result<()> {
        let runtime = Builder::new_current_thread().build()?;
        let (retired, observed) = mpsc::channel();
        let executed = Arc::new(AtomicBool::new(false));
        let ran = Arc::clone(&executed);
        let captured = Retained(retired.clone());
        let unsubmitted = PreparedBlockingTask::new(runtime.handle(), move || {
            let _captured = captured;
            ran.store(true, Ordering::Release);
            panic!("unsubmitted work must not run");
        });
        drop(unsubmitted);
        observed
            .recv_timeout(Duration::from_secs(2))
            .map_err(io::Error::other)?;
        assert!(!executed.load(Ordering::Acquire));
        let captured = Retained(retired);
        let ran = Arc::clone(&executed);
        let prepared = PreparedBlockingTask::new(runtime.handle(), move || {
            let _captured = captured;
            ran.store(true, Ordering::Release);
            panic!("refused work must not run");
        });
        let id = prepared.handle.id();
        drop(runtime);
        let (error, same_owner) = prepared.try_spawn().expect_err("closed pool refuses work");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(same_owner.handle.id(), id);
        assert!(matches!(
            observed.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        let (error, same_owner) = same_owner
            .try_spawn()
            .expect_err("same closed pool refuses retry");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(same_owner.handle.id(), id);
        drop(same_owner);
        observed
            .recv_timeout(Duration::from_secs(2))
            .map_err(io::Error::other)?;
        assert!(!executed.load(Ordering::Acquire));
        Ok(())
    }

    /// Preserve the former intrusive-queue regression on the official task wrapper.
    #[test]
    fn queue_shutdown_keeps_fifo_and_mandatory_policy() -> io::Result<()> {
        let runtime = Builder::new_current_thread().build()?;
        let (retired, retired_rx) = mpsc::channel();
        let (observed, observed_rx) = mpsc::channel();
        let mut queue = VecDeque::new();
        let mut results = Vec::new();
        for (value, mandatory) in [(1, true), (2, false), (3, true)] {
            let input = Retained(retired.clone());
            let observed = observed.clone();
            let prepared = PreparedBlockingTask::new(runtime.handle(), move || -> io::Result<_> {
                drop(input);
                observed.send(value).map_err(io::Error::other)?;
                Ok(value)
            });
            let PreparedBlockingTask {
                mut execution,
                handle,
                runtime: _,
            } = prepared;
            let mut task = execution.0.take().ok_or(io::ErrorKind::InvalidData)?;
            task.mandatory = if mandatory {
                Mandatory::Mandatory
            } else {
                Mandatory::NonMandatory
            };
            queue.push_back(task);
            results.push((value, mandatory, handle));
        }
        {
            let _entered = runtime.enter();
            while let Some(task) = queue.pop_front() {
                task.shutdown_or_run_if_mandatory();
            }
        }
        assert!(queue.is_empty());
        for (value, mandatory, result) in results {
            retired_rx
                .recv_timeout(Duration::from_secs(2))
                .map_err(io::Error::other)?;
            let result = runtime.block_on(result);
            if mandatory {
                assert_eq!(result.map_err(io::Error::other)??, value);
            } else {
                assert!(matches!(result, Err(error) if error.is_cancelled()));
            }
        }
        assert_eq!(observed_rx.try_iter().collect::<Vec<_>>(), vec![1, 3]);
        Ok(())
    }

    /// The actual unsubmitted guards cancel every task before its independent join settles.
    #[test]
    fn final_preparation_owners_cancel_every_callback_before_join() -> io::Result<()> {
        let runtime = Builder::new_current_thread().build()?;
        let (retired, retired_rx) = mpsc::channel();
        let (observed, observed_rx) = mpsc::channel();
        let mut owners = Vec::new();
        let mut results = Vec::new();
        for value in 0..3 {
            let input = Retained(retired.clone());
            let observed = observed.clone();
            let prepared = PreparedBlockingTask::new(runtime.handle(), move || {
                drop(input);
                observed.send(value)
            });
            let PreparedBlockingTask {
                mut execution,
                handle,
                runtime: _,
            } = prepared;
            if value == 1 {
                execution
                    .0
                    .as_mut()
                    .ok_or(io::ErrorKind::InvalidData)?
                    .mandatory = Mandatory::Mandatory;
            }
            owners.push(execution);
            results.push(handle);
        }
        drop(owners);
        for result in results {
            retired_rx
                .recv_timeout(Duration::from_secs(2))
                .map_err(io::Error::other)?;
            assert!(matches!(runtime.block_on(result), Err(error) if error.is_cancelled()));
        }
        assert!(observed_rx.try_iter().next().is_none());
        Ok(())
    }

    /// Accepted busy-queue work reaches a terminal join before full runtime shutdown returns.
    #[test]
    fn runtime_shutdown_joins_accepted_queue_and_retires_all_captures() -> io::Result<()> {
        let runtime = Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()?;
        let handle = runtime.handle().clone();
        let (retired, retired_rx) = mpsc::channel();
        let (started, entered) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let first_input = Retained(retired.clone());
        let first = runtime.spawn_blocking(move || -> io::Result<()> {
            let _input = first_input;
            started.send(()).map_err(io::Error::other)?;
            released
                .recv_timeout(Duration::from_secs(5))
                .map_err(io::Error::other)
        });
        entered
            .recv_timeout(Duration::from_secs(2))
            .map_err(io::Error::other)?;
        let mut results = Vec::new();
        for value in 0..3 {
            let input = Retained(retired.clone());
            let prepared = PreparedBlockingTask::new(&handle, move || {
                drop(input);
                value
            });
            results.push(prepared.try_spawn().map_err(|(error, refused)| {
                drop(refused);
                error
            })?);
        }
        let shutdown = thread::Builder::new().spawn(move || drop(runtime))?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let closing = loop {
            if handle.inner.blocking_spawner().inner.shared.lock().shutdown {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::yield_now();
        };
        let released = release.send(());
        let joined = shutdown.join();
        assert!(
            closing,
            "runtime did not enter shutdown within the bounded wait"
        );
        released.map_err(io::Error::other)?;
        joined.map_err(|_| io::ErrorKind::Other)?;
        let observer = Builder::new_current_thread().build()?;
        observer.block_on(first).map_err(io::Error::other)??;
        for (value, result) in results.into_iter().enumerate() {
            assert_eq!(observer.block_on(result).map_err(io::Error::other)?, value);
        }
        for _ in 0..4 {
            retired_rx
                .recv_timeout(Duration::from_secs(2))
                .map_err(io::Error::other)?;
        }
        assert!(matches!(
            retired_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        Ok(())
    }

    #[test]
    fn full_thread_cap_preserves_fifo_acceptance_with_public_work() -> io::Result<()> {
        let runtime = Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()?;
        let (started, entered) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let first = runtime.spawn_blocking(move || -> io::Result<()> {
            started.send(()).map_err(io::Error::other)?;
            released
                .recv_timeout(Duration::from_secs(2))
                .map_err(io::Error::other)
        });
        entered
            .recv_timeout(Duration::from_secs(2))
            .map_err(io::Error::other)?;
        let (ordered, observed) = mpsc::channel();
        let prepared_order = ordered.clone();
        let prepared = PreparedBlockingTask::new(runtime.handle(), move || prepared_order.send(1));
        let second = prepared.try_spawn().map_err(|(error, refused)| {
            drop(refused);
            error
        })?;
        let third = runtime.spawn_blocking(move || ordered.send(2));
        release.send(()).map_err(io::Error::other)?;
        runtime.block_on(first).map_err(io::Error::other)??;
        runtime
            .block_on(second)
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
        runtime
            .block_on(third)
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
        assert_eq!(
            observed
                .recv_timeout(Duration::from_secs(2))
                .map_err(io::Error::other)?,
            1
        );
        assert_eq!(
            observed
                .recv_timeout(Duration::from_secs(2))
                .map_err(io::Error::other)?,
            2
        );
        Ok(())
    }
}
