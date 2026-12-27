//! One retained process supervisor owns initialization, readiness and retirement.

use super::{deadline::ProcessDeadline, notify::ServiceNotifier, Application, ApplicationExit};
use crate::{
    banner,
    build::ServiceState,
    run::{InstalledRun, ProcessExit},
};
use ng_gateway_core::gateway::NGGateway;
use ng_gateway_domain::{
    error::{
        lifecycle::{ProcessFailure, ProcessStateError, StartupFailure, StartupInterrupted},
        NGError, NGResult,
    },
    lifecycle::{
        host_build::HostBuildFingerprint, tasks::ProcessTasks, ApplicationReadiness,
        ProcessInspectionSource, StartupContext,
    },
    ports::metrics::MetricsSource,
};
use ng_gateway_models::lifecycle::{
    ProcessInspection, ShutdownReport, StartupStage, TaskExit, TaskInstanceKey, TaskOwner,
    TaskRole, TaskSpec,
};
use ng_gateway_runtime::{
    admission::{future::AdmittedFuture, task::RuntimeTaskId},
    allocation::Shared,
    cancellation::Cancellation,
    execution::{ProcessMemory, RuntimeContext},
};
use std::{
    future::Future,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, LazyLock, Mutex as StdMutex, OnceLock, Weak,
    },
    time::{Duration, Instant as StdInstant},
};
#[cfg(not(unix))]
use tokio::signal::ctrl_c;
#[cfg(unix)]
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::{
    sync::{Mutex, Notify, OwnedSemaphorePermit, RwLock, Semaphore},
    task::{JoinError, JoinHandle},
    time::{self, Instant, MissedTickBehavior},
};
use tracing::Instrument;
use uuid::Uuid;

static PROCESS_OWNERSHIP: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));

/// One active installation owns process-local runtime and logging state.
pub(super) struct ProcessClaim {
    _permit: OwnedSemaphorePermit,
}

impl ProcessClaim {
    pub(super) fn acquire() -> NGResult<Self> {
        Self::acquire_from(&PROCESS_OWNERSHIP)
    }

    fn acquire_from(ownership: &Arc<Semaphore>) -> NGResult<Self> {
        let permit = Arc::clone(ownership)
            .try_acquire_owned()
            .map_err(|_| ProcessStateError::InitializationClaimed)?;
        Ok(Self { _permit: permit })
    }
}
const STARTING: u8 = 0;
const READY: u8 = 1;
const STOPPING: u8 = 2;
const STOPPED: u8 = 3;
const FAILED: u8 = 4;

struct ProcessAdmission {
    memory: ProcessMemory,
    phase: AtomicU8,
    tasks: ProcessTasks,
    cancellation: Cancellation,
    boundary: Arc<ProcessDeadline>,
    gateway: OnceLock<Weak<NGGateway>>,
    stage: AtomicU8,
    healthy_at: StdMutex<Option<StdInstant>>,
    pulse_validity: Duration,
}

impl ApplicationReadiness for ProcessAdmission {
    fn is_ready(&self) -> bool {
        self.phase.load(Ordering::Acquire) == READY && !self.cancellation.is_cancelled()
    }
}

impl ProcessInspectionSource for ProcessAdmission {
    fn is_live(&self) -> bool {
        !self.cancellation.is_cancelled()
            && self
                .healthy_at
                .lock()
                .is_ok_and(|at| at.is_some_and(|when| when.elapsed() < self.pulse_validity))
    }

    fn task_limit(&self) -> usize {
        self.tasks.registry.observation_limit()
    }

    fn visit_tasks(&self, visitor: &mut dyn FnMut(TaskSpec, Option<TaskExit>)) -> StdResult<()> {
        self.tasks.registry.inspect(visitor)
    }

