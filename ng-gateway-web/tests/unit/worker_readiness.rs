use super::*;
use ng_gateway_domain::error::NGError;
use ng_gateway_runtime::cancellation::Cancellation;
use std::{
    error::Error,
    future::Future,
    task::Waker,
    time::{Duration, Instant},
};

struct ServiceProbe(Cell<Poll<Result<(), ()>>>);

impl Service<()> for ServiceProbe {
    type Response = ();
    type Error = ();
    type Future = Ready<Result<(), ()>>;

    fn poll_ready(&self, _: &mut Context<'_>) -> Poll<Result<(), ()>> {
        self.0.get()
    }

    fn call(&self, _: ()) -> Self::Future {
        ready(Ok(()))
    }
}

#[tokio::test]
async fn each_live_service_must_report_real_readiness_before_startup() -> Result<(), Box<dyn Error>>
{
    let budget = ByteBudget::try_new(16 * 1024)?;
    let workers = WorkerReadiness::new(&budget, 2)?;
    let startup = StartupContext {
        cancellation: Cancellation::scope(None, budget)?,
        deadline: Instant::now() + Duration::from_secs(5),
    };
    let first = workers
        .new_transform(ServiceProbe(Cell::new(Poll::Ready(Ok(())))))
        .await
        .map_err(|()| "first service construction failed")?;
    let second = workers
        .new_transform(ServiceProbe(Cell::new(Poll::Pending)))
        .await
        .map_err(|()| "second service construction failed")?;
    let mut cx = Context::from_waker(Waker::noop());
    assert!(first.poll_ready(&mut cx).is_ready());
    assert!(first.poll_ready(&mut cx).is_ready());
    assert!(second.poll_ready(&mut cx).is_pending());
    let all = workers.wait(2, &startup);
    tokio::pin!(all);
    assert!(Future::poll(all.as_mut(), &mut cx).is_pending());

    second.service.0.set(Poll::Ready(Err(())));
    assert_eq!(second.poll_ready(&mut cx), Poll::Ready(Err(())));
    drop(first);
    second.service.0.set(Poll::Ready(Ok(())));
    assert_eq!(second.poll_ready(&mut cx), Poll::Ready(Ok(())));
    assert!(Future::poll(all.as_mut(), &mut cx).is_pending());
    let replacement = workers
        .new_transform(ServiceProbe(Cell::new(Poll::Ready(Ok(())))))
        .await
        .map_err(|()| "replacement service construction failed")?;
    assert!(replacement.poll_ready(&mut cx).is_ready());
    all.await?;
    Ok(())
}

#[tokio::test]
async fn cancelled_or_expired_startup_does_not_wait_for_a_worker() -> Result<(), Box<dyn Error>> {
    let budget = ByteBudget::try_new(16 * 1024)?;
    let workers = WorkerReadiness::new(&budget, 2)?;
    let mut startup = StartupContext {
        cancellation: Cancellation::scope(None, budget)?,
        deadline: Instant::now(),
    };
    assert!(matches!(
        workers.wait(1, &startup).await,
        Err(NGError::StartupInterrupted(
            StartupInterrupted::Deadline { .. }
        ))
    ));
    startup.deadline += Duration::from_secs(10);
    startup.cancellation.cancel();
    assert!(matches!(
        workers.wait(1, &startup).await,
        Err(NGError::StartupInterrupted(StartupInterrupted::Cancelled))
    ));
    Ok(())
}
