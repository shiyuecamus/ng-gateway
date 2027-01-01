//! One fallible native preparation worker and a retained nonblocking reaper.

use super::{
    error::{FailureCredit, UiError, UiFailure},
    quota::UiQuota,
    snapshot, UiService,
};
use actix_web::web::Data;
use ng_gateway_domain::{
    domain::resource_quota::web_ui_preparation::WebUiQuotaSource,
    error::{NGError, NGResult},
    lifecycle::StartupContext,
    settings::{Settings, WebUiLimits},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    cancellation::Cancellation,
    execution::ProcessMemory,
};
use std::{
    alloc::Layout,
    future::Future,
    io::Result as StdResult,
    mem::size_of,
    pin::Pin,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    task::{Context, Poll},
    thread::{Builder, JoinHandle as ThreadJoinHandle},
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::Mutex,
    task::JoinHandle,
    time::{self, Instant as TimeInstant, Sleep},
};

const FAILURE_WORKSPACE_BYTES: usize = 256 * 1024;
const TOKIO_TASK_ENVELOPE: usize = 2048;

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Reason {
    Active,
    Stopping,
    WaiterDropped,
    Deadline,
    Failed,
}

pub(super) struct UiControl {
    pub(super) settings: Settings,
    startup_deadline: Instant,
    pub(super) budget: ByteBudget,
    pub(super) cancellation: Cancellation,
    pub(super) quota: UiQuota,
    reason: AtomicU8,
    failures: Arc<FailureCredit>,
    _lease: ByteLease,
}

pub(super) fn arc_bytes<T>() -> Result<usize, UiError> {
    Layout::new::<[usize; 2]>()
        .extend(Layout::new::<T>())
        .map(|(l, _)| l.pad_to_align().size())
        .map_err(|_| UiError::Overflow("shared owner layout"))
}

impl UiControl {
    pub(super) fn limits(&self) -> WebUiLimits {
        self.settings.web.ui.limits
    }
    pub(super) fn failure(&self, error: UiError) -> Arc<UiFailure> {
        UiFailure::new(error, &self.failures)
    }
    pub(super) fn revoke(&self, reason: Reason) {
        let _ = self.reason.compare_exchange(
            Reason::Active as u8,
            reason as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.cancellation.cancel();
    }
    pub(super) fn stopping(&self) -> bool {
        self.reason.load(Ordering::Acquire) == Reason::Stopping as u8
    }
    pub(super) fn checkpoint(&self, deadline: Instant) -> Result<(), UiError> {
        if Instant::now() >= deadline {
            self.revoke(Reason::Deadline);
        } else if self.cancellation.is_cancelled() {
            self.revoke(Reason::Stopping);
        }
        match self.reason.load(Ordering::Acquire) {
            value if value == Reason::Active as u8 => Ok(()),
            value if value == Reason::Deadline as u8 => Err(UiError::Deadline),
            value if value == Reason::WaiterDropped as u8 => Err(UiError::WaiterDropped),
            _ => Err(UiError::Cancelled),
        }
    }
}

struct WaiterGuard {
    control: Arc<UiControl>,
    armed: bool,
}
impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if self.armed {
            self.control.revoke(Reason::WaiterDropped);
        }
    }
}

struct NativeCredit {
    _lease: ByteLease,
}
struct Supervised {
    outcome: Result<Data<UiService>, Arc<UiFailure>>,
    _native: Arc<NativeCredit>,
    _task: ByteLease,
}

type NativeTask = ThreadJoinHandle<Result<Data<UiService>, Arc<UiFailure>>>;

/// This named future permits admission of its actual frame before task allocation.
struct NativeSupervisor {
    native: Option<NativeTask>,
    native_credit: Arc<NativeCredit>,
    control: Arc<UiControl>,
    timer: Pin<Box<Sleep>>,
    task_credit: Option<ByteLease>,
}

