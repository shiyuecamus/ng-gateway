//! Assignment changes come from the broker callback, independently of timer polling.

use super::Assignment;
use futures_util::FutureExt;
use ng_gateway_sdk::error::NorthwardError;
use std::{error::Error, time::Duration};
use tokio::{
    sync::watch,
    time::{self, Instant},
};

#[tokio::test]
async fn standby_waits_for_positions_without_timing_out() -> Result<(), Box<dyn Error>> {
    let (tx, mut rx) = watch::channel(Assignment::Standby);
    let ready = Assignment::wait(&mut rx, Duration::ZERO);
    tokio::pin!(ready);
    assert!(time::timeout(Duration::from_millis(20), ready.as_mut())
        .await
        .is_err());
    tx.send(Assignment::Positioned)?;
    ready.await?;
    Ok(())
}

#[tokio::test]
async fn revocation_stops_readiness_without_renewing_enrollment() -> Result<(), Box<dyn Error>> {
    let (tx, mut rx) = watch::channel(Assignment::Positioned);
    assert!(tx.send_if_modified(Assignment::revoke));
    let original = *tx.borrow();
    assert!(matches!(original, Assignment::Enrolling(_)));
    assert!(!tx.send_if_modified(Assignment::revoke));
    assert_eq!(*tx.borrow(), original);
    assert!(matches!(
        Assignment::wait(&mut rx, Duration::ZERO).await,
        Err(NorthwardError::RuntimeError { reason }) if reason == "Kafka assignment deadline elapsed"
    ));
    Ok(())
}

#[tokio::test]
async fn only_the_broker_can_end_initial_enrollment() -> Result<(), Box<dyn Error>> {
    let (waiting, mut first) = watch::channel(Assignment::Enrolling(Instant::now()));
    assert!(!waiting.send_if_modified(Assignment::revoke));
    assert!(matches!(
        Assignment::wait(&mut first, Duration::ZERO).await,
        Err(NorthwardError::RuntimeError { reason }) if reason == "Kafka assignment deadline elapsed"
    ));
    waiting.send(Assignment::Standby)?;
    assert!(Assignment::wait(&mut first, Duration::ZERO)
        .now_or_never()
        .is_none());
    waiting.send(Assignment::Positioned)?;
    waiting.send(Assignment::Standby)?;
    assert!(Assignment::wait(&mut first, Duration::ZERO)
        .now_or_never()
        .is_none());
    waiting.send(Assignment::Positioned)?;
    drop(waiting);
    assert!(matches!(
        Assignment::wait(&mut first, Duration::ZERO).await,
        Err(NorthwardError::RuntimeError { reason }) if reason == "Kafka worker exited before assignment"
    ));
    Ok(())
}
