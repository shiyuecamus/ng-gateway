//! Queueing, rejection, deadlines and cancellation cannot fabricate a durable control receipt.

use super::{CoreIngress, IngressFailure};
use chrono::Utc;
use ng_gateway_models::{broker::IngressReceipt, value::NGValue};
use ng_gateway_sdk::northward::{
    event_ingress::NorthwardEventSender, model::WritePoint, NorthwardEvent,
};
use std::{
    error::Error as StdError,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, time};
use tokio_util::sync::CancellationToken;

type TestResult = Result<(), Box<dyn StdError + Send + Sync>>;

/// Build one caller-owned test intent; it has no physical host or driver.
fn control(value: bool) -> NorthwardEvent {
    NorthwardEvent::WritePoint(WritePoint {
        received_at: Instant::now(),
        request_id: "owned-correlation".into(),
        idempotency_key: "owned-stable-intent".parse().expect("fixture key"),
        point_id: 1,
        value: NGValue::Boolean(value),
        timestamp: Utc::now(),
        timeout_ms: Some(1000),
    })
}

/// The native policy cannot observe success while Core only owns the in-memory event.
#[tokio::test]
async fn queued_control_waits_for_the_original_durable_receipt() -> TestResult {
    let (sender, mut receiver) = mpsc::channel(1);
    let sender = NorthwardEventSender::from(sender);
    let cancel = CancellationToken::new();
    let admission = CoreIngress {
        sender: &sender,
        cancel: &cancel,
        registration_timeout: Duration::from_secs(1),
    };
    let future = admission.forward(control(true).into());
    tokio::pin!(future);
    let received = tokio::select! {
        value = receiver.recv() => value.ok_or("missing host ingress")?,
        result = &mut future => return Err(format!("queueing falsely completed durable admission: {result:?}").into()),
    };
    let (_, receipt, _) = received.into_parts();
    let receipt = receipt.ok_or("control omitted durable receipt")?;
    assert!(time::timeout(Duration::from_millis(5), &mut future)
        .await
        .is_err());
    let proof = IngressReceipt::Registered("00000000-0000-0000-0000-000000000007".parse()?);
    assert!(receipt.send(proof).is_ok());
    assert_eq!(future.await?, proof);
    Ok(())
}

/// A host rejection closes the exact receipt and is never a successful acknowledgement.
#[tokio::test]
async fn rejected_control_and_closed_ingress_remain_failures() -> TestResult {
    let (sender, mut receiver) = mpsc::channel(1);
    let sender = NorthwardEventSender::from(sender);
    let cancel = CancellationToken::new();
    let admission = CoreIngress {
        sender: &sender,
        cancel: &cancel,
        registration_timeout: Duration::from_secs(1),
    };
    let reject = async {
        let event = receiver.recv().await.ok_or("missing rejected ingress")?;
        drop(event);
        Ok::<_, Box<dyn StdError + Send + Sync>>(())
    };
    let (result, rejected) = tokio::join!(admission.forward(control(false).into()), reject);
    rejected?;
    assert_eq!(result, Err(IngressFailure::NotRegistered));
    drop(receiver);
    assert_eq!(
        admission.forward(control(false).into()).await,
        Err(IngressFailure::Closed)
    );
    Ok(())
}

/// Timeout is unconfirmed even if the original Core owner tries to send a late receipt.
#[tokio::test]
async fn expired_registration_does_not_accept_a_late_receipt() -> TestResult {
    let (sender, mut receiver) = mpsc::channel(1);
    let sender = NorthwardEventSender::from(sender);
    let cancel = CancellationToken::new();
    let admission = CoreIngress {
        sender: &sender,
        cancel: &cancel,
        registration_timeout: Duration::from_millis(5),
    };
    let (result, event) = tokio::join!(admission.forward(control(true).into()), receiver.recv());
    assert_eq!(result, Err(IngressFailure::Deadline));
    let (_, receipt, _) = event.ok_or("missing timed out ingress")?.into_parts();
    assert!(receipt
        .ok_or("missing timed out control receipt")?
        .send(IngressReceipt::Unavailable)
        .is_err());
    Ok(())
}

/// Cancelling an admitted waiter cannot convert the eventual Core result into protocol success.
#[tokio::test]
async fn cancelled_registration_preserves_the_unconfirmed_boundary() -> TestResult {
    let (sender, mut receiver) = mpsc::channel(1);
    let sender = NorthwardEventSender::from(sender);
    let cancel = CancellationToken::new();
    let admission = CoreIngress {
        sender: &sender,
        cancel: &cancel,
        registration_timeout: Duration::from_secs(1),
    };
    let abort = async {
        let event = receiver.recv().await.ok_or("missing cancelled ingress")?;
        cancel.cancel();
        Ok::<_, Box<dyn StdError + Send + Sync>>(event)
    };
    let (result, event) = tokio::join!(admission.forward(control(true).into()), abort);
    assert_eq!(result, Err(IngressFailure::Cancelled));
    let (_, receipt, _) = event?.into_parts();
    assert!(receipt
        .ok_or("missing cancelled control receipt")?
        .send(IngressReceipt::Unavailable)
        .is_err());
    assert_eq!(
        admission.forward(control(true).into()).await,
        Err(IngressFailure::Cancelled)
    );
    assert!(receiver.try_recv().is_err());
    Ok(())
}
