use super::*;
use ::uuid::Uuid;
use ng_gateway_domain::settings::Settings;
use ng_gateway_models::lifecycle::TaskOwner;
use ng_gateway_runtime::{
    admission::ByteBudget,
    execution::{RuntimeContext, RuntimeOwner},
};
use std::{
    env,
    error::Error,
    fmt::{Display, Formatter, Result as FmtResult},
    future::pending,
    io::ErrorKind as StdErrorKind,
    ptr,
    sync::{atomic::AtomicBool, Arc},
    time::Instant,
};
use tokio::{runtime::Builder, sync::oneshot, task, time};

fn process(execution: RuntimeContext) -> NGResult<AppProcess> {
    let path = env::temp_dir().join(format!("ng-startup-absent-{}.toml", Uuid::new_v4()));
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    let deadline = Arc::new(ProcessDeadline::new(&settings.general)?);
    let context = ServiceState::new(settings, execution.allocation_budget().clone().into())?;
    let ownership = Arc::new(Semaphore::new(1));
    AppProcess::new(
        context,
        execution,
        deadline,
        ProcessClaim::acquire_from(&ownership)?,
    )
}

struct Resource(Arc<AtomicBool>);
impl Drop for Resource {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn shared_error(result: NGResult<()>) -> Result<ProcessFailure, Box<dyn Error>> {
    match result {
        Err(NGError::Process(error)) => Ok(error),
        other => Err(format!("expected retained failure, received {other:?}").into()),
    }
}

#[test]
fn cancellation_retains_constructor_until_real_exit_and_preserves_late_error(
) -> Result<(), Box<dyn Error>> {
    let owner = RuntimeOwner::build(
        Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
    let process = process(execution.clone())?.admit()?;
    process.set_stage(StartupStage::GatewayPrepare);
    let dropped = Arc::new(AtomicBool::new(false));
    let retained = Resource(Arc::clone(&dropped));
    let (entered, started) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let owner = process.clone();
    let join = tokio::spawn(async move {
        let signal = async {
            owner.start.cancellation.cancelled().await;
            Ok(())
        };
        tokio::pin!(signal);
        owner
            .observe_start(
                async {
                    let _resource = retained;
                    let _ = entered.send(());
                    released.await.map_err(|_| NGError::ServiceUnavailable)?;
                    owner.set_stage(StartupStage::WebStart);
                    Err(NGError::IoError(StdErrorKind::BrokenPipe.into()))
                },
                &mut signal,
            )
            .await
    });
    started.await?;
    let original = process.request_stop();
    task::yield_now().await;
    assert!(
        !join.is_finished(),
        "revocation abandoned the actual constructor"
    );
    assert!(!dropped.load(Ordering::Acquire));
    release
        .send(())
        .map_err(|_| "constructor owner disappeared")?;
    let failure = join
        .await?
        .ok_or("late constructor incorrectly became ready")?;
    assert_eq!(failure.stage, StartupStage::GatewayPrepare);
    assert!(matches!(
        failure.primary,
        NGError::StartupInterrupted(StartupInterrupted::Cancelled)
    ));
    assert!(
        matches!(failure.retirement, Some(NGError::IoError(error)) if error.kind() == StdErrorKind::BrokenPipe)
    );
    assert!(dropped.load(Ordering::Acquire));
    assert_eq!(process.request_stop(), original);
    assert!(process
        .admission
        .phase
        .compare_exchange(STARTING, READY, Ordering::AcqRel, Ordering::Acquire)
        .is_err());
    Ok(())
    })
}

#[test]
fn original_deadline_remains_primary_after_late_constructor_success() -> Result<(), Box<dyn Error>>
{
    let owner = RuntimeOwner::build(
        Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
    let mut process = process(execution.clone())?;
    process.start.deadline = Instant::now() + Duration::from_millis(10);
    let original = process.start.deadline;
    process.set_stage(StartupStage::Database);
    let mut signal = pending::<NGResult<()>>();
    let failure = process
        .observe_start(
            async {
                time::sleep(Duration::from_millis(25)).await;
                Ok(())
            },
            &mut signal,
        )
        .await
        .ok_or("late constructor success became ready")?;
    assert_eq!(failure.stage, StartupStage::Database);
    assert!(
        matches!(failure.primary, NGError::StartupInterrupted(StartupInterrupted::Deadline { deadline }) if deadline == original)
    );
    assert!(failure.retirement.is_none());
    assert_eq!(process.admission.phase.load(Ordering::Acquire), STOPPING);
    let stopped = *process
        .stop_deadline
        .get()
        .ok_or("first interruption did not anchor shutdown")?;
    time::sleep(Duration::from_millis(2)).await;
    assert_eq!(process.request_stop(), stopped);
    Ok(())
    })
}