impl NativeSupervisor {
    /// Reserve both owners and the timer before a native thread can exist.
    fn admit(control: &Arc<UiControl>, work: Layout) -> Result<Self, Arc<UiFailure>> {
        Handle::try_current().map_err(|_| control.failure(UiError::Invalid("host runtime")))?;
        let frame = Layout::new::<NativeSupervisor>();
        let task_bytes = size_of::<NativeSupervisor>()
            .checked_mul(2)
            .and_then(|n| n.checked_add(size_of::<Supervised>()))
            .and_then(|n| n.checked_add(size_of::<Sleep>()))
            .and_then(|n| n.checked_add(2 * frame.align().max(128)))
            .and_then(|n| n.checked_add(TOKIO_TASK_ENVELOPE))
            .ok_or_else(|| control.failure(UiError::Overflow("supervisor frame")))?;
        let task_credit = control
            .budget
            .reserve(task_bytes)
            .ok_or_else(|| control.failure(UiError::Capacity("supervisor")))?;
        let native_bytes = control
            .limits()
            .native_worker_bytes
            .checked_add(work.size())
            .and_then(|n| n.checked_add(2 * work.align()))
            .and_then(|n| n.checked_add(arc_bytes::<NativeCredit>().ok()?))
            .ok_or_else(|| control.failure(UiError::Overflow("native worker")))?;
        let native_credit = Arc::new(NativeCredit {
            _lease: control
                .budget
                .reserve(native_bytes)
                .ok_or_else(|| control.failure(UiError::Capacity("native worker")))?,
        });
        Ok(Self {
            native: None,
            native_credit,
            control: Arc::clone(control),
            timer: Box::pin(time::sleep(Duration::from_millis(1))),
            task_credit: Some(task_credit),
        })
    }

    /// A failed creation returns the original OS cause and releases the
    /// admission. Only a live thread may transfer ownership to the reaper.
    fn start(
        mut self,
        deadline: Instant,
        native: StdResult<NativeTask>,
    ) -> Result<Worker, Arc<UiFailure>> {
        self.native = Some(native.map_err(|source| {
            self.control.failure(UiError::Io {
                operation: "create native preparation worker",
                source,
            })
        })?);
        Ok(Worker {
            task: tokio::spawn(self),
            deadline,
            failure: None,
        })
    }
}

impl Future for NativeSupervisor {
    type Output = Supervised;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this
            .native
            .as_ref()
            .is_some_and(ThreadJoinHandle::is_finished)
        {
            let outcome = match this.native.take() {
                Some(native) => match native.join() {
                    Ok(result) => result,
                    Err(payload) => {
                        drop(payload);
                        Err(this.control.failure(UiError::WorkerPanic))
                    }
                },
                None => Err(this
                    .control
                    .failure(UiError::Invalid("native retirement state"))),
            };
            let Some(task) = this.task_credit.take() else {
                return Poll::Ready(Supervised {
                    outcome: Err(this.control.failure(UiError::Invalid("supervisor credit"))),
                    _native: Arc::clone(&this.native_credit),
                    _task: ByteLease::new(this.control.budget.clone()),
                });
            };
            return Poll::Ready(Supervised {
                outcome,
                _native: Arc::clone(&this.native_credit),
                _task: task,
            });
        }
        if this.timer.as_mut().poll(cx).is_ready() {
            this.timer
                .as_mut()
                .reset(TimeInstant::now() + Duration::from_millis(1));
            let _ = this.timer.as_mut().poll(cx);
        }
        Poll::Pending
    }
}
impl Drop for NativeSupervisor {
    fn drop(&mut self) {
        if self.native.is_some() {
            self.control.revoke(Reason::WaiterDropped);
        }
    }
}

struct Worker {
    task: JoinHandle<Supervised>,
    deadline: Instant,
    failure: Option<Arc<UiFailure>>,
}

enum State {
    New,
    Working(Worker),
    Ready(Data<UiService>),
    Failed(Arc<UiFailure>),
    Stopped(Option<Arc<UiFailure>>),
}

impl From<Result<Worker, Arc<UiFailure>>> for State {
    fn from(outcome: Result<Worker, Arc<UiFailure>>) -> Self {
        match outcome {
            Ok(worker) => Self::Working(worker),
            Err(error) => Self::Failed(error),
        }
    }
}

