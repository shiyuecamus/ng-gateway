use super::*;
use crate::log::host::Logger;
use ng_gateway_models::settings::Settings;
use ng_gateway_runtime::{
    admission::ByteBudget,
    execution::{RuntimeContext, RuntimeOwner},
};
use std::{error::Error, future::pending, io, sync::Arc};
use tokio::sync::oneshot;

fn process(execution: RuntimeContext) -> NGResult<AppProcess> {
    let path =
        std::env::temp_dir().join(format!("ng-startup-absent-{}.toml", uuid::Uuid::new_v4()));
    let settings = Settings::new(path.to_string_lossy().into_owned())?;
    AppProcess::new(
        NGAppContext {
            settings,
            logger: Logger::new(Some(tracing::Level::INFO)),
            log_cleanup: None,
            db_manager: None,
            cache_provider: None,
            web_server: None,
            perm_checker: None,
            gateway: None,
            shutdown_progress: Mutex::new(crate::shutdown::ShutdownProgress::new(
                execution.allocation_budget(),
            )?),
        },
        execution,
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
        tokio::runtime::Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
    let process = Arc::new(process(execution.clone())?);
    process.set_stage(StartupStage::GatewayPrepare);
    let dropped = Arc::new(AtomicBool::new(false));
    let retained = Resource(Arc::clone(&dropped));
    let (entered, started) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let owner = Arc::clone(&process);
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
                    Err(NGError::IoError(io::ErrorKind::BrokenPipe.into()))
                },
                &mut signal,
            )
            .await
    });
    started.await?;
    let original = process.request_stop();
    tokio::task::yield_now().await;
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
        matches!(failure.retirement, Some(NGError::IoError(error)) if error.kind() == io::ErrorKind::BrokenPipe)
    );
    assert!(dropped.load(Ordering::Acquire));
    assert_eq!(process.request_stop(), original);
    assert!(process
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
        tokio::runtime::Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
    let mut process = process(execution.clone())?;
    process.start.deadline = std::time::Instant::now() + Duration::from_millis(10);
    let original = process.start.deadline;
    process.set_stage(StartupStage::Database);
    let mut signal = pending::<NGResult<()>>();
    let failure = process
        .observe_start(
            async {
                tokio::time::sleep(Duration::from_millis(25)).await;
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
    assert_eq!(process.phase.load(Ordering::Acquire), STOPPING);
    let stopped = *process
        .stop_deadline
        .get()
        .ok_or("first interruption did not anchor shutdown")?;
    tokio::time::sleep(Duration::from_millis(2)).await;
    assert_eq!(process.request_stop(), stopped);
    Ok(())
    })
}

#[test]
fn constructor_error_keeps_original_type_without_fabricated_interruption(
) -> Result<(), Box<dyn Error>> {
    let owner = RuntimeOwner::build(
        tokio::runtime::Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
    let process = process(execution.clone())?;
    process.set_stage(StartupStage::Cache);
    let mut signal = pending::<NGResult<()>>();
    let failure = process
        .observe_start(
            async { Err(NGError::IoError(io::ErrorKind::PermissionDenied.into())) },
            &mut signal,
        )
        .await
        .ok_or("failed constructor accepted")?;
    assert_eq!(failure.stage, StartupStage::Cache);
    assert!(
        matches!(failure.primary, NGError::IoError(error) if error.kind() == io::ErrorKind::PermissionDenied)
    );
    assert!(failure.retirement.is_none() && failure.cleanup.is_none());
    Ok(())
    })
}

#[test]
fn abandoned_initializer_waiter_revokes_but_does_not_remove_owned_task(
) -> Result<(), Box<dyn Error>> {
    let owner = RuntimeOwner::build(
        tokio::runtime::Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
        let process = Arc::new(process(execution.clone())?);
        let owner = Arc::clone(&process);
        let (release, released) = oneshot::channel();
        *process.worker.lock().await = Some(tokio::spawn(async move {
            owner.start.cancellation.cancelled().await;
            let _ = released.await;
            let _ = owner.result.set(Ok(()));
            owner.phase.store(STOPPED, Ordering::Release);
        }));
        drop(InitWaiter {
            process: &process,
            armed: true,
        });
        assert!(process.start.cancellation.is_cancelled());
        let deadline = process.request_stop();
        assert!(
            tokio::time::timeout(Duration::from_millis(5), process.retire_worker())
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
        process.retire_worker().await?;
        process.retire_worker().await?;
        assert!(process.worker.lock().await.is_none());
        assert_eq!(process.phase.load(Ordering::Acquire), STOPPED);
        Ok(())
    })
}

#[test]
fn supervisor_panic_rolls_back_retained_context_and_never_becomes_green(
) -> Result<(), Box<dyn Error>> {
    let owner = RuntimeOwner::build(
        tokio::runtime::Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
    let process = process(execution.clone())?;
    *process.worker.lock().await = Some(tokio::spawn(async {
        panic!("qualification supervisor panic");
    }));
    let first = shared_error(process.retire_worker().await)?;
    let second = shared_error(process.retire_worker().await)?;
    assert!(std::ptr::eq(
        first.source().ok_or("first failure source was lost")?,
        second.source().ok_or("second failure source was lost")?,
    ));
    assert!(
        matches!(first.source().and_then(|cause| cause.downcast_ref::<StartupFailure>()), Some(failure)
        if failure.stage == StartupStage::Supervisor && matches!(&failure.primary, NGError::JoinError(error) if error.is_panic()) && failure.cleanup.is_none())
    );
    assert!(process.start.cancellation.is_cancelled());
    assert_eq!(process.phase.load(Ordering::Acquire), FAILED);
    Ok(())
    })
}