#[test]
fn constructor_error_keeps_original_type_without_fabricated_interruption(
) -> Result<(), Box<dyn Error>> {
    let owner = RuntimeOwner::build(
        Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
    let process = process(execution.clone())?;
    process.set_stage(StartupStage::Permissions);
    let mut signal = pending::<NGResult<()>>();
    let failure = process
        .observe_start(
            async { Err(NGError::IoError(StdErrorKind::PermissionDenied.into())) },
            &mut signal,
        )
        .await
        .ok_or("failed constructor accepted")?;
    assert_eq!(failure.stage, StartupStage::Permissions);
    assert!(
        matches!(failure.primary, NGError::IoError(error) if error.kind() == StdErrorKind::PermissionDenied)
    );
    assert!(failure.retirement.is_none() && failure.cleanup.is_none());
    Ok(())
    })
}

#[test]
fn abandoned_initializer_waiter_revokes_but_does_not_remove_owned_task(
) -> Result<(), Box<dyn Error>> {
    let owner = RuntimeOwner::build(
        Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
        let process = process(execution.clone())?.admit()?;
        let application = Application {
            process: process.clone(),
        };
        let owner = process.clone();
        let (release, released) = oneshot::channel();
        let supervisor = process.retain_supervisor(
            &mut *process.worker.lock().await,
            tokio::spawn(async move {
                owner.start.cancellation.cancelled().await;
                let _ = released.await;
                let _ = owner.result.set(Ok(()));
                owner.admission.phase.store(STOPPED, Ordering::Release);
            }),
        );
        drop(InitWaiter {
            process: &process,
            armed: true,
        });
        assert!(process.start.cancellation.is_cancelled());
        let deadline = process.request_stop();
        assert!(
            time::timeout(Duration::from_millis(5), application.wait_for_exit())
                .await
                .is_err()
        );
        assert!(process
            .worker
            .lock()
            .await
            .as_ref()
            .is_some_and(|task| !task.is_finished()));
        assert_eq!(process.request_stop(), deadline);
        release.send(()).map_err(|_| "retained task disappeared")?;
        let first = application.wait_for_exit().await?;
        assert_eq!(process.supervisor.get(), Some(&supervisor));
        assert_eq!(
            first.report.supervisor.owner,
            TaskOwner::Process(process.run_id())
        );
        assert_eq!(first.report.deadline, deadline.into_std());
        let original_supervisor = first.report.supervisor;
        first.into_result()?;
        let repeated = application.stop().await?;
        assert_eq!(repeated.report.supervisor, original_supervisor);
        assert_eq!(repeated.report.deadline, deadline.into_std());
        repeated.into_result()?;
        assert!(process.worker.lock().await.is_none());
        assert_eq!(process.admission.phase.load(Ordering::Acquire), STOPPED);
        Ok(())
    })
}

#[test]
fn waiters_share_supervisor_panic() -> Result<(), Box<dyn Error>> {
    let owner = RuntimeOwner::build(
        Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
    let process = process(execution.clone())?.admit()?;
    let application = Application { process: process.clone() };
    process.retain_supervisor(&mut *process.worker.lock().await, tokio::spawn(async {
        panic!("qualification supervisor panic");
    }));
    let first = shared_error(application.wait_for_exit().await?.into_result())?;
    let second = shared_error(application.wait_for_exit().await?.into_result())?;
    assert!(ptr::eq(
        first.source().ok_or("first failure source was lost")?,
        second.source().ok_or("second failure source was lost")?,
    ));
    assert!(
        matches!(first.source().and_then(|cause| cause.downcast_ref::<StartupFailure>()), Some(failure)
        if failure.stage == StartupStage::Supervisor && matches!(&failure.primary, NGError::JoinError(error) if error.is_panic()) && failure.cleanup.is_none())
    );
    assert!(process.start.cancellation.is_cancelled());
    assert_eq!(process.admission.phase.load(Ordering::Acquire), FAILED);
    Ok(())
    })
}