pub(crate) struct UiPreparation {
    control: Arc<UiControl>,
    state: Mutex<State>,
}

impl UiPreparation {
    pub(crate) fn new(
        settings: &Settings,
        startup: &StartupContext,
        memory: &ProcessMemory,
    ) -> NGResult<Self> {
        startup.check()?;
        settings.web.ui.validate()?;
        let budget = memory.category(settings.web.ui.limits.max_retained_bytes)?;
        let admission = |bytes| {
            budget
                .reserve(bytes)
                .ok_or_else(|| NGError::ResourceExhausted("UI fixed owner admission".into()))
        };
        let failure_bytes = arc_bytes::<FailureCredit>()
            .map_err(|e| NGError::StdError(Box::new(e)))?
            .checked_add(FAILURE_WORKSPACE_BYTES)
            .ok_or_else(|| NGError::ResourceExhausted("UI diagnostic layout".into()))?;
        let failures = Arc::new(FailureCredit {
            _lease: admission(failure_bytes)?,
        });
        let cancellation = startup
            .cancellation
            .request()
            .map_err(|e| NGError::StdError(Box::new(e)))?;
        let lease =
            admission(arc_bytes::<UiControl>().map_err(|e| NGError::StdError(Box::new(e)))?)?;
        let control = Arc::new(UiControl {
            settings: settings.clone(),
            startup_deadline: startup.deadline,
            budget,
            cancellation,
            quota: UiQuota::new(),
            reason: AtomicU8::new(Reason::Active as u8),
            failures,
            _lease: lease,
        });
        Ok(Self {
            control,
            state: Mutex::new(State::New),
        })
    }

    /// Retain only budget observation and preparation metadata.
    pub(crate) fn quota_source(&self) -> Arc<dyn WebUiQuotaSource> {
        Arc::clone(&self.control) as Arc<dyn WebUiQuotaSource>
    }

    fn begin<F>(&self, deadline: Instant, work: F) -> Result<Worker, Arc<UiFailure>>
    where
        F: FnOnce() -> Result<Data<UiService>, Arc<UiFailure>> + Send + 'static,
    {
        let supervisor = NativeSupervisor::admit(&self.control, Layout::for_value(&work))?;
        let worker_credit = Arc::clone(&supervisor.native_credit);
        let native = Builder::new()
            .name("ng-ui-prepare".into())
            .stack_size(WebUiLimits::NATIVE_STACK_BYTES)
            .spawn(move || {
                let _credit = worker_credit;
                work()
            });
        supervisor.start(deadline, native)
    }

