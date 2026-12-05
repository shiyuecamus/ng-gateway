use super::*;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::Arc,
    time::Duration,
};
use tokio::{sync::oneshot, task, time};

#[tokio::test]
async fn retirement_waits_for_the_actual_flush_owner_and_reuses_its_result() -> StdResult<()> {
    let producer = Arc::new(Producer::new());
    let wake = Arc::new(Notify::new());
    let worker_wake = Arc::clone(&wake);
    let (entered, pending) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    producer.start(&Handle::current(), async move {
        worker_wake.notified().await;
        entered.send(()).map_err(|_| StdErrorKind::BrokenPipe)?;
        paused
            .await
            .map_err(|_| StdErrorKind::BrokenPipe)
            .map_err(IoError::from)
    })?;
    assert_eq!(producer.poll(&wake, || None), NG_STATUS_SHUTDOWN_INCOMPLETE);
    pending.await.map_err(|_| StdErrorKind::BrokenPipe)?;
    assert!(!producer.accepting());
    assert_eq!(producer.poll(&wake, || None), NG_STATUS_SHUTDOWN_INCOMPLETE);
    assert!(producer
        .start(&Handle::current(), async { Ok(()) })
        .is_err());
    resume.send(()).map_err(|_| StdErrorKind::BrokenPipe)?;
    time::timeout(Duration::from_secs(2), async {
        loop {
            match producer.poll(&wake, || None) {
                NG_STATUS_OK => break,
                NG_STATUS_SHUTDOWN_INCOMPLETE => task::yield_now().await,
                status => panic!("log producer returned status {status}"),
            }
        }
    })
    .await
    .map_err(|_| StdErrorKind::TimedOut)?;
    assert_eq!(producer.poll(&wake, || None), NG_STATUS_OK);
    Ok(())
}

#[tokio::test]
async fn failed_flush_and_unserved_queued_events_remain_failures() -> StdResult<()> {
    let worker = Producer::new();
    let wake = Notify::new();
    worker.start(&Handle::current(), async {
        Err(IoError::other("sink failed"))
    })?;
    time::timeout(Duration::from_secs(2), async {
        while worker.poll(&wake, || None) == NG_STATUS_SHUTDOWN_INCOMPLETE {
            task::yield_now().await;
        }
    })
    .await
    .map_err(|_| StdErrorKind::TimedOut)?;
    assert_eq!(worker.poll(&wake, || None), NG_STATUS_PLUGIN_FAILURE);
    let idle = Producer::new();
    assert_eq!(idle.poll(&wake, || Some(false)), NG_STATUS_PLUGIN_FAILURE);
    assert_eq!(idle.poll(&wake, || Some(true)), NG_STATUS_PLUGIN_FAILURE);
    Ok(())
}
