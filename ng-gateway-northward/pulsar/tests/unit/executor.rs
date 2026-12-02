//! Real task cancellation/join tests; result observers are deliberately abandoned.
use super::*;
use ng_gateway_runtime::allocation::Buffer;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use tokio::sync::oneshot;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// A reaper already inside poll can consume the owner's abort before its own abort takes effect.
/// Only cancellation after the original admission is closed is expected retirement.
#[tokio::test]
async fn reaper_distinguishes_original_shutdown_abort_from_unexpected_task_cancellation(
) -> TestResult {
    for closing in [true, false] {
        let original = budget()?;
        let idle = original.used_bytes();
        let scope = PulsarExecutor::new(&original, 8, 1)?;
        let (started, running) = oneshot::channel();
        scope
            .spawn(Box::pin(async move {
                let _ = started.send(());
                std::future::pending::<()>().await;
            }))
            .map_err(|_| "fixture task admission")?;
        running.await?;
        {
            let mut state = scope.0.state.lock().map_err(|_| "fixture state poisoned")?;
            state.closed = closing;
            state.tasks.abort_all();
            // Keep the actual reaper alive until it has consumed this cancelled join.
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if scope
                    .0
                    .state
                    .lock()
                    .map_err(|_| "fixture state poisoned")?
                    .tasks
                    .is_empty()
                {
                    return Ok::<(), Box<dyn std::error::Error + Send + Sync>>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
        let result = scope.shutdown().await;
        assert_eq!(result.is_ok(), closing);
        assert_eq!(scope.0.failed.is_cancelled(), !closing);
        drop(scope);
        assert_eq!(original.used_bytes(), idle);
    }
    Ok(())
}

/// One explicit fixture root; production always receives its original SDK budget.
fn budget() -> io::Result<ByteBudget> {
    ByteBudget::try_new(1024 * 1024)
}

/// Actual callback captures stay alive until the blocking worker retires them.
struct Input {
    /// Actual original-domain input backing.
    data: Buffer<u8>,
    /// Observe destruction after the real task join.
    retired: Arc<AtomicBool>,
}
impl Drop for Input {
    fn drop(&mut self) {
        self.retired.store(true, Ordering::Release);
    }
}

/// Cancel only the observer and then retry the same retained actual drain.
#[tokio::test]
async fn dropped_blocking_observer_and_cancelled_shutdown_keep_the_real_job() -> TestResult {
    let original = budget()?;
    let root = original.used_bytes();
    let scope = PulsarExecutor::new(&original, 8, 1)?;
    let fixed = original.used_bytes();
    let retired = Arc::new(AtomicBool::new(false));
    let input = Input {
        data: Buffer::try_new(&original, 4096, |_| 7u8)?,
        retired: Arc::clone(&retired),
    };
    let (release, waiting) = mpsc::sync_channel(1);
    let (started, start) = oneshot::channel();
    let observer = scope.spawn_blocking(move || {
        let _started = started.send(());
        let _release = waiting.recv();
        input
            .data
            .iter()
            .map(|value| usize::from(*value))
            .sum::<usize>()
    });
    start.await?;
    let running = original.used_bytes();
    assert!(running > fixed);
    drop(observer);
    assert!(!retired.load(Ordering::Acquire));
    assert_eq!(original.used_bytes(), running);
    assert!(
        tokio::time::timeout(Duration::from_millis(30), scope.shutdown())
            .await
            .is_err()
    );
    assert!(!retired.load(Ordering::Acquire));
    assert!(original.used_bytes() > root + 4096);
    release.send(())?;
    tokio::time::timeout(Duration::from_secs(2), scope.shutdown()).await??;
    assert!(retired.load(Ordering::Acquire));
    drop(scope);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

/// Reject excess native work and reuse the original authority in the next attempt.
#[tokio::test]
async fn full_blocking_registry_refuses_without_executing_and_recovers_next_attempt() -> TestResult
{
    let original = budget()?;
    let root = original.used_bytes();
    let scope = PulsarExecutor::new(&original, 8, 1)?;
    let (release, waiting) = mpsc::sync_channel(1);
    let (started, start) = oneshot::channel();
    let first = scope.spawn_blocking(move || {
        let _sent = started.send(());
        let _release = waiting.recv();
        17usize
    });
    start.await?;
    let called = Arc::new(AtomicBool::new(false));
    let second_called = Arc::clone(&called);
    assert_eq!(
        scope
            .spawn_blocking(move || {
                second_called.store(true, Ordering::Release);
                19usize
            })
            .await,
        None
    );
    assert!(!called.load(Ordering::Acquire));
    assert!(scope.check().is_err());
    release.send(())?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), first).await?,
        Some(17)
    );
    scope.shutdown().await?;
    drop(scope);
    assert_eq!(original.used_bytes(), root);
    let next = PulsarExecutor::new(&original, 8, 1)?;
    assert_eq!(next.spawn_blocking(|| 23usize).await, Some(23));
    next.shutdown().await?;
    drop(next);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

/// Concurrent result observers cannot strand each other by replacing join wakers.
#[tokio::test]
async fn blocking_results_have_one_stable_reaper_with_multiple_waiters() -> TestResult {
    let original = budget()?;
    let root = original.used_bytes();
    let scope = PulsarExecutor::new(&original, 8, 2)?;
    let (release, waiting) = mpsc::sync_channel(1);
    let first = scope.spawn_blocking(move || {
        let _release = waiting.recv();
        17usize
    });
    let second = scope.spawn_blocking(|| 19usize);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), second).await?,
        Some(19)
    );
    release.send(())?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), first).await?,
        Some(17)
    );
    scope.shutdown().await?;
    drop(scope);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