    pub(crate) async fn prepare(&self) -> Result<Data<UiService>, Arc<UiFailure>> {
        let mut state = self.state.lock().await;
        if let State::New = &*state {
            let deadline = Instant::now()
                .checked_add(Duration::from_millis(
                    self.control.limits().prepare_timeout_ms,
                ))
                .map(|deadline| deadline.min(self.control.startup_deadline))
                .ok_or_else(|| self.control.failure(UiError::Overflow("prepare deadline")))?;
            if let Err(error) = self.control.checkpoint(deadline) {
                let failure = self.control.failure(error);
                *state = State::Failed(Arc::clone(&failure));
                return Err(failure);
            }
            let control = Arc::clone(&self.control);
            let worker = self.begin(deadline, move || {
                snapshot::load(Arc::clone(&control), deadline)
                    .map_err(|error| control.failure(error))
            });
            *state = State::from(worker);
        }
        let mut guard = WaiterGuard {
            control: Arc::clone(&self.control),
            armed: true,
        };
        let outcome = match &mut *state {
            State::Working(worker) => {
                if let Some(failure) = &worker.failure {
                    guard.armed = false;
                    return Err(Arc::clone(failure));
                }
                let result = tokio::select! {
                    biased;
                    _=self.control.cancellation.cancelled()=>{
                        let error=self.control.checkpoint(worker.deadline).err().unwrap_or(UiError::Cancelled);
                        let failure=self.control.failure(error);worker.failure=Some(Arc::clone(&failure));
                        guard.armed=false;return Err(failure);
                    },
                    _=time::sleep_until(TimeInstant::from_std(worker.deadline))=>{
                        self.control.revoke(Reason::Deadline);
                        let failure=self.control.failure(UiError::Deadline);worker.failure=Some(Arc::clone(&failure));
                        guard.armed=false;return Err(failure);
                    },
                    result=&mut worker.task=>result,
                };
                match result {
                    Ok(completed) => {
                        let result = completed.outcome;
                        match (self.control.checkpoint(worker.deadline), result) {
                            (Ok(()), result) => result,
                            (Err(error), Ok(service)) => {
                                drop(service);
                                Err(self.control.failure(error))
                            }
                            (Err(error), Err(retirement)) => {
                                let primary = self.control.failure(error);
                                if matches!(
                                    retirement.cause,
                                    UiError::Cancelled | UiError::Deadline | UiError::WaiterDropped
                                ) {
                                    Err(primary)
                                } else {
                                    Err(self.control.failure(UiError::Retirement {
                                        primary,
                                        retirement,
                                    }))
                                }
                            }
                        }
                    }
                    Err(error) => Err(self.control.failure(UiError::Supervisor(error))),
                }
            }
            State::Ready(service) => {
                guard.armed = false;
                return Ok(service.clone());
            }
            State::Failed(error) | State::Stopped(Some(error)) => {
                guard.armed = false;
                return Err(Arc::clone(error));
            }
            _ => {
                guard.armed = false;
                return Err(self.control.failure(UiError::Closed));
            }
        };
        guard.armed = false;
        match outcome {
            Ok(service) => {
                *state = State::Ready(service.clone());
                Ok(service)
            }
            Err(error) => {
                self.control.revoke(Reason::Failed);
                *state = State::Failed(Arc::clone(&error));
                Err(error)
            }
        }
    }

    /// Signal before acquiring any server or preparation mutex.
    pub(crate) fn cancel_stop(&self) {
        self.control.revoke(Reason::Stopping);
    }

    pub(crate) async fn stop(&self) -> Result<(), Arc<UiFailure>> {
        self.cancel_stop();
        let mut state = self.state.lock().await;
        let failure = match &mut *state {
            State::Working(worker) => {
                // Await by mutable reference: a cancelled stop never loses the handle.
                let completed = (&mut worker.task).await;
                let outcome = completed
                    .map_err(|error| self.control.failure(UiError::Supervisor(error)))
                    .and_then(|completed| completed.outcome);
                if let Some(failure) = &worker.failure {
                    match outcome {
                        Err(retirement)
                            if !matches!(
                                retirement.cause,
                                UiError::Cancelled | UiError::Deadline | UiError::WaiterDropped
                            ) =>
                        {
                            Some(self.control.failure(UiError::Retirement {
                                primary: Arc::clone(failure),
                                retirement,
                            }))
                        }
                        _ => Some(Arc::clone(failure)),
                    }
                } else {
                    match outcome {
                        Ok(service) => {
                            drop(service);
                            None
                        }
                        Err(error)
                            if self.control.stopping()
                                && matches!(error.cause, UiError::Cancelled) =>
                        {
                            None
                        }
                        Err(error) if matches!(error.cause, UiError::Cancelled) => {
                            match self.control.checkpoint(worker.deadline) {
                                Err(original) => Some(self.control.failure(original)),
                                Ok(()) => Some(error),
                            }
                        }
                        Err(error) => Some(error),
                    }
                }
            }
            State::Failed(error) | State::Stopped(Some(error)) => Some(Arc::clone(error)),
            _ => None,
        };
        *state = State::Stopped(failure.as_ref().map(Arc::clone));
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
impl Drop for UiPreparation {
    fn drop(&mut self) {
        self.control.revoke(Reason::WaiterDropped);
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/static_ui/preparation.rs"]
mod tests;
