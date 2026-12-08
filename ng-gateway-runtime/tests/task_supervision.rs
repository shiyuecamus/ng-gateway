//! Root joins remain bounded across success, failure, replacement, cancelled waiters and shutdown.

use ng_gateway_models::lifecycle::{
    FaultScope, StartupStage, TaskCancellation, TaskExit, TaskInstanceKey, TaskLifetime, TaskOwner,
    TaskRole, TaskSpec,
};
use ng_gateway_runtime::{
    admission::ByteBudget, cancellation::Cancellation, supervision::TaskRegistry,
};
use std::{
    error::Error,
    future::pending,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    sync::Arc,
    time::Duration,
};
use tokio::{runtime::Handle, sync::oneshot, time::timeout};

fn owner(generation: u64, lifetime: TaskLifetime) -> TaskSpec {
    TaskSpec {
        installed_at: StartupStage::GatewayStart,
        key: TaskInstanceKey {
            role: TaskRole::TelemetryForwarder,
            owner: TaskOwner::Channel(7),
            generation,
        },
        lifetime,
        fault_scope: FaultScope::Process,
        cancellation: TaskCancellation::JoinOnly,
    }
}

#[tokio::test]
async fn reaping_cannot_use_stop_requested_after_a_resident_returned() -> Result<(), Box<dyn Error>>
{
    let original = ByteBudget::try_new(128 * 1024)?;
    let failure = Cancellation::scope(None, original.clone())?;
    let registry = TaskRegistry::<IoError>::new(&original, Handle::current(), 1, failure.clone())?;
    let (finished, observed) = oneshot::channel();
    let ticket = registry.register(owner(1, TaskLifetime::Resident), || async {
        finished
            .send(())
            .map_err(|()| IoError::from(StdErrorKind::BrokenPipe))
    })?;

    // With one worker, the spawned task returns before this waiter resumes.
    // Keep the join unreaped until after requesting the stop.
    observed.await?;
    ticket.expect_stop();
    registry.close();
    registry.drive().await?;

    let exit = ticket.wait().await;
    assert!(
        matches!(exit, Err(ref fault) if fault.exit() == Some(TaskExit::UnexpectedReturn)),
        "{exit:?}"
    );
    assert!(failure.is_cancelled());
    assert_eq!(registry.totals(), (1, 1));
    Ok(())
}

#[tokio::test]
async fn resident_can_confirm_a_stop_requested_before_it_returns() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let failure = Cancellation::scope(None, original.clone())?;
    let registry = TaskRegistry::<IoError>::new(&original, Handle::current(), 1, failure.clone())?;
    let (stop, stopping) = oneshot::channel();
    let ticket = registry.register(owner(1, TaskLifetime::Resident), || async {
        stopping.await.map_err(IoError::other)
    })?;

    ticket.expect_stop();
    stop.send(())
        .map_err(|()| IoError::from(StdErrorKind::BrokenPipe))?;
    registry.close();
    registry.drive().await?;

    assert_eq!(ticket.wait().await?, TaskExit::Stopped);
    assert!(!failure.is_cancelled());
    assert_eq!(registry.totals(), (1, 0));
    Ok(())
}

#[tokio::test]
async fn unexpected_resident_return_and_typed_errors_remain_inspectable(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let failure = Cancellation::scope(None, original.clone())?;
    let registry = Arc::new(TaskRegistry::<IoError>::new(
        &original,
        Handle::current(),
        2,
        failure.clone(),
    )?);
    let worker = Arc::clone(&registry);
    let drive = tokio::spawn(async move { worker.drive().await });
    let first = registry.register(owner(1, TaskLifetime::Resident), || async { Ok(()) })?;
    assert_eq!(
        first.wait().await.expect_err("resident returned").exit(),
        Some(TaskExit::UnexpectedReturn)
    );
    assert!(failure.is_cancelled());
    let second = registry.register(owner(2, TaskLifetime::Once), || async {
        Err(StdErrorKind::BrokenPipe.into())
    })?;
    let fault = second.wait().await.expect_err("typed work failed");
    assert_eq!(fault.exit(), Some(TaskExit::Failed));
    assert_eq!(
        fault
            .source()
            .and_then(|cause| cause.downcast_ref::<IoError>())
            .map(IoError::kind),
        Some(StdErrorKind::BrokenPipe)
    );
    assert!(
        matches!(registry.register(owner(3, TaskLifetime::Once), || async { Ok(()) }), Err(error) if error.kind()==StdErrorKind::WouldBlock)
    );
    registry.close();
    drive.await??;
    Ok(())
}

#[tokio::test]
async fn old_generation_failure_and_dropped_waiter_do_not_retire_the_replacement(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let failure = Cancellation::scope(None, original.clone())?;
    let registry = Arc::new(TaskRegistry::<IoError>::new(
        &original,
        Handle::current(),
        2,
        failure.clone(),
    )?);
    let worker = Arc::clone(&registry);
    let drive = tokio::spawn(async move { worker.drive().await });
    let (retire, prior) = oneshot::channel();
    let old = registry.register(owner(1, TaskLifetime::Resident), || async {
        prior.await.map_err(IoError::other)?;
        Ok(())
    })?;
    assert!(
        matches!(registry.register(owner(1, TaskLifetime::Resident), || async {Ok(())}), Err(e) if e.kind()==StdErrorKind::AlreadyExists)
    );
    let mut safe = owner(2, TaskLifetime::Resident);
    safe.cancellation = TaskCancellation::AtStop;
    let current = registry.register(safe, pending)?;
    assert!(timeout(Duration::from_millis(1), current.wait())
        .await
        .is_err());
    assert_eq!(
        registry
            .cancel_stopping(current.key())
            .err()
            .map(|e| e.kind()),
        Some(StdErrorKind::PermissionDenied)
    );
    retire
        .send(())
        .map_err(|()| IoError::from(StdErrorKind::BrokenPipe))?;
    assert_eq!(
        old.wait().await.expect_err("old resident returned").exit(),
        Some(TaskExit::UnexpectedReturn)
    );
    assert!(!failure.is_cancelled());
    assert!(registry.critical_failure().is_none());
    current.expect_stop();
    registry.cancel_stopping(current.key())?;
    assert_eq!(current.wait().await?, TaskExit::CancelledAtStop);
    registry.close();
    drive.await??;
    Ok(())
}

#[tokio::test]
async fn repeated_one_shot_jobs_reuse_the_same_single_index_slot() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let registry = Arc::new(TaskRegistry::<IoError>::new(
        &original,
        Handle::current(),
        1,
        Cancellation::scope(None, original.clone())?,
    )?);
    let worker = Arc::clone(&registry);
    let drive = tokio::spawn(async move { worker.drive().await });
    let baseline = original.used_bytes();
    for generation in 1..=100 {
        let ticket =
            registry.register(owner(generation, TaskLifetime::Once), || async { Ok(()) })?;
        assert_eq!(ticket.wait().await?, TaskExit::Completed);
    }
    assert_eq!(original.used_bytes(), baseline);
    registry.close();
    drive.await??;
    Ok(())
}
