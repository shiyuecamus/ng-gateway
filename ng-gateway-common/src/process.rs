//! One retained process supervisor owns initialization, readiness and retirement.

use crate::{banner, NGAppContext};
use ng_gateway_error::{
    lifecycle::{
        ProcessFailure, ProcessStateError, StartupFailure, StartupInterrupted, StartupStage,
    },
    NGError, NGResult,
};
use ng_gateway_models::{
    lifecycle::StartupContext, CacheProvider, DbManager, Gateway, PermChecker, WebServer,
};
use ng_gateway_runtime::{
    admission::future::AdmittedFuture, cancellation::Cancellation, execution::RuntimeContext,
};
use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        OnceLock,
    },
    time::Duration,
};
#[cfg(unix)]
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::{
    sync::{Mutex, Notify, RwLock, RwLockReadGuard},
    task::JoinHandle,
    time::Instant,
};
use tracing::Instrument;

static PROCESS: OnceLock<AppProcess> = OnceLock::new();
static CLAIMED: AtomicBool = AtomicBool::new(false);
const STARTING: u8 = 0;
const READY: u8 = 1;
const STOPPING: u8 = 2;
const STOPPED: u8 = 3;
const FAILED: u8 = 4;

/// Resource links are retained globally before the first worker can start.
pub(crate) struct AppProcess {
    /// The inseparable executor, original data domain and applied worker policy.
    execution: RuntimeContext,
    context: RwLock<NGAppContext>,
    pub(super) start: StartupContext,
    shutdown_budget: Duration,
    stop_deadline: OnceLock<Instant>,
    phase: AtomicU8,
    stage: AtomicU8,
    started: OnceLock<Result<(), ProcessFailure>>,
    result: OnceLock<Result<(), ProcessFailure>>,
    /// Reserved before activation, including every repeated failure observer.
    failure: ProcessFailure,
    changed: Notify,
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