/// Native async count refusal is visible and actual cancellation destroys captures.
#[tokio::test]
async fn async_count_refusal_is_visible_and_shutdown_destroys_original_input() -> TestResult {
    let original = budget()?;
    let root = original.used_bytes();
    let scope = PulsarExecutor::new(&original, 1, 1)?;
    let retired = Arc::new(AtomicBool::new(false));
    let input = Input {
        data: Buffer::try_new(&original, 4096, |_| 3u8)?,
        retired: Arc::clone(&retired),
    };
    let (started, start) = oneshot::channel();
    assert!(scope
        .spawn(Box::pin(async move {
            let _input = input;
            let _started = started.send(());
            std::future::pending::<()>().await;
        }))
        .is_ok());
    start.await?;
    assert!(!retired.load(Ordering::Acquire));
    assert!(scope.spawn(Box::pin(std::future::pending())).is_err());
    tokio::time::timeout(Duration::from_secs(2), scope.failed()).await?;
    scope.shutdown().await?;
    assert!(retired.load(Ordering::Acquire));
    assert!(scope.spawn(Box::pin(async {})).is_err());
    drop(scope);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

/// Preserve the actual blocking JoinError through repeated shutdown.
#[tokio::test]
async fn actual_blocking_panic_is_not_a_successful_shutdown() -> TestResult {
    let original = budget()?;
    let root = original.used_bytes();
    let scope = PulsarExecutor::new(&original, 8, 1)?;
    let observer =
        scope.spawn_blocking(|| -> usize { panic!("intentional blocking work panic fixture") });
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), observer).await?,
        None
    );
    assert!(scope.shutdown().await.is_err());
    assert!(scope.shutdown().await.is_err());
    drop(scope);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

/// Refuse registry construction in the original exhausted domain and recover.
#[tokio::test]
async fn exhausted_original_domain_refuses_scope_before_any_native_work() -> TestResult {
    let original = budget()?;
    let root = original.used_bytes();
    let remaining = original.limit() - root;
    let held = original
        .reserve(remaining)
        .ok_or("fixture reservation failed")?;
    assert!(
        matches!(PulsarExecutor::new(&original, 8, 1), Err(error) if error.kind() == io::ErrorKind::OutOfMemory)
    );
    assert_eq!(original.used_bytes(), original.limit());
    drop(held);
    let scope = PulsarExecutor::new(&original, 8, 1)?;
    scope.shutdown().await?;
    drop(scope);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

/// Observe async task panics even when no later spawn reaps its handle.
#[tokio::test]
async fn async_panic_is_observed_without_another_native_spawn() -> TestResult {
    let original = budget()?;
    let root = original.used_bytes();
    let scope = PulsarExecutor::new(&original, 8, 1)?;
    assert!(scope
        .spawn(Box::pin(async {
            panic!("intentional async task panic fixture");
        }))
        .is_ok());
    tokio::time::timeout(Duration::from_secs(2), scope.failed()).await?;
    assert!(scope.shutdown().await.is_err());
    drop(scope);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}
