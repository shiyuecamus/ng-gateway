//! Bounded registration and continuous joining of application component owners.

use crate::{
    admission::{future::AdmittedFuture, ByteBudget},
    allocation::{Buffer, Shared},
    cancellation::Cancellation,
};
use ng_gateway_models::lifecycle::{
    FaultScope, TaskCancellation, TaskExit, TaskInstanceKey, TaskLifetime, TaskOwner, TaskRole,
    TaskSpec,
};
use std::{
    error::Error,
    fmt::{Debug, Display, Formatter, Result as FmtResult},
    future::{poll_fn, Future},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    task::{Context, Poll},
};
use tokio::{
    runtime::Handle,
    sync::Notify,
    task::{JoinError, JoinHandle},
};

enum Cause<E> {
    Work(E),
    Join(JoinError),
}

struct Terminal<E> {
    exit: TaskExit,
    cause: Option<Cause<E>>,
}

struct Completion<E> {
    spec: TaskSpec,
    stopping: AtomicBool,
    terminal: OnceLock<Terminal<E>>,
    changed: Notify,
}

/// Any number of waiters may inspect one original result. Dropping a waiter leaves the join owned.
pub struct TaskTicket<E: 'static>(Shared<Completion<E>>);

impl<E> Clone for TaskTicket<E> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<E> TaskTicket<E> {
    /// Business identity from admission, including the immutable generation.
    pub fn key(&self) -> TaskInstanceKey {
        self.0.spec.key
    }

    /// Mark the exact instance before requesting component-specific shutdown.
    pub fn expect_stop(&self) {
        self.0.stopping.store(true, Ordering::Release);
    }

    /// Wait for the supervisor to reap the actual handle.
    pub async fn wait(&self) -> Result<TaskExit, TaskFailure<E>> {
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(terminal) = self.0.terminal.get() {
                return match terminal.exit {
                    TaskExit::Completed | TaskExit::Stopped | TaskExit::CancelledAtStop => {
                        Ok(terminal.exit)
                    }
                    _ => Err(TaskFailure(self.clone())),
                };
            }
            changed.await;
        }
    }
}

/// Retains the original task error or Tokio join error in the admitted completion slot.
pub struct TaskFailure<E: 'static>(TaskTicket<E>);
impl<E> TaskFailure<E> {
    pub fn exit(&self) -> Option<TaskExit> {
        self.0 .0.terminal.get().map(|terminal| terminal.exit)
    }
}
impl<E> Debug for TaskFailure<E> {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("TaskFailure")
            .field("instance", &self.0.key())
            .field("exit", &self.exit())
            .finish()
    }
}
impl<E> Display for TaskFailure<E> {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "task {:?} exited with {:?}", self.0.key(), self.exit())
    }
}
impl<E: Error + 'static> Error for TaskFailure<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self.0 .0.terminal.get()?.cause.as_ref()? {
            Cause::Work(error) => Some(error),
            Cause::Join(error) => Some(error),
        }
    }
}

enum Slot<E: 'static> {
    Vacant,
    Running {
        ticket: TaskTicket<E>,
        handle: JoinHandle<Terminal<E>>,
        superseded: bool,
        abort_requested: bool,
    },
    Fault {
        ticket: TaskTicket<E>,
        critical: bool,
    },
}

struct State<E: 'static> {
    slots: Buffer<Slot<E>>,
    closed: bool,
    cursor: usize,
    joined: u64,
    faults: u64,
    completed: [Option<(TaskSpec, TaskExit)>; TaskRole::COUNT],
}

enum Reaped {
    Joined,
    Critical,
    Drained,
}

/// The app drives this registry throughout startup, normal service and component retirement.
/// Successful one-shot jobs vacate their slots immediately. Fault evidence keeps its reserved
/// slot, so repeated failures have a bounded cost and cannot silently evict an earlier cause.
pub struct TaskRegistry<E: 'static> {
    original: ByteBudget,
    host: Handle,
    state: Mutex<State<E>>,
    changed: Notify,
    failure: Cancellation,
}