    fn inspect(&self) -> ProcessInspection {
        let management = self.is_ready();
        let installed = self.boundary.installed_run();
        let mut business = self
            .gateway
            .get()
            .and_then(Weak::upgrade)
            .map_or_else(Default::default, |gateway| gateway.business_readiness());
        business.control &= management;
        business.configuration &= management;
        ProcessInspection {
            phase: match self.phase.load(Ordering::Acquire) {
                STARTING => "starting",
                READY => "ready",
                STOPPING => "stopping",
                STOPPED => "stopped",
                _ => "failed",
            },
            startup_stage: StartupStage::from_discriminant(self.stage.load(Ordering::Acquire))
                .label(),
            live: self.is_live(),
            management,
            persistence: installed.is_some_and(|run| run.accepting_writes()),
            managed_memory: self.memory.usage(),
            runtime_memory: (
                self.memory.runtime().used_bytes(),
                self.memory.runtime().limit(),
            ),
            driver_model_memory: (
                self.memory.models().used_bytes(),
                self.memory.models().limit(),
            ),
            business,
            run_id: installed.map(|run| run.id),
            previous: installed.and_then(|run| run.previous),
            previous_deliveries: installed
                .and_then(|run| run.previous_exit)
                .and_then(|exit| exit.deliveries),
            previous_outcome: installed.and_then(|run| run.previous_exit).map(|outcome| {
                match outcome.outcome {
                    ProcessExit::Clean => "clean",
                    ProcessExit::Failed => "failed",
                }
            }),
        }
    }
}

/// Retain actual service links before the first worker starts.
pub(crate) struct AppProcess {
    tasks: ProcessTasks,
    /// The inseparable executor, original data domain and applied worker policy.
    execution: RuntimeContext,
    context: RwLock<ServiceState>,
    pub(crate) start: StartupContext,
    boundary: Arc<ProcessDeadline>,
    notifier: ServiceNotifier,
    registry_failure: OnceLock<Arc<IoError>>,
    publication: StdMutex<()>,
    stop_notice: OnceLock<Result<(), Arc<IoError>>>,
    shutdown_budget: Duration,
    stop_deadline: OnceLock<Instant>,
    admission: Shared<ProcessAdmission>,
    started: OnceLock<Result<(), ProcessFailure>>,
    result: OnceLock<Result<(), ProcessFailure>>,
    /// Reserved before activation, including every repeated failure observer.
    failure: ProcessFailure,
    changed: Notify,
    supervisor: OnceLock<RuntimeTaskId>,
    worker: Mutex<Option<JoinHandle<()>>>,
    // Last field: drop the claim after all process resource handles.
    _claim: ProcessClaim,
}

/// Removing an initialization waiter revokes the original process, not its owner.
struct InitWaiter<'a> {
    process: &'a AppProcess,
    armed: bool,
}

/// Process retirement observed before the registry has joined every component.
struct Retirement {
    signal_failure: Option<NGError>,
    drain: NGResult<()>,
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
            result = ctrl_c() => { result?; },
        }
        Ok(())
    }
}

impl AppProcess {
    pub(super) fn new(
        context: ServiceState,
        execution: RuntimeContext,
        boundary: Arc<ProcessDeadline>,
        claim: ProcessClaim,
    ) -> NGResult<Self> {
        let settings = context.settings();
        let deadline = boundary.startup();
        let shutdown_budget = Duration::from_millis(settings.general.shutdown_timeout_ms);
        let failure = ProcessFailure::new(execution.allocation_budget())?;
        let cancellation = Cancellation::scope(None, execution.allocation_budget().clone())?;
        let tasks = ProcessTasks::new(
            execution.allocation_budget(),
            execution.handle().clone(),
            boundary.id,
            settings.general.runtime.supervised_task_limit,
            cancellation.clone(),
        )?;
        let notifier = ServiceNotifier::from_environment()?;
        let admission = Shared::try_new(execution.allocation_budget(), || ProcessAdmission {
            memory: context.memory().clone(),
            phase: AtomicU8::new(STARTING),
            tasks: tasks.clone(),
            stage: AtomicU8::new(StartupStage::Logging as u8),
            boundary: Arc::clone(&boundary),
            gateway: OnceLock::new(),
            healthy_at: StdMutex::new(None),
            pulse_validity: notifier.validity(),
            cancellation: cancellation.clone(),
        })?;
        Ok(Self {
            tasks,
            execution,
            context: RwLock::new(context),
            start: StartupContext {
                deadline,
                cancellation,
            },
            boundary,
            notifier,
            registry_failure: OnceLock::new(),
            publication: StdMutex::new(()),
            stop_notice: OnceLock::new(),
            shutdown_budget,
            stop_deadline: OnceLock::new(),
            admission,
            started: OnceLock::new(),
            result: OnceLock::new(),
            failure,
            changed: Notify::new(),
            supervisor: OnceLock::new(),
            worker: Mutex::new(None),
            _claim: claim,
        })
    }

    /// Admit the single process owner before spawning work that retains it.
    pub(super) fn admit(self) -> NGResult<Shared<Self>> {
        let original = self.execution.allocation_budget().clone();
        Shared::try_new(&original, move || self).map_err(NGError::from)
    }