    pub(crate) fn install(
        context: NGAppContext,
        execution: RuntimeContext,
    ) -> NGResult<&'static Self> {
        PROCESS
            .set(Self::new(context, execution)?)
            .map_err(|_| ProcessStateError::OwnerInstalled)?;
        PROCESS.get().ok_or(NGError::ServiceUnavailable)
    }

    fn new(context: NGAppContext, execution: RuntimeContext) -> NGResult<Self> {
        let settings = context.settings();
        let deadline = std::time::Instant::now()
            .checked_add(Duration::from_millis(settings.general.startup_timeout_ms))
            .ok_or(ProcessStateError::StartupDeadlineRange)?;
        let shutdown_budget = Duration::from_millis(settings.general.shutdown_timeout_ms);
        let failure = ProcessFailure::new(execution.allocation_budget())?;
        let cancellation = Cancellation::scope(None, execution.allocation_budget().clone())?;
        Ok(Self {
            execution,
            context: RwLock::new(context),
            start: StartupContext {
                deadline,
                cancellation,
            },
            shutdown_budget,
            stop_deadline: OnceLock::new(),
            phase: AtomicU8::new(STARTING),
            stage: AtomicU8::new(StartupStage::Logging as u8),
            started: OnceLock::new(),
            result: OnceLock::new(),
            failure,
            changed: Notify::new(),
            worker: Mutex::new(None),
        })
    }

    /// Borrow the admitted startup owner before ready-only service access exists.
    pub(crate) fn execution(&self) -> &RuntimeContext {
        &self.execution
    }

    pub(crate) async fn activate<D, P, W, G, C>(&'static self, signals: Signals) -> NGResult<()>
    where
        D: DbManager,
        P: CacheProvider,
        W: WebServer,
        G: Gateway,
        C: PermChecker,
    {
        let mut waiter = InitWaiter {
            process: self,
            armed: true,
        };
        {
            let mut worker = self
                .worker
                .try_lock()
                .map_err(|_| ProcessStateError::SupervisorRetained)?;
            if worker.is_some() {
                return Err(ProcessStateError::SupervisorStarted.into());
            }
            let future = AdmittedFuture::new(self.execution.allocation_budget(), || {
                self.supervise::<D, P, W, G, C>(signals).in_current_span()
            })
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::OutOfMemory))?;
            *worker = Some(self.execution.handle().spawn(future));
        }
        let result = self.wait_started().await;
        if result.is_ok() {
            waiter.armed = false;
        }
        result
    }

    async fn wait_started(&self) -> NGResult<()> {
        let mut worker = self.worker.lock().await;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(result) = self.started.get() {
                match result {
                    Ok(()) if self.admitting() => {
                        return Ok(());
                    }
                    Ok(()) if worker.is_none() => {
                        if let Some(result) = self.result.get() {
                            return match result {
                                Ok(()) => Err(StartupInterrupted::Cancelled.into()),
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
        let mut phase = self.phase.load(Ordering::Acquire);
        while phase == STARTING || phase == READY {
            match self
                .phase
                .compare_exchange(phase, STOPPING, Ordering::AcqRel, Ordering::Acquire)
            {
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

    async fn supervise<D, P, W, G, C>(&'static self, mut signals: Signals)
    where
        D: DbManager,
        P: CacheProvider,
        W: WebServer,
        G: Gateway,
        C: PermChecker,
    {
        let mut context = self.context.write().await;
        // Keep waiting state inside the already admitted supervisor task allocation.
        let signal = signals.wait(&self.start.cancellation);
        tokio::pin!(signal);
        let initialized = self
            .observe_start(context.initialize::<D, P, W, G, C>(self), &mut signal)
            .await;
        if let Some(mut failure) = initialized {
            let deadline = self.request_stop();
            failure.cleanup = context.drain(deadline).await.err();
            let error = self.failure.record_startup(failure);
            let _ = self.started.set(Err(error.clone()));
            let _ = self.result.set(Err(error));
            self.phase.store(FAILED, Ordering::Release);
            self.changed.notify_waiters();
            return;
        }
        drop(context);
        // A later stop request cannot be overwritten by an older ready result.
        if self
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
            self.phase.store(FAILED, Ordering::Release);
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
        self.phase.store(
            if result.is_ok() { STOPPED } else { FAILED },
            Ordering::Release,
        );
        let _ = self.result.set(result.map_err(|error| match error {
            NGError::Process(failure) => failure,
            error => self.failure.record_retirement(error),
        }));
        self.changed.notify_waiters();
    }

    fn admitting(&self) -> bool {
        self.phase.load(Ordering::Acquire) == READY && !self.start.cancellation.is_cancelled()
    }

    pub(crate) fn ready() -> bool {
        PROCESS.get().is_some_and(Self::admitting)
    }

    pub(crate) async fn context() -> NGResult<RwLockReadGuard<'static, NGAppContext>> {
        let process = PROCESS.get().ok_or(NGError::ServiceUnavailable)?;
        if !process.admitting() {
            return Err(NGError::ServiceUnavailable);
        }
        let context = process.context.read().await;
        if !process.admitting() {
            return Err(NGError::ServiceUnavailable);
        }
        Ok(context)
    }

    pub(crate) async fn wait() -> NGResult<()> {
        let process = PROCESS.get().ok_or(NGError::ServiceUnavailable)?;
        process.retire_worker().await
    }

    /// The actual retained join remains in place if this wait is abandoned.
    async fn retire_worker(&self) -> NGResult<()> {
        let mut task = self.worker.lock().await;
        if let Some(handle) = task.as_mut() {
            if let Err(error) = handle.await {
                self.supervisor_failed(error).await;
            }
            *task = None;
        }
        match self.result.get() {
            Some(Ok(())) => Ok(()),
            Some(Err(error)) => Err(error.clone().into()),
            None => Err(ProcessStateError::ExitUnconfirmed.into()),
        }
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
        self.phase.store(FAILED, Ordering::Release);
        self.changed.notify_waiters();
    }
}

#[cfg(test)]
#[path = "../tests/unit/process.rs"]
mod tests;
