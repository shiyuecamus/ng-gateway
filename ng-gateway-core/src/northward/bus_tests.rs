use super::{NorthwardEventEnvelope, NorthwardEventsBus, RejectedNorthwardEvent};
use bytes::Bytes;
use chrono::Utc;
use futures::poll;
use ng_gateway_common::metrics::{
    channel::{bounded, InstrumentedReceiver},
    NGMetricsHub,
};
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::settings::Northward;
use ng_gateway_sdk::{
    northward::{
        model::{Command, WritePoint},
        types::TargetType,
        NorthwardEvent,
    },
    value::NGValue,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Weak,
    },
    time::Duration,
};
use tokio::time::timeout;

fn write_event(value: NGValue) -> NorthwardEvent {
    NorthwardEvent::WritePoint(WritePoint {
        received_at: std::time::Instant::now(),
        request_id: "write-request".into(),
        idempotency_key: "write-intent".into(),
        point_id: 17,
        value,
        timestamp: Utc::now(),
        timeout_ms: Some(1000),
    })
}

fn settings(count: usize, bytes: usize, single: usize, depth: usize) -> NGResult<Northward> {
    Ok(serde_json::from_value(serde_json::json!({
        "events_max_pending": count,
        "events_max_bytes": bytes,
        "event_max_bytes": single,
        "events_max_in_flight": 1,
        "event_max_depth": depth,
    }))?)
}

fn fixture(
    limits: &Northward,
    capacity: usize,
) -> NGResult<(
    NorthwardEventsBus,
    InstrumentedReceiver<NorthwardEventEnvelope>,
)> {
    let metrics = NGMetricsHub::new()?;
    let (sender, receiver) = bounded(&metrics, "bus-resource-tests", capacity)?;
    Ok((NorthwardEventsBus::new(sender, limits)?, receiver))
}

async fn receive(
    receiver: &mut InstrumentedReceiver<NorthwardEventEnvelope>,
) -> NGResult<NorthwardEventEnvelope> {
    timeout(Duration::from_secs(1), receiver.recv())
        .await
        .map_err(|_| NGError::Error("event was not queued".into()))?
        .ok_or_else(|| NGError::Error("event queue closed unexpectedly".into()))
}

async fn rejection(
    bus: &NorthwardEventsBus,
    event: NorthwardEvent,
) -> NGResult<RejectedNorthwardEvent> {
    bus.submit(9, Weak::new(), event)
        .await
        .err()
        .ok_or_else(|| NGError::Error("event unexpectedly bypassed its resource limit".into()))
}

#[tokio::test]
async fn count_budget_includes_dequeued_events_until_processing_finishes() -> NGResult<()> {
    let event = write_event(NGValue::Boolean(true));
    let size = serde_json::to_vec(&event)?.len();
    let (bus, mut receiver) = fixture(&settings(2, 8 * size, size, 16)?, 4)?;
    for _ in 0..2 {
        bus.submit(9, Weak::new(), event.clone())
            .await
            .map_err(|error| error.reason)?;
    }
    let processing = receive(&mut receiver).await?;
    assert!(matches!(
        rejection(&bus, event.clone()).await?.reason,
        NGError::ResourceExhausted(_)
    ));
    drop(processing);
    bus.submit(9, Weak::new(), event)
        .await
        .map_err(|error| error.reason)?;
    drop(receive(&mut receiver).await?);
    drop(receive(&mut receiver).await?);
    Ok(())
}