impl<E: Send + Sync + 'static> TaskRegistry<E> {
    /// Reserve the entire index in the original CPU/runtime accounting domain.
    pub fn new(
        original: &ByteBudget,
        host: Handle,
        capacity: usize,
        failure: Cancellation,
    ) -> StdResult<Self> {
        if capacity == 0 {
            return Err(StdErrorKind::InvalidInput.into());
        }
        Ok(Self {
            original: original.clone(),
            host,
            failure,
            changed: Notify::new(),
            state: Mutex::new(State {
                slots: Buffer::try_new(original, capacity, |_| Slot::Vacant)?,
                closed: false,
                cursor: 0,
                joined: 0,
                faults: 0,
                completed: [None; TaskRole::COUNT],
            }),
        })
    }

    /// Validate key and capacity before constructing the future, then install its actual handle.
    pub fn register<F>(&self, spec: TaskSpec, make: impl FnOnce() -> F) -> StdResult<TaskTicket<E>>
    where
        F: Future<Output = Result<(), E>> + Send + 'static,
    {
        let mut state = self
            .state
            .lock()
            .map_err(|_| IoError::other("task registry poisoned"))?;
        if state.closed {
            return Err(StdErrorKind::BrokenPipe.into());
        }
        if spec.key.generation == 0 {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let mut vacant = None;
        for (index, slot) in state.slots.iter().enumerate() {
            let ticket = match slot {
                Slot::Running { ticket, .. } | Slot::Fault { ticket, .. } => ticket,
                Slot::Vacant => {
                    vacant.get_or_insert(index);
                    continue;
                }
            };
            let existing = ticket.key();
            if existing.role == spec.key.role
                && existing.owner == spec.key.owner
                && existing.generation >= spec.key.generation
            {
                return Err(StdErrorKind::AlreadyExists.into());
            }
        }
        let index = vacant.ok_or(StdErrorKind::WouldBlock)?;
        let ticket = TaskTicket(Shared::try_new(&self.original, || Completion {
            spec,
            stopping: AtomicBool::new(false),
            terminal: OnceLock::new(),
            changed: Notify::new(),
        })?);
        let completion = ticket.0.clone();
        let future = AdmittedFuture::new(&self.original, || {
            let work = make();
            async move {
                let (exit, cause) = match work.await {
                    Ok(()) if completion.stopping.load(Ordering::Acquire) => {
                        (TaskExit::Stopped, None)
                    }
                    Ok(()) if spec.lifetime == TaskLifetime::Once => (TaskExit::Completed, None),
                    Ok(()) => (TaskExit::UnexpectedReturn, None),
                    Err(error) => (TaskExit::Failed, Some(Cause::Work(error))),
                };
                // Lock in the exit at the task boundary. Reaping may be delayed until
                // after the process has asked the already finished component to stop.
                Terminal { exit, cause }
            }
        })
        .ok_or(StdErrorKind::OutOfMemory)?;
        for slot in state.slots.iter_mut() {
            if let Slot::Running {
                ticket, superseded, ..
            } = slot
            {
                let prior = ticket.key();
                if prior.role == spec.key.role && prior.owner == spec.key.owner {
                    *superseded = true;
                }
            }
        }
        state.slots[index] = Slot::Running {
            ticket: ticket.clone(),
            handle: self.host.spawn(future),
            superseded: false,
            abort_requested: false,
        };
        drop(state);
        self.changed.notify_one();
        Ok(ticket)
    }

    /// Close new admissions without aborting any native or business owner.
    pub fn close(&self) {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .closed = true;
        self.changed.notify_waiters();
    }

    fn poll_one(&self, cx: &mut Context<'_>) -> Poll<StdResult<Reaped>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| IoError::other("task registry poisoned"))?;
        let count = state.slots.len();
        let mut running = false;
        for offset in 0..count {
            let index = (state.cursor + offset) % count;
            let Slot::Running {
                ticket,
                handle,
                superseded,
                abort_requested,
            } = &mut state.slots[index]
            else {
                continue;
            };
            running = true;
            let Poll::Ready(outcome) = Pin::new(handle).poll(cx) else {
                continue;
            };
            let terminal = match outcome {
                Ok(terminal) => terminal,
                Err(error) => Terminal {
                    exit: if error.is_panic() {
                        TaskExit::Panicked
                    } else if *abort_requested {
                        TaskExit::CancelledAtStop
                    } else {
                        TaskExit::Cancelled
                    },
                    cause: Some(Cause::Join(error)),
                },
            };
            let exit = terminal.exit;
            let fault = !matches!(
                exit,
                TaskExit::Stopped | TaskExit::Completed | TaskExit::CancelledAtStop
            );
            let critical =
                fault && !*superseded && ticket.0.spec.fault_scope == FaultScope::Process;
            let spec = ticket.0.spec;
            let _ = ticket.0.terminal.set(terminal);
            ticket.0.changed.notify_waiters();
            state.slots[index] = if fault {
                Slot::Fault {
                    ticket: ticket.clone(),
                    critical,
                }
            } else {
                Slot::Vacant
            };
            state.joined = state.joined.saturating_add(1);
            if fault {
                state.faults = state.faults.saturating_add(1);
            } else if matches!(spec.key.owner, TaskOwner::Process(_)) {
                let last = &mut state.completed[spec.key.role as usize];
                if last.is_none_or(|(prior, _)| prior.key.generation <= spec.key.generation) {
                    *last = Some((spec, exit));
                }
            }
            state.cursor = (index + 1) % count;
            return Poll::Ready(Ok(if critical {
                Reaped::Critical
            } else {
                Reaped::Joined
            }));
        }
        if state.closed && !running {
            Poll::Ready(Ok(Reaped::Drained))
        } else {
            Poll::Pending
        }
    }

    /// Continuously reap actual joins alongside the application supervisor.
    pub async fn drive(&self) -> StdResult<()> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            tokio::select! {
                result = poll_fn(|cx| self.poll_one(cx)) => match result? {
                    Reaped::Critical => self.failure.cancel(),
                    Reaped::Drained => return Ok(()),
                    Reaped::Joined => {}
                },
                _ = changed => {}
            }
        }
    }

    /// Return the first retained process failure, including an unexpected successful return.
    pub fn critical_failure(&self) -> Option<TaskFailure<E>> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.slots.iter().find_map(|slot| match slot {
            Slot::Fault {
                ticket,
                critical: true,
            } => Some(TaskFailure(ticket.clone())),
            _ => None,
        })
    }

    /// Request cancellation only for a task explicitly permitted to abort in its stop phase.
    /// The registry retains the real join until Tokio reports the outcome.
    pub fn cancel_stopping(&self, key: TaskInstanceKey) -> StdResult<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| IoError::other("task registry poisoned"))?;
        for slot in state.slots.iter_mut() {
            if let Slot::Running {
                ticket,
                handle,
                abort_requested,
                ..
            } = slot
            {
                if ticket.key() != key {
                    continue;
                }
                if ticket.0.spec.cancellation != TaskCancellation::AtStop
                    || !ticket.0.stopping.load(Ordering::Acquire)
                {
                    return Err(StdErrorKind::PermissionDenied.into());
                }
                if !handle.is_finished() {
                    *abort_requested = true;
                    handle.abort();
                }
                return Ok(());
            }
        }
        Err(StdErrorKind::NotFound.into())
    }

    /// Maximum simultaneous copied records, including prior successful resident outcomes.
    pub fn observation_limit(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .slots
            .len()
            + TaskRole::COUNT
    }

    /// Totals include successfully reaped one-shot work even after its index slot was reused.
    pub fn totals(&self) -> (u64, u64) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        (state.joined, state.faults)
    }

    /// Inspect active and failed instances while retaining their exact original generation.
    pub fn inspect(&self, mut visit: impl FnMut(TaskSpec, Option<TaskExit>)) -> StdResult<()> {
        let state = self
            .state
            .lock()
            .map_err(|_| IoError::other("task registry poisoned"))?;
        for (spec, exit) in state.completed.iter().flatten() {
            visit(*spec, Some(*exit));
        }
        for slot in state.slots.iter() {
            if let Slot::Running { ticket, .. } | Slot::Fault { ticket, .. } = slot {
                visit(
                    ticket.0.spec,
                    ticket.0.terminal.get().map(|terminal| terminal.exit),
                );
            }
        }
        Ok(())
    }
}