#[test]
fn ready_phase_never_admits_after_original_root_cancellation() -> NGResult<()> {
    let owner = RuntimeOwner::build(
        tokio::runtime::Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
        let process = process(execution.clone())?;
        process.phase.store(READY, Ordering::Release);
        assert!(process.admitting());
        process.start.cancellation.cancel();
        assert!(!process.admitting());
        Ok(())
    })
}

#[test]
fn stop_between_ready_and_waiter_retains_real_supervisor_until_retirement(
) -> Result<(), Box<dyn Error>> {
    let owner = RuntimeOwner::build(
        tokio::runtime::Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
        let process = Arc::new(process(execution.clone())?);
        let _ = process.started.set(Ok(()));
        process.phase.store(READY, Ordering::Release);
        let original = process.request_stop();
        let owner = Arc::clone(&process);
        let (release, released) = oneshot::channel();
        *process.worker.lock().await = Some(tokio::spawn(async move {
            let _ = released.await;
            let _ = owner.result.set(Ok(()));
            owner.phase.store(STOPPED, Ordering::Release);
            owner.changed.notify_waiters();
        }));
        let mut wait = Box::pin(process.wait_started());
        assert!(tokio::time::timeout(Duration::from_millis(5), &mut wait)
            .await
            .is_err());
        assert_eq!(process.request_stop(), original);
        release
            .send(())
            .map_err(|_| "supervisor owner disappeared")?;
        assert!(matches!(
            wait.await,
            Err(NGError::StartupInterrupted(StartupInterrupted::Cancelled))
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

impl std::fmt::Display for FailureDrop {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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
        matches!(ProcessFailure::new(&budget), Err(error) if error.kind() == io::ErrorKind::OutOfMemory)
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
        primary: NGError::IoError(io::ErrorKind::BrokenPipe.into()),
        retirement: Some(NGError::IoError(io::ErrorKind::TimedOut.into())),
        cleanup: Some(NGError::IoError(io::ErrorKind::PermissionDenied.into())),
    });
    let repeated = slot.record_retirement(NGError::ServiceUnavailable);
    assert!(std::ptr::eq(
        first.source().ok_or("original failure source missing")?,
        repeated.source().ok_or("repeated failure source missing")?,
    ));
    let original = repeated
        .source()
        .and_then(|cause| cause.downcast_ref::<StartupFailure>())
        .ok_or("startup evidence lost its original type")?;
    assert_eq!(original.stage, StartupStage::Database);
    assert!(
        matches!(&original.primary, NGError::IoError(error) if error.kind() == io::ErrorKind::BrokenPipe)
    );
    assert!(
        matches!(&original.retirement, Some(NGError::IoError(error)) if error.kind() == io::ErrorKind::TimedOut)
    );
    assert!(
        matches!(&original.cleanup, Some(NGError::IoError(error)) if error.kind() == io::ErrorKind::PermissionDenied)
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
        tokio::runtime::Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
    let process = process(execution.clone())?;
    let budget = process.execution.allocation_budget().clone();
    let failure = process
        .failure
        .record_retirement(NGError::IoError(io::ErrorKind::BrokenPipe.into()));
    let _ = process.result.set(Err(failure));
    process.phase.store(FAILED, Ordering::Release);
    let first = shared_error(process.retire_worker().await)?;
    let second = shared_error(process.retire_worker().await)?;
    drop(process);
    assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
    assert!(std::ptr::eq(
        first.source().ok_or("first failure source missing")?,
        second.source().ok_or("second failure source missing")?,
    ));
    assert!(
        matches!(first.source().and_then(|cause| cause.downcast_ref::<NGError>()), Some(NGError::IoError(error)) if error.kind() == io::ErrorKind::BrokenPipe)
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
fn missing_process_evidence_returns_typed_refusals() -> NGResult<()> {
    let owner = RuntimeOwner::build(
        tokio::runtime::Builder::new_current_thread().enable_all(),
        ByteBudget::try_new(64 * 1024 * 1024)?,
    )?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async move {
        let process = process(execution.clone())?;
        assert!(matches!(
            process.wait_started().await,
            Err(NGError::ProcessState(ProcessStateError::SupervisorAbsent))
        ));
        assert!(matches!(
            process.retire_worker().await,
            Err(NGError::ProcessState(ProcessStateError::ExitUnconfirmed))
        ));
        *process.worker.lock().await = Some(tokio::spawn(async {}));
        assert!(matches!(
            process.wait_started().await,
            Err(NGError::ProcessState(
                ProcessStateError::StartupEvidenceAbsent
            ))
        ));
        assert!(!process.admitting());
        assert!(process.worker.lock().await.is_none());
        Ok(())
    })
}
