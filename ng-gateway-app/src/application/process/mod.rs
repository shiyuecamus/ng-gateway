//! One retained process supervisor owns initialization, readiness and retirement.

use super::{Application, ShutdownReport};
use crate::{banner, build::ServiceState};
use ng_gateway_domain::{
    error::{
        lifecycle::{
            ProcessFailure, ProcessStateError, StartupFailure, StartupInterrupted, StartupStage,
        },
        NGError, NGResult,
    },
    lifecycle::{host_build::HostBuildFingerprint, ApplicationReadiness, StartupContext},
    ports::metrics::MetricsSource,
};
use ng_gateway_runtime::{
    admission::{future::AdmittedFuture, task::TaskInstanceKey},
    allocation::Shared,
    cancellation::Cancellation,
    execution::RuntimeContext,
};
use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc, OnceLock,
    },
    time::Duration,
};
#[cfg(unix)]
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::{
    sync::{Mutex, Notify, RwLock},
    task::JoinHandle,
    time::Instant,
};
use tracing::Instrument;

static CLAIMED: AtomicBool = AtomicBool::new(false);
const STARTING: u8 = 0;
const READY: u8 = 1;
const STOPPING: u8 = 2;
const STOPPED: u8 = 3;
const FAILED: u8 = 4;

struct ProcessAdmission {
    phase: AtomicU8,
    cancellation: Cancellation,
}

impl ApplicationReadiness for ProcessAdmission {
    fn is_ready(&self) -> bool {
        self.phase.load(Ordering::Acquire) == READY && !self.cancellation.is_cancelled()
    }
}

/// Retain actual service links before the first worker starts.
pub(crate) struct AppProcess {
    /// The inseparable executor, original data domain and applied worker policy.
    execution: RuntimeContext,
    context: RwLock<ServiceState>,
    pub(crate) start: StartupContext,
    shutdown_budget: Duration,
    stop_deadline: OnceLock<Instant>,
    admission: Shared<ProcessAdmission>,
    stage: AtomicU8,
    started: OnceLock<Result<(), ProcessFailure>>,
    result: OnceLock<Result<(), ProcessFailure>>,
    /// Reserved before activation, including every repeated failure observer.
    failure: ProcessFailure,
    changed: Notify,
    supervisor: OnceLock<TaskInstanceKey>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

/// Removing an initialization waiter revokes the original process, not its owner.
struct InitWaiter<'a> {
    process: &'a AppProcess,
    armed: bool,
}
impl Drop for InitWaiter<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.process.request_stop();
        }
    }
}

/// Unix signal streams are registered before any asynchronous activation.
pub(crate) struct Signals {
    #[cfg(unix)]
    term: Signal,
    #[cfg(unix)]
    interrupt: Signal,
    #[cfg(unix)]
    hangup: Signal,
    #[cfg(unix)]
    quit: Signal,
}
impl Signals {
    pub(crate) fn new() -> NGResult<Self> {
        Ok(Self {
            #[cfg(unix)]
            term: signal(SignalKind::terminate())?,
            #[cfg(unix)]
            interrupt: signal(SignalKind::interrupt())?,
            #[cfg(unix)]
            hangup: signal(SignalKind::hangup())?,
            #[cfg(unix)]
            quit: signal(SignalKind::quit())?,
        })
    }
    async fn wait(&mut self, cancellation: &Cancellation) -> NGResult<()> {
        #[cfg(unix)]
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => {},
            _ = self.term.recv() => {},
            _ = self.interrupt.recv() => {},
            _ = self.hangup.recv() => {},
            _ = self.quit.recv() => {},
        }
        #[cfg(windows)]
        tokio::select! {
            _ = cancellation.cancelled() => {},
            result = tokio::signal::ctrl_c() => { result?; },
        }
        Ok(())
    }
}