#[test]
fn ready_phase_never_admits_after_original_root_cancellation() -> NGResult<()> {
    let owner = RuntimeOwner::build(
        Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
        let process = process(execution.clone())?;
        let readiness = process.readiness();
        assert!(Shared::ptr_eq(&readiness, &process.readiness()));
        assert!(readiness.is_admitted_by(execution.allocation_budget()));
        assert!(!readiness.is_ready());
        process.admission.phase.store(READY, Ordering::Release);
        assert!(readiness.is_ready());
        process.start.cancellation.cancel();
        assert!(!readiness.is_ready());
        Ok(())
    })
}

#[test]
fn stop_between_ready_and_waiter_retains_real_supervisor_until_retirement(
) -> Result<(), Box<dyn Error>> {
    let owner = RuntimeOwner::build(
        Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
        let process = process(execution.clone())?.admit()?;
        let _ = process.started.set(Ok(()));
        process.admission.phase.store(READY, Ordering::Release);
        let original = process.request_stop();
        let owner = process.clone();
        let (release, released) = oneshot::channel();
        process.retain_supervisor(
            &mut *process.worker.lock().await,
            tokio::spawn(async move {
                let _ = released.await;
                let _ = owner.result.set(Ok(()));
                owner.admission.phase.store(STOPPED, Ordering::Release);
                owner.changed.notify_waiters();
            }),
        );
        let mut wait = Box::pin(process.wait_started());
        assert!(time::timeout(Duration::from_millis(5), &mut wait)
            .await
            .is_err());
        assert_eq!(process.request_stop(), original);
        release
            .send(())
            .map_err(|_| "supervisor owner disappeared")?;
        assert!(matches!(
            wait.await,
            Err(NGError::StartupInterrupted(
                StartupInterrupted::RetiredAfterReady
            ))
        ));
        assert!(process.worker.lock().await.is_none());
        Ok(())
    })
}

/// Original credit remains charged while the actual stored cause is destroyed.
#[derive(Debug)]
struct FailureDrop {
    budget: ByteBudget,
    dropped: Arc<AtomicBool>,
}

impl Display for FailureDrop {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        output.write_str("retained process cause")
    }
}

impl Error for FailureDrop {}

impl Drop for FailureDrop {
    fn drop(&mut self) {
        assert!(self.budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        self.dropped.store(true, Ordering::Release);
    }
}

/// Refusal does not publish a slot; its last alias owns physical retirement.
#[test]
fn process_failure_slot_refuses_quota_and_retires_after_last_alias() -> Result<(), Box<dyn Error>> {
    let root1 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root1.checked_add(65_536).expect("test quota total"))
        .expect("test budget admission");
    let held = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or("quota setup failed")?;
    assert!(
        matches!(ProcessFailure::new(&budget), Err(error) if error.kind() == StdErrorKind::OutOfMemory)
    );
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(held);
    let slot = ProcessFailure::new(&budget)?;
    let charged = budget.used_bytes();
    assert!(charged > root1);
    let dropped = Arc::new(AtomicBool::new(false));
    let failure = slot.record_retirement(NGError::StdError(Box::new(FailureDrop {
        budget: budget.clone(),
        dropped: Arc::clone(&dropped),
    })));
    let late = failure.clone();
    drop(slot);
    drop(failure);
    assert_eq!(budget.used_bytes(), charged);
    assert!(!dropped.load(Ordering::Acquire));
    drop(late);
    assert!(dropped.load(Ordering::Acquire));
    assert_eq!(budget.used_bytes(), root1);
    drop(ProcessFailure::new(&budget)?);
    assert_eq!(budget.used_bytes(), root1);
    Ok(())
}