#[tokio::test]
async fn byte_rejections_do_not_leak_count_and_payload_budget_survives_dequeue() -> NGResult<()> {
    let event = write_event(NGValue::String(Arc::from("large-value".repeat(32))));
    let size = serde_json::to_vec(&event)?.len();
    let (bus, mut receiver) = fixture(&settings(4, 2 * size - 1, size, 16)?, 4)?;
    bus.submit(9, Weak::new(), event.clone())
        .await
        .map_err(|error| error.reason)?;
    let processing = receive(&mut receiver).await?;
    for _ in 0..8 {
        assert!(matches!(
            rejection(&bus, event.clone()).await?.reason,
            NGError::ResourceExhausted(_)
        ));
    }
    drop(processing);
    bus.submit(9, Weak::new(), event)
        .await
        .map_err(|error| error.reason)?;
    drop(receive(&mut receiver).await?);
    Ok(())
}

#[tokio::test]
async fn cancelling_a_blocked_submit_returns_both_count_and_byte_reservations() -> NGResult<()> {
    let event = write_event(NGValue::Boolean(true));
    let size = serde_json::to_vec(&event)?.len();
    // Each iteration makes a different reservation the limiting resource.
    for (count, bytes) in [(2, 3 * size), (3, 2 * size)] {
        let (bus, mut receiver) = fixture(&settings(count, bytes, size, 16)?, 1)?;
        bus.submit(9, Weak::new(), event.clone())
            .await
            .map_err(|error| error.reason)?;
        let mut blocked = Box::pin(bus.submit(9, Weak::new(), event.clone()));
        assert!(poll!(&mut blocked).is_pending());
        assert!(matches!(
            rejection(&bus, event.clone()).await?.reason,
            NGError::ResourceExhausted(_)
        ));
        drop(blocked);
        let processing = receive(&mut receiver).await?;
        // The first event is still processing, so only cancellation freed this slot.
        bus.submit(9, Weak::new(), event.clone())
            .await
            .map_err(|error| error.reason)?;
        drop(receive(&mut receiver).await?);
        assert!(timeout(Duration::from_millis(10), receiver.recv())
            .await
            .is_err());
        drop(processing);
    }
    Ok(())
}

#[tokio::test]
async fn replacing_the_queue_keeps_one_global_count_and_byte_budget() -> NGResult<()> {
    let event = write_event(NGValue::Boolean(true));
    let size = serde_json::to_vec(&event)?.len();
    for (count, bytes) in [(1, 3 * size), (3, size)] {
        let (bus, mut previous) = fixture(&settings(count, bytes, size, 16)?, 1)?;
        bus.submit(9, Weak::new(), event.clone())
            .await
            .map_err(|error| error.reason)?;
        let metrics = NGMetricsHub::new()?;
        let (sender, mut current) = bounded(&metrics, "bus-rebuilt-queue", 4)?;
        bus.swap_sender(sender);
        assert!(matches!(
            rejection(&bus, event.clone()).await?.reason,
            NGError::ResourceExhausted(_)
        ));
        let processing = receive(&mut previous).await?;
        assert!(matches!(
            rejection(&bus, event.clone()).await?.reason,
            NGError::ResourceExhausted(_)
        ));
        drop(processing);
        bus.submit(9, Weak::new(), event.clone())
            .await
            .map_err(|error| error.reason)?;
        drop(receive(&mut current).await?);
        assert!(timeout(Duration::from_secs(1), previous.recv())
            .await
            .map_err(|_| NGError::Error("old sender remained pinned".into()))?
            .is_none());
    }
    Ok(())
}

#[tokio::test]
async fn closed_receiver_returns_event_ownership_without_leaking_admission() -> NGResult<()> {
    let event = write_event(NGValue::Boolean(true));
    let size = serde_json::to_vec(&event)?.len();
    let (bus, receiver) = fixture(&settings(1, size, size, 16)?, 1)?;
    drop(receiver);
    let rejected = rejection(&bus, event.clone()).await?;
    assert!(matches!(rejected.reason, NGError::InvalidStateError(_)));
    assert!(
        matches!(rejected.event, NorthwardEvent::WritePoint(request) if request.point_id == 17)
    );
    let metrics = NGMetricsHub::new()?;
    let (sender, mut receiver) = bounded(&metrics, "bus-recovered-queue", 1)?;
    bus.swap_sender(sender);
    bus.submit(9, Weak::new(), event)
        .await
        .map_err(|error| error.reason)?;
    drop(receive(&mut receiver).await?);
    Ok(())
}