    pub(crate) fn run_id(&self) -> Uuid {
        self.boundary.id
    }

    pub(crate) fn tasks(&self) -> &ProcessTasks {
        &self.tasks
    }

    pub(crate) fn install_gateway(&self, gateway: &Arc<NGGateway>) -> NGResult<()> {
        let _transition = self
            .publication
            .lock()
            .map_err(|_| NGError::ServiceUnavailable)?;
        self.admission
            .gateway
            .set(Arc::downgrade(gateway))
            .map_err(|_| NGError::InvalidStateError("gateway already installed".into()))?;
        if self.stop_deadline.get().is_some() {
            gateway.close_mutation_admission();
        }
        Ok(())
    }

    pub(crate) fn memory(&self) -> &ProcessMemory {
        &self.admission.memory
    }

    pub(crate) fn inspection(&self) -> Shared<dyn ProcessInspectionSource> {
        self.admission
            .clone()
            .map(|owner| owner as &dyn ProcessInspectionSource)
    }

    fn record_pulse(&self) -> NGResult<()> {
        *self
            .admission
            .healthy_at
            .lock()
            .map_err(|_| NGError::ServiceUnavailable)? = Some(StdInstant::now());
        Ok(())
    }

    pub(crate) fn install_run(&self, run: Arc<InstalledRun>) -> NGResult<()> {
        self.boundary.install_run(run)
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
                async move {
                    let serving = async {
                        let retirement = supervisor.supervise(signals, host_build).await;
                        supervisor.tasks.registry.close();
                        retirement
                    };
                    let driving = async {
                        if let Err(error) = supervisor.tasks.registry.drive().await {
                            let _ = supervisor.registry_failure.set(Arc::new(error));
                            supervisor.request_stop();
                        }
                    };
                    let (retirement, ()) = tokio::join!(serving, driving);
                    if let Some(retirement) = retirement {
                        supervisor.complete_retirement(retirement);
                    }
                }
                .in_current_span()
            })
            .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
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
    ) -> RuntimeTaskId {
        let key = *self.supervisor.get_or_init(|| RuntimeTaskId::from(&handle));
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
            let until = self
                .stop_deadline
                .get()
                .copied()
                .unwrap_or_else(|| Instant::from_std(self.start.deadline));
            let handle = worker.as_mut().ok_or(ProcessStateError::SupervisorAbsent)?;
            tokio::select! {
                biased;
                _ = &mut notified => {},
                joined = handle => {
                    *worker = None;
                    if let Err(cause) = joined { self.supervisor_failed(cause).await; }
                    if self.started.get().is_none() {
                        return Err(ProcessStateError::StartupEvidenceAbsent.into());
                    }
                },
                _ = time::sleep_until(until) => {
                    self.request_stop();
                    // The supervisor still owns the constructor and any native cleanup.
                    return Err(ProcessStateError::StartupRetirementUnconfirmed {
                        stage: self.stage(), deadline: until.into_std(),
                    }.into());
                }

            }
        }
    }

    pub(crate) fn set_stage(&self, stage: StartupStage) {
        self.admission.stage.store(stage as u8, Ordering::Release);
    }

    fn stage(&self) -> StartupStage {
        StartupStage::from_discriminant(self.admission.stage.load(Ordering::Acquire))
    }

    /// Anchor once at the first stop request, even if an initializer still owns I/O.
    pub(crate) fn request_stop(&self) -> Instant {
        let _transition = self
            .publication
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let deadline = *self.stop_deadline.get_or_init(|| {
            let now = Instant::now();
            let requested = now.checked_add(self.shutdown_budget).unwrap_or(now);
            Instant::from_std(self.boundary.stopping(requested.into_std()))
        });
        if let Some(gateway) = self.admission.gateway.get().and_then(Weak::upgrade) {
            gateway.close_mutation_admission();
        }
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
        self.tasks.registry.close();
        self.start.cancellation.cancel();
        self.stop_notice
            .get_or_init(|| self.notifier.stopping().map_err(Arc::new));
        self.changed.notify_waiters();
        deadline
    }

    fn publish_ready(&self) -> NGResult<()> {
        let _transition = self
            .publication
            .lock()
            .map_err(|_| NGError::ServiceUnavailable)?;
        self.start.check()?;
        if self.admission.phase.load(Ordering::Acquire) != STARTING || !self.boundary.ready() {
            return Err(StartupInterrupted::Cancelled.into());
        }
        self.admission.phase.store(READY, Ordering::Release);
        if let Err(error) = self.notifier.ready() {
            self.admission.phase.store(STOPPING, Ordering::Release);
            return Err(error.into());
        }
        Ok(())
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
            _ = time::sleep_until(Instant::from_std(self.start.deadline)) => {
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

    async fn supervise(
        &self,
        mut signals: Signals,
        host_build: HostBuildFingerprint,
    ) -> Option<Retirement> {
        let mut context = self.context.write().await;
        // Keep waiting state inside the already admitted supervisor task allocation.
        let signal = signals.wait(&self.start.cancellation);
        tokio::pin!(signal);
        let initialized = self
            .observe_start(
                async {
                    context.initialize(self, host_build).await?;
                    context
                        .check_responsive(Instant::from_std(self.start.deadline))
                        .await?;
                    self.record_pulse()
                },
                &mut signal,
            )
            .await;
        if let Some(mut failure) = initialized {
            let deadline = self.request_stop();
            failure.cleanup = context.drain(deadline).await.err();
            let error = self.failure.record_startup(failure);
            let _ = self.started.set(Err(error.clone()));
            let _ = self.result.set(Err(error));
            self.admission.phase.store(FAILED, Ordering::Release);
            self.changed.notify_waiters();
            return None;
        }
        drop(context);
        if let Err(primary) = self.publish_ready() {
            let deadline = self.request_stop();
            let context = self.context.read().await;
            let failure = StartupFailure {
                stage: self.stage(),
                primary,
                retirement: None,
                cleanup: context.drain(deadline).await.err(),
            };
            let error = self.failure.record_startup(failure);
            let _ = self.started.set(Err(error.clone()));
            let _ = self.result.set(Err(error));
            self.admission.phase.store(FAILED, Ordering::Release);
            self.changed.notify_waiters();
            return None;
        }
        if let Err(error) = banner::announce_ready() {
            tracing::warn!(%error, "Application ready announcement failed");
        }
        let _ = self.started.set(Ok(()));
        self.changed.notify_waiters();
        let mut ticks = time::interval(self.notifier.interval());
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let signal_failure = loop {
            tokio::select! { biased;
                stop = &mut signal => break stop.err(),
                _ = ticks.tick() => {}
            }
            let context = self.context.read().await;
            let until = Instant::now() + self.admission.pulse_validity;
            let checked = tokio::select! { biased;
                stop = &mut signal => break stop.err(),
                checked = context.check_responsive(until) => checked,
            };
            if let Err(error) = checked
                .and_then(|()| self.record_pulse())
                .and_then(|()| self.notifier.watchdog().map_err(NGError::from))
            {
                break Some(error);
            }
        };
        let deadline = self.request_stop();
        let context = self.context.read().await;
        Some(Retirement {
            signal_failure,
            drain: context.drain(deadline).await,
        })
    }

    /// Bind the process result to the final registry state, including faults during drain.
    fn complete_retirement(&self, retirement: Retirement) {
        let Retirement {
            signal_failure,
            drain,
        } = retirement;
        let signal_failure = signal_failure
            .or_else(|| {
                self.tasks
                    .registry
                    .critical_failure()
                    .map(|cause| NGError::StdError(Box::new(cause)))
            })
            .or_else(|| {
                self.registry_failure
                    .get()
                    .map(|cause| NGError::StdError(Box::new(Arc::clone(cause))))
            });
        let signal_failure = signal_failure.or_else(|| {
            self.stop_notice
                .get()
                .and_then(|result| result.as_ref().err())
                .map(|error| NGError::StdError(Box::new(Arc::clone(error))))
        });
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
    async fn supervisor_failed(&self, cause: JoinError) {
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
    pub async fn wait_for_exit(&self) -> NGResult<ApplicationExit> {
        let process = &self.process;
        let mut task = process.worker.lock().await;
        let supervisor = *process
            .supervisor
            .get()
            .ok_or(ProcessStateError::ExitUnconfirmed)?;
        if let Some(handle) = task.as_mut() {
            if RuntimeTaskId::from(&*handle) != supervisor {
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
        let (joined, faults) = process.tasks.registry.totals();
        Ok(ApplicationExit {
            report: ShutdownReport {
                supervisor: TaskInstanceKey {
                    owner: TaskOwner::Process(process.run_id()),
                    role: TaskRole::ProcessSupervisor,
                    generation: 1,
                },
                deadline: deadline.into_std(),
                joined,
                faults,
            },
            outcome,
            tasks: process.tasks.clone(),
        })
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/process.rs"]
mod tests;