/// A repeated publication never replaces original primary, late or rollback causes.
#[test]
fn process_failure_publication_preserves_all_original_typed_causes() -> Result<(), Box<dyn Error>> {
    let root2 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root2.checked_add(65_536).expect("test quota total"))
        .expect("test budget admission");
    let slot = ProcessFailure::new(&budget)?;
    let first = slot.record_startup(StartupFailure {
        stage: StartupStage::Database,
        primary: NGError::IoError(StdErrorKind::BrokenPipe.into()),
        retirement: Some(NGError::IoError(StdErrorKind::TimedOut.into())),
        cleanup: Some(NGError::IoError(StdErrorKind::PermissionDenied.into())),
    });
    let repeated = slot.record_retirement(NGError::ServiceUnavailable);
    assert!(ptr::eq(
        first.source().ok_or("original failure source missing")?,
        repeated.source().ok_or("repeated failure source missing")?,
    ));
    let original = repeated
        .source()
        .and_then(|cause| cause.downcast_ref::<StartupFailure>())
        .ok_or("startup evidence lost its original type")?;
    assert_eq!(original.stage, StartupStage::Database);
    assert!(
        matches!(&original.primary, NGError::IoError(error) if error.kind() == StdErrorKind::BrokenPipe)
    );
    assert!(
        matches!(&original.retirement, Some(NGError::IoError(error)) if error.kind() == StdErrorKind::TimedOut)
    );
    assert!(
        matches!(&original.cleanup, Some(NGError::IoError(error)) if error.kind() == StdErrorKind::PermissionDenied)
    );
    assert!(original.source().is_some());
    drop((slot, first, repeated));
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Completed retirement and repeated waits share one source after process teardown.
#[test]
fn retired_process_failure_survives_process_and_repeated_waits() -> Result<(), Box<dyn Error>> {
    let owner = RuntimeOwner::build(
        Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
    let process = process(execution.clone())?.admit()?;
    let application = Application { process: process.clone() };
    let budget = process.execution.allocation_budget().clone();
    let failure = process
        .failure
        .record_retirement(NGError::IoError(StdErrorKind::BrokenPipe.into()));
    let _ = process.result.set(Err(failure));
    process.admission.phase.store(FAILED, Ordering::Release);
    process.retain_supervisor(&mut *process.worker.lock().await, tokio::spawn(async {}));
    process.request_stop();
    let first = shared_error(application.wait_for_exit().await?.into_result())?;
    let second = shared_error(application.wait_for_exit().await?.into_result())?;
    drop(process);
    drop(application);
    assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
    assert!(ptr::eq(
        first.source().ok_or("first failure source missing")?,
        second.source().ok_or("second failure source missing")?,
    ));
    assert!(
        matches!(first.source().and_then(|cause| cause.downcast_ref::<NGError>()), Some(NGError::IoError(error)) if error.kind() == StdErrorKind::BrokenPipe)
    );
    drop(first);
    assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
    drop(second);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
    })
}

/// Missing real supervisor evidence is a typed refusal, never fabricated readiness.
#[test]
fn missing_process_evidence_refuses() -> NGResult<()> {
    let owner = RuntimeOwner::build(
        Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
        let process = process(execution.clone())?.admit()?;
        let application = Application {
            process: process.clone(),
        };
        assert!(matches!(
            process.wait_started().await,
            Err(NGError::ProcessState(ProcessStateError::SupervisorAbsent))
        ));
        assert!(matches!(
            application.wait_for_exit().await,
            Err(NGError::ProcessState(ProcessStateError::ExitUnconfirmed))
        ));
        process.retain_supervisor(&mut *process.worker.lock().await, tokio::spawn(async {}));
        assert!(matches!(
            process.wait_started().await,
            Err(NGError::ProcessState(
                ProcessStateError::StartupEvidenceAbsent
            ))
        ));
        assert!(!process.admission.is_ready());
        assert!(process.worker.lock().await.is_none());
        Ok(())
    })
}

/// The process claim is exclusive and cannot be used to locate its lifecycle owner.
#[test]
fn single_installed_application() -> NGResult<()> {
    let runtime = RuntimeOwner::build(
        Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = runtime.context().clone();
    runtime.runtime().block_on(async {
        let claim = ProcessClaim::acquire()?;
        let process = process(execution)?.admit()?;
        let application = Application {
            process: process.clone(),
        };
        assert!(matches!(
            ProcessClaim::acquire(),
            Err(NGError::ProcessState(
                ProcessStateError::InitializationClaimed
            ))
        ));
        drop(claim);
        let reacquired = ProcessClaim::acquire()?;
        drop(reacquired);
        assert!(Shared::ptr_eq(&process, &application.process));
        assert!(!process.readiness().is_ready());
        assert!(matches!(
            application.context(),
            Err(NGError::ServiceUnavailable)
        ));
        assert!(matches!(
            application.wait_for_exit().await,
            Err(NGError::ProcessState(ProcessStateError::ExitUnconfirmed))
        ));
        Ok(())
    })
}