#[tokio::test]
async fn execution_budget_is_shared_when_the_event_queue_is_rebuilt() -> NGResult<()> {
    let (bus, _) = fixture(&settings(4, 4096, 1024, 16)?, 4)?;
    let running = bus.acquire_execution().await?;
    let metrics = NGMetricsHub::new()?;
    let (sender, _) = bounded(&metrics, "bus-new-execution-queue", 4)?;
    bus.swap_sender(sender);
    assert!(timeout(Duration::from_millis(10), bus.acquire_execution())
        .await
        .is_err());
    drop(running);
    drop(
        timeout(Duration::from_secs(1), bus.acquire_execution())
            .await
            .map_err(|_| NGError::Error("cancelled execution wait leaked capacity".into()))??,
    );
    Ok(())
}

struct TrackedFrame {
    data: Vec<u8>,
    dropped: Arc<AtomicBool>,
}

impl AsRef<[u8]> for TrackedFrame {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl Drop for TrackedFrame {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
    }
}

#[tokio::test]
async fn queued_binary_slice_releases_its_original_large_backing_frame() -> NGResult<()> {
    let dropped = Arc::new(AtomicBool::new(false));
    let frame = Bytes::from_owner(TrackedFrame {
        data: vec![0x4a; 1024 * 1024],
        dropped: Arc::clone(&dropped),
    });
    let slice = frame.slice(400..404);
    let event = write_event(NGValue::Binary(slice));
    let size = serde_json::to_vec(&event)?.len();
    let (bus, mut receiver) = fixture(&settings(1, size, size, 16)?, 1)?;
    drop(frame);
    assert!(!dropped.load(Ordering::Acquire));
    bus.submit(9, Weak::new(), event)
        .await
        .map_err(|error| error.reason)?;
    assert!(
        dropped.load(Ordering::Acquire),
        "queued slice retained the oversized backing allocation"
    );
    let envelope = receive(&mut receiver).await?;
    assert!(
        matches!(envelope.event, NorthwardEvent::WritePoint(WritePoint {
        value: NGValue::Binary(ref value), ..
    }) if value.as_ref() == [0x4a; 4])
    );
    Ok(())
}

#[tokio::test]
async fn invalid_encoded_size_and_json_depth_never_consume_admission() -> NGResult<()> {
    let (bus, mut receiver) = fixture(&settings(1, 512, 512, 2)?, 1)?;
    let too_large = write_event(NGValue::String(Arc::from("x".repeat(512))));
    assert!(matches!(
        rejection(&bus, too_large).await?.reason,
        NGError::ConfigurationError(_)
    ));
    let too_deep = NorthwardEvent::CommandReceived(Command::new(
        "deep-request".into(),
        Some("deep-intent".into()),
        "operate".into(),
        TargetType::SubDevice,
        17,
        "device".into(),
        serde_json::json!({"branch": [true]}),
    ));
    assert!(matches!(
        rejection(&bus, too_deep).await?.reason,
        NGError::ConfigurationError(_)
    ));
    let too_many_nodes = NorthwardEvent::CommandReceived(Command::new(
        "wide-request".into(),
        Some("wide-intent".into()),
        "operate".into(),
        TargetType::SubDevice,
        17,
        "device".into(),
        serde_json::Value::Array(vec![serde_json::Value::Null; 513]),
    ));
    assert!(matches!(
        rejection(&bus, too_many_nodes).await?.reason,
        NGError::ConfigurationError(reason) if reason.contains("node budget")
    ));
    bus.submit(9, Weak::new(), write_event(NGValue::Boolean(true)))
        .await
        .map_err(|error| error.reason)?;
    drop(receive(&mut receiver).await?);
    Ok(())
}