impl AppProcess {
    pub(crate) fn claim() -> NGResult<()> {
        CLAIMED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| ProcessStateError::InitializationClaimed.into())
    }

    pub(super) fn new(context: ServiceState, execution: RuntimeContext) -> NGResult<Self> {
        let settings = context.settings();
        let deadline = std::time::Instant::now()
            .checked_add(Duration::from_millis(settings.general.startup_timeout_ms))
            .ok_or(ProcessStateError::StartupDeadlineRange)?;
        let shutdown_budget = Duration::from_millis(settings.general.shutdown_timeout_ms);
        let failure = ProcessFailure::new(execution.allocation_budget())?;
        let cancellation = Cancellation::scope(None, execution.allocation_budget().clone())?;
        let admission = Shared::try_new(execution.allocation_budget(), || ProcessAdmission {
            phase: AtomicU8::new(STARTING),
            cancellation: cancellation.clone(),
        })?;
        Ok(Self {
            execution,
            context: RwLock::new(context),
            start: StartupContext {
                deadline,
                cancellation,
            },
            shutdown_budget,
            stop_deadline: OnceLock::new(),
            admission,
            stage: AtomicU8::new(StartupStage::Logging as u8),
            started: OnceLock::new(),
            result: OnceLock::new(),
            failure,
            changed: Notify::new(),
            supervisor: OnceLock::new(),
            worker: Mutex::new(None),
        })
    }

    /// Admit the single process owner before spawning work that retains it.
    pub(super) fn admit(self) -> NGResult<Shared<Self>> {
        let original = self.execution.allocation_budget().clone();
        Shared::try_new(&original, move || self).map_err(NGError::from)
    }

    /// Observe the same ready fence used by HTTP admission.
    pub(crate) fn is_ready(&self) -> bool {
        self.admission.is_ready()
    }

    /// Borrow a narrow installed reader without exporting the runtime services.
    pub(crate) async fn metrics(&self) -> NGResult<Arc<dyn MetricsSource>> {
        if !self.is_ready() {
            return Err(NGError::ServiceUnavailable);
        }
        let context = self.context.read().await;
        if !self.is_ready() {
            return Err(NGError::ServiceUnavailable);
        }
        context.metrics()
    }

    /// Borrow the admitted startup owner before ready-only service access exists.
    pub(crate) fn execution(&self) -> &RuntimeContext {
        &self.execution
    }

    /// Share the original admitted lifecycle state through a read-only projection.
    pub(crate) fn readiness(&self) -> Shared<dyn ApplicationReadiness> {
        self.admission
            .clone()
            .map(|admission| admission as &dyn ApplicationReadiness)
    }

    pub(super) async fn activate(
        process: &Shared<Self>,
        signals: Signals,
        host_build: HostBuildFingerprint,
    ) -> NGResult<()> {
        let mut waiter = InitWaiter {
            process,
            armed: true,
        };
        {
            let mut worker = process
                .worker
                .try_lock()
                .map_err(|_| ProcessStateError::SupervisorRetained)?;
            if process.supervisor.get().is_some() {
                return Err(ProcessStateError::SupervisorStarted.into());
            }
            let supervisor = process.clone();
            let future = AdmittedFuture::new(process.execution.allocation_budget(), move || {
                async move { supervisor.supervise(signals, host_build).await }.in_current_span()
            })
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::OutOfMemory))?;
            let handle = process.execution.handle().spawn(future);
            process.retain_supervisor(&mut worker, handle);
        }
        let result = process.wait_started().await;
        if result.is_ok() {
            waiter.armed = false;
        }
        result
    }

    fn retain_supervisor(
        &self,
        slot: &mut Option<JoinHandle<()>>,
        handle: JoinHandle<()>,
    ) -> TaskInstanceKey {
        let key = *self
            .supervisor
            .get_or_init(|| TaskInstanceKey::from(&handle));
        *slot = Some(handle);
        key
    }

    async fn wait_started(&self) -> NGResult<()> {
        let mut worker = self.worker.lock().await;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(result) = self.started.get() {
                match result {
                    Ok(()) if self.admission.is_ready() => {
                        return Ok(());
                    }
                    Ok(()) if worker.is_none() => {
                        if let Some(result) = self.result.get() {
                            return match result {
                                Ok(()) => Err(StartupInterrupted::RetiredAfterReady.into()),
                                Err(error) => Err(error.clone().into()),
                            };
                        }
                        // Ready was revoked before its waiter resumed. Continue joining
                        // the real supervisor rather than returning and dropping its runtime.
                    }
                    Err(error) if worker.is_none() => return Err(error.clone().into()),
                    Ok(()) | Err(_) => {}
                }
            }
            let handle = worker.as_mut().ok_or(ProcessStateError::SupervisorAbsent)?;
            tokio::select! {
                _ = &mut notified => {},
                joined = handle => {
                    *worker = None;
                    if let Err(cause) = joined { self.supervisor_failed(cause).await; }
                    if self.started.get().is_none() {
                        return Err(ProcessStateError::StartupEvidenceAbsent.into());
                    }
                },
            }
        }
    }

    pub(crate) fn set_stage(&self, stage: StartupStage) {
        self.stage.store(stage as u8, Ordering::Release);
    }

    fn stage(&self) -> StartupStage {
        match self.stage.load(Ordering::Acquire) {
            0 => StartupStage::Logging,
            1 => StartupStage::Database,
            2 => StartupStage::Cache,
            3 => StartupStage::Permissions,
            4 => StartupStage::GatewayPrepare,
            5 => StartupStage::GatewayStart,
            6 => StartupStage::WebPrepare,
            7 => StartupStage::WebStart,
            _ => StartupStage::Supervisor,
        }
    }

    /// Anchor once at the first stop request, even if an initializer still owns I/O.
    pub(crate) fn request_stop(&self) -> Instant {
        let deadline = *self.stop_deadline.get_or_init(|| {
            let now = Instant::now();
            now.checked_add(self.shutdown_budget).unwrap_or(now)
        });
        let mut phase = self.admission.phase.load(Ordering::Acquire);
        while phase == STARTING || phase == READY {
            match self.admission.phase.compare_exchange(
                phase,
                STOPPING,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(current) => phase = current,
            }
        }
        self.start.cancellation.cancel();
        deadline
    }

    /// Return failure evidence inline; a revoked constructor retains its real owner.
    async fn observe_start<F, S>(&self, initialization: F, signal: &mut S) -> Option<StartupFailure>
    where
        F: Future<Output = NGResult<()>>,
        S: Future<Output = NGResult<()>> + Unpin,
    {
        tokio::pin!(initialization);
        enum Outcome {
            Initialized(NGResult<()>),
            Interrupted(NGError),
        }
        let result = tokio::select! {
            biased;
            stop = signal => Outcome::Interrupted(stop.err().unwrap_or_else(|| StartupInterrupted::Cancelled.into())),
            _ = tokio::time::sleep_until(Instant::from_std(self.start.deadline)) => {
                Outcome::Interrupted(StartupInterrupted::Deadline { deadline: self.start.deadline }.into())
            },
            result = &mut initialization => Outcome::Initialized(result),
        };
        match result {
            Outcome::Initialized(Ok(())) => {
                self.start.check().err().map(|primary| StartupFailure {
                    stage: self.stage(),
                    primary,
                    retirement: None,
                    cleanup: None,
                })
            }
            Outcome::Initialized(Err(primary)) => Some(StartupFailure {
                stage: self.stage(),
                primary,
                retirement: None,
                cleanup: None,
            }),
            Outcome::Interrupted(primary) => {
                let stage = self.stage();
                self.request_stop();
                // Do not drop a constructor that might still own a native task.
                let late = initialization
                    .await
                    .err()
                    .filter(|error| !matches!(error, NGError::StartupInterrupted(_)));
                Some(StartupFailure {
                    stage,
                    primary,
                    retirement: late,
                    cleanup: None,
                })
            }
        }
    }

    async fn supervise(&self, mut signals: Signals, host_build: HostBuildFingerprint) {
        let mut context = self.context.write().await;
        // Keep waiting state inside the already admitted supervisor task allocation.
        let signal = signals.wait(&self.start.cancellation);
        tokio::pin!(signal);
        let initialized = self
            .observe_start(context.initialize(self, host_build), &mut signal)
            .await;
        if let Some(mut failure) = initialized {
            let deadline = self.request_stop();
            failure.cleanup = context.drain(deadline).await.err();
            let error = self.failure.record_startup(failure);
            let _ = self.started.set(Err(error.clone()));
            let _ = self.result.set(Err(error));
            self.admission.phase.store(FAILED, Ordering::Release);
            self.changed.notify_waiters();
            return;
        }
        drop(context);
        // A later stop request cannot be overwritten by an older ready result.
        if self
            .admission
            .phase
            .compare_exchange(STARTING, READY, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            let deadline = self.request_stop();
            let context = self.context.read().await;
            let failure = StartupFailure {
                stage: self.stage(),
                primary: StartupInterrupted::Cancelled.into(),
                retirement: None,
                cleanup: context.drain(deadline).await.err(),
            };
            let error = self.failure.record_startup(failure);
            let _ = self.started.set(Err(error.clone()));
            let _ = self.result.set(Err(error));
            self.admission.phase.store(FAILED, Ordering::Release);
            self.changed.notify_waiters();
            return;
        }
        if let Err(error) = banner::announce_ready() {
            tracing::warn!(%error, "Application ready announcement failed");
        }
        let _ = self.started.set(Ok(()));
        self.changed.notify_waiters();
        let signal_failure = signal.await.err();
        let deadline = self.request_stop();
        let context = self.context.read().await;
        let drain = context.drain(deadline).await;
        let result = match (signal_failure, drain) {
            (None, result) => result,
            (Some(primary), cleanup) => Err(self
                .failure
                .record_startup(StartupFailure {
                    stage: StartupStage::Supervisor,
                    primary,
                    retirement: None,
                    cleanup: cleanup.err(),
                })
                .into()),
        };
        self.admission.phase.store(
            if result.is_ok() { STOPPED } else { FAILED },
            Ordering::Release,
        );
        let _ = self.result.set(result.map_err(|error| match error {
            NGError::Process(failure) => failure,
            error => self.failure.record_retirement(error),
        }));
        self.changed.notify_waiters();
    }

    /// A crashed supervisor cannot skip the exact retained context's rollback.
    async fn supervisor_failed(&self, cause: tokio::task::JoinError) {
        let deadline = self.request_stop();
        let context = self.context.read().await;
        let failure = StartupFailure {
            stage: StartupStage::Supervisor,
            primary: NGError::JoinError(cause),
            retirement: None,
            cleanup: context.drain(deadline).await.err(),
        };
        let error = self.failure.record_startup(failure);
        let _ = self.started.set(Err(error.clone()));
        let _ = self.result.set(Err(error));
        self.admission.phase.store(FAILED, Ordering::Release);
        self.changed.notify_waiters();
    }
}

impl Application {
    /// Wait for the installed supervisor without relinquishing its join on cancellation.
    pub async fn wait_for_exit(&self) -> NGResult<ShutdownReport> {
        let process = &self.process;
        let mut task = process.worker.lock().await;
        let supervisor = *process
            .supervisor
            .get()
            .ok_or(ProcessStateError::ExitUnconfirmed)?;
        if let Some(handle) = task.as_mut() {
            if TaskInstanceKey::from(&*handle) != supervisor {
                return Err(ProcessStateError::ExitUnconfirmed.into());
            }
            if let Err(error) = handle.await {
                process.supervisor_failed(error).await;
            }
            *task = None;
        }
        let outcome = process
            .result
            .get()
            .cloned()
            .ok_or(ProcessStateError::ExitUnconfirmed)?;
        let deadline = process
            .stop_deadline
            .get()
            .ok_or(ProcessStateError::ExitUnconfirmed)?;
        Ok(ShutdownReport {
            supervisor,
            deadline: deadline.into_std(),
            outcome,
        })
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/process.rs"]
mod tests;
