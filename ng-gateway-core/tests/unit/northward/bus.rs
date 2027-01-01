use super::{processor::QueueCutover, NorthwardEventEnvelope, NorthwardEventSubmission};
use crate::{
    auth::tests::Fixture as AuthFixture, northward::bus::NorthwardEventsBus,
    request_input_fixture::revocable_input_on,
};
use bytes::Bytes;
use chrono::Utc;
use futures::poll;
use ng_gateway_common::{
    metrics::{
        channel::{bounded, InstrumentedReceiver},
        NGMetricsHub,
    },
    settings::resource_quotas::configuration,
};
use ng_gateway_domain::{
    authentication::{AuthenticationAuthority, Permission},
    domain::resource_quota::{
        northward_queue::{NorthwardEventQueueLimit, NorthwardEventQueueQuotaPatch},
        QuotaAmount, QuotaPolicyWitness,
    },
    error::{NGError, NGResult},
    ports::runtime_quotas::{QuotaApplyContext, QuotaPublicationGrant},
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    settings::{Northward, NorthwardEventQuotaLimits, Settings},
};
use ng_gateway_models::{
    broker::IngressReceipt,
    value::{binary::BinaryValue, NGValue},
};
use ng_gateway_native::{budget::HostBudgetProvider, ingress::NorthwardIngressProvider};
use ng_gateway_runtime::admission::{native::NativeJoinScope, ByteBudget};
use ng_gateway_sdk::{
    admission::{ByteBudget as AdmissionByteBudget, ByteLease, DataLease},
    allocation::Shared,
    error::NorthwardError,
    ffi::ingress::NativeNorthwardIngress,
    northward::{
        event_ingress::NorthwardEventSender,
        model::{Command, WritePoint},
        types::TargetType,
        NorthwardEvent, NorthwardIngress,
    },
};
use serde_json::Value;
use std::{
    error::Error,
    fs,
    num::NonZeroU64,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Weak,
    },
    time::{Duration, Instant as TimeInstant},
};
use tempfile::tempdir;
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot::error::TryRecvError, Notify},
    time::{self, timeout, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn write_event(value: NGValue) -> NorthwardEvent {
    NorthwardEvent::WritePoint(WritePoint {
        received_at: TimeInstant::now(),
        request_id: "write-request".into(),
        idempotency_key: "write-intent".parse().expect("fixture key"),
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

#[tokio::test]
async fn queuing_control_does_not_complete_its_durable_receipt() -> NGResult<()> {
    let (bus, mut events) = fixture(&settings(2, 4096, 1024, 16)?, 1)?;
    let (ingress, receipt) = NorthwardIngress::open(write_event(NGValue::Boolean(true)).into());
    let mut receipt = receipt.ok_or_else(|| NGError::Error("missing control waiter".into()))?;
    bus.submit(9, Weak::new(), &mut ingress.into()).await?;
    assert!(matches!(receipt.try_recv(), Err(TryRecvError::Empty)));
    let event = receive(&mut events).await?;
    assert!(event.control_receipt.is_some());
    drop(event);
    assert!(receipt.await.is_err());
    Ok(())
}

#[tokio::test]
async fn native_queue_retains_control_time_and_requires_its_receipt() -> Result<(), Box<dyn Error>>
{
    let settings = settings(2, 4096, 1024, 16)?;
    let (bus, mut events) = fixture(&settings, 1)?;
    let original = ByteBudget::try_new(128 * 1024)?;
    let (sender, mut app_queue) = mpsc::channel(1);
    let provider = NorthwardIngressProvider::new(
        &original,
        Handle::current(),
        NonZeroU64::MIN,
        sender,
        Arc::new(move || settings.event_max_bytes()),
    )?;
    // SAFETY: The actual host provider remains installed while the SDK retains its table.
    let sdk = HostBudgetProvider::retained_sdk(&original)?;
    // SAFETY: The test provider retains the event bus and its context during adapter creation.
    let ingress = unsafe { NativeNorthwardIngress::from_abi(provider.callbacks(), &sdk) }?;
    let ingress = NorthwardEventSender::Native(Shared::try_new(&sdk, || ingress)?);
    let event = write_event(NGValue::UInt64(u64::MAX));
    let NorthwardEvent::WritePoint(source) = &event else {
        return Err("fixture write event is missing".into());
    };
    let received = source.received_at;
    let mut pending = Box::pin(ingress.forward(event.into()));
    assert!(poll!(pending.as_mut()).is_pending());
    let delivered = timeout(Duration::from_secs(2), app_queue.recv())
        .await?
        .ok_or("the original app never received its native event")?;
    let mut submission = NorthwardEventSubmission::from(delivered);
    bus.submit(9, Weak::new(), &mut submission).await?;
    assert!(poll!(pending.as_mut()).is_pending());
    let record = receive(&mut events).await?;
    let Ok(NorthwardEvent::WritePoint(decoded)) = &record.input.event else {
        return Err("the actual bus delivered a different event owner".into());
    };
    assert!(decoded.received_at <= received);
    assert_eq!(decoded.timeout_ms, Some(1000));
    assert_eq!(decoded.value, NGValue::UInt64(u64::MAX));
    assert_eq!(decoded.idempotency_key.as_ref(), "write-intent");
    let transport = record
        .admission
        .transport
        .as_ref()
        .ok_or("lost native receiving domain")?;
    assert_eq!(
        transport.wire_bytes,
        serde_json::to_vec(&record.input)?.len()
    );
    assert!(transport.receiving.bytes() > transport.wire_bytes);
    // Provider and plugin have different retained SDK callback contexts.
    // Measure the shared host quota directly across the final alias instead.
    assert!(!transport.receiving.is_admitted_by(&sdk));
    let alias = transport.receiving.clone();
    let graph = alias.bytes();
    assert!(record.control_receipt.is_some());
    // Drop the original registration opportunity. Queue acceptance cannot mint a durable ID.
    drop(record);
    assert_eq!(
        timeout(Duration::from_secs(2), pending).await??,
        IngressReceipt::Unknown
    );
    let with_alias = original.used_bytes();
    assert!(with_alias >= graph);
    drop(alias);
    assert!(original.used_bytes() <= with_alias - graph);
    provider.close();
    assert!(matches!(
        ingress
            .forward(write_event(NGValue::Boolean(true)).into())
            .await,
        Err(NorthwardError::NotConnected)
    ));
    assert!(app_queue.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn native_reservation_owns_the_real_app_slot() -> Result<(), Box<dyn Error>> {
    let settings = settings(2, 4096, 1024, 16)?;
    let original = ByteBudget::try_new(128 * 1024)?;
    let (sender, mut receiver) = mpsc::channel(1);
    let provider = NorthwardIngressProvider::new(
        &original,
        Handle::current(),
        NonZeroU64::MIN,
        sender.clone(),
        Arc::new(move || settings.event_max_bytes()),
    )?;
    // SAFETY: The installed original queue remains retained through the native reservation.
    let sdk = HostBudgetProvider::retained_sdk(&original)?;
    // SAFETY: The ingress provider outlives the synchronous callback retention.
    let native = unsafe { NativeNorthwardIngress::from_abi(provider.callbacks(), &sdk) }?;
    let native = NorthwardEventSender::Native(Shared::try_new(&sdk, || native)?);
    sender.try_send(write_event(NGValue::Boolean(false)).into())?;
    assert_eq!(sender.capacity(), 0);
    let mut cancelled = Box::pin(native.reserve_write());
    assert!(poll!(cancelled.as_mut()).is_pending());
    drop(cancelled);
    drop(
        receiver
            .recv()
            .await
            .ok_or("missing occupied original slot")?,
    );
    drop(timeout(Duration::from_secs(2), sender.reserve()).await??);
    assert_eq!(sender.capacity(), 1);
    assert!(receiver.try_recv().is_err());

    let unused = timeout(Duration::from_secs(2), native.reserve_write()).await??;
    assert_eq!(sender.capacity(), 0);
    assert!(receiver.try_recv().is_err());
    drop(unused);
    assert_eq!(sender.capacity(), 1);

    let reserved = timeout(Duration::from_secs(2), native.reserve_write()).await??;
    let event = write_event(NGValue::UInt64(u64::MAX));
    let NorthwardEvent::WritePoint(issued) = event else {
        return Err("fixture native write is missing".into());
    };
    let original_time = issued.received_at;
    reserved.submit(issued)?;
    let (event, receipt, transport) = receiver.try_recv()?.into_parts();
    let Ok(NorthwardEvent::WritePoint(received)) = event.event else {
        return Err("the original app queue received the wrong event".into());
    };
    assert!(received.received_at <= original_time);
    assert_eq!(received.value, NGValue::UInt64(u64::MAX));
    assert!(receipt.is_none());
    assert!(transport.is_some());
    assert_eq!(sender.capacity(), 1);

    let expired = timeout(Duration::from_secs(2), native.reserve_write()).await??;
    let NorthwardEvent::WritePoint(mut request) = write_event(NGValue::Boolean(true)) else {
        return Err("fixture deadline lacks a native write".into());
    };
    request.timeout_ms = Some(1);
    time::sleep(Duration::from_millis(10)).await;
    assert!(matches!(
        expired.submit(request),
        Err(NorthwardError::Timeout { timeout_ms: 1, .. })
    ));
    assert_eq!(sender.capacity(), 1);
    assert!(receiver.try_recv().is_err());

    let retired = timeout(Duration::from_secs(2), native.reserve_write()).await??;
    provider.close();
    let NorthwardEvent::WritePoint(request) = write_event(NGValue::Boolean(true)) else {
        return Err("missing WritePoint".into());
    };
    assert!(matches!(
        retired.submit(request),
        Err(NorthwardError::NotConnected)
    ));
    assert_eq!(sender.capacity(), 1);
    assert!(matches!(
        native.reserve_write().await,
        Err(NorthwardError::NotConnected)
    ));
    assert!(receiver.try_recv().is_err());
    Ok(())
}

struct Rejection {
    event: NorthwardEvent,
    reason: NGError,
}

async fn rejection(bus: &NorthwardEventsBus, event: NorthwardEvent) -> NGResult<Rejection> {
    let mut submission = NorthwardEventSubmission::from(NorthwardIngress::from(event));
    let reason = bus
        .submit(9, Weak::new(), &mut submission)
        .await
        .err()
        .ok_or_else(|| NGError::Error("event unexpectedly bypassed its resource limit".into()))?;
    Ok(Rejection {
        event: submission
            .into_rejected()?
            .0
            .ok_or(NGError::DataAdmission)?,
        reason,
    })
}

#[tokio::test]
async fn count_budget_includes_dequeued_events_until_processing_finishes() -> NGResult<()> {
    let event = write_event(NGValue::Boolean(true));
    let size = serde_json::to_vec(&event)?.len();
    let (bus, mut receiver) = fixture(&settings(2, 8 * size, size, 16)?, 4)?;
    for _ in 0..2 {
        bus.submit(
            9,
            Weak::new(),
            &mut NorthwardEventSubmission::from(NorthwardIngress::from(event.clone())),
        )
        .await?;
    }
    let processing = receive(&mut receiver).await?;
    assert!(matches!(
        rejection(&bus, event.clone()).await?.reason,
        NGError::ResourceExhausted(_)
    ));
    drop(processing);
    bus.submit(
        9,
        Weak::new(),
        &mut NorthwardEventSubmission::from(NorthwardIngress::from(event)),
    )
    .await?;
    drop(receive(&mut receiver).await?);
    drop(receive(&mut receiver).await?);
    Ok(())
}

#[tokio::test]
async fn byte_rejections_do_not_leak_count_and_payload_budget_survives_dequeue() -> NGResult<()> {
    let event = write_event(NGValue::String(Arc::from("large-value".repeat(32))));
    let size = serde_json::to_vec(&event)?.len();
    let (bus, mut receiver) = fixture(&settings(4, 2 * size - 1, size, 16)?, 4)?;
    bus.submit(
        9,
        Weak::new(),
        &mut NorthwardEventSubmission::from(NorthwardIngress::from(event.clone())),
    )
    .await?;
    let processing = receive(&mut receiver).await?;
    for _ in 0..8 {
        assert!(matches!(
            rejection(&bus, event.clone()).await?.reason,
            NGError::ResourceExhausted(_)
        ));
    }
    drop(processing);
    bus.submit(
        9,
        Weak::new(),
        &mut NorthwardEventSubmission::from(NorthwardIngress::from(event)),
    )
    .await?;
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
        bus.submit(
            9,
            Weak::new(),
            &mut NorthwardEventSubmission::from(NorthwardIngress::from(event.clone())),
        )
        .await?;
        let mut submission = NorthwardEventSubmission::from(NorthwardIngress::from(event.clone()));
        let mut blocked = Box::pin(bus.submit(9, Weak::new(), &mut submission));
        assert!(poll!(&mut blocked).is_pending());
        assert!(matches!(
            rejection(&bus, event.clone()).await?.reason,
            NGError::ResourceExhausted(_)
        ));
        drop(blocked);
        let processing = receive(&mut receiver).await?;
        // The first event is still processing, so only cancellation freed this slot.
        bus.submit(
            9,
            Weak::new(),
            &mut NorthwardEventSubmission::from(NorthwardIngress::from(event.clone())),
        )
        .await?;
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
        bus.submit(
            9,
            Weak::new(),
            &mut NorthwardEventSubmission::from(NorthwardIngress::from(event.clone())),
        )
        .await?;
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
        bus.submit(
            9,
            Weak::new(),
            &mut NorthwardEventSubmission::from(NorthwardIngress::from(event.clone())),
        )
        .await?;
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
    bus.submit(
        9,
        Weak::new(),
        &mut NorthwardEventSubmission::from(NorthwardIngress::from(event)),
    )
    .await?;
    drop(receive(&mut receiver).await?);
    Ok(())
}

#[tokio::test]
async fn execution_budget_is_shared_when_the_event_queue_is_rebuilt() -> NGResult<()> {
    let (bus, _) = fixture(&settings(4, 4096, 1024, 16)?, 4)?;
    let running = bus.acquire_execution().await;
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
            .map_err(|_| NGError::Error("cancelled execution wait leaked capacity".into()))?,
    );
    Ok(())
}

#[tokio::test]
async fn policy_changes_preserve_in_progress_events_across_senders_until_their_owners_exit(
) -> NGResult<()> {
    let event = write_event(NGValue::Boolean(true));
    let size = serde_json::to_vec(&event)?.len();
    let startup = settings(3, 3 * size, size, 16)?;
    let (bus, mut previous) = fixture(&startup, 4)?;
    let startup_sample = bus.quota_snapshot();
    let mut limits = NorthwardEventQuotaLimits::from(&startup);
    let owner = startup_sample.owner_id;
    limits.max_in_flight = 2;
    let revision = bus.publish_quota(owner, startup_sample.policy_revision.0, limits)?;
    let mut first_submission =
        NorthwardEventSubmission::from(NorthwardIngress::from(event.clone()));
    bus.submit(9, Weak::new(), &mut first_submission).await?;
    let first = receive(&mut previous).await?;
    let first_slot = bus.acquire_execution().await;

    let metrics = NGMetricsHub::new()?;
    let (sender, mut current) = bounded(&metrics, "bus-quota-next-generation", 4)?;
    bus.swap_sender(sender);
    let mut second_submission =
        NorthwardEventSubmission::from(NorthwardIngress::from(event.clone()));
    bus.submit(9, Weak::new(), &mut second_submission).await?;
    let second = receive(&mut current).await?;
    let second_slot = bus.acquire_execution().await;

    limits.max_pending = 1;
    limits.max_in_flight = 1;
    limits.max_bytes = size;
    let next = bus.publish_quota(owner, revision, limits)?;
    assert_eq!(bus.publish_quota(owner, next, limits)?, next);
    assert!(matches!(
        bus.publish_quota(owner, revision, limits),
        Err(NGError::ConfigurationConflict(_))
    ));
    assert!(matches!(
        bus.publish_quota(Uuid::new_v4(), next, limits),
        Err(NGError::ConfigurationConflict(_))
    ));
    let sample = bus.quota_snapshot();
    assert!(sample.draining);
    assert_eq!(sample.policy_revision, QuotaAmount(next));
    assert_eq!(sample.pending.used, 2usize.into());
    assert_eq!(sample.bytes.used, (2 * size).into());
    assert_eq!(sample.execution.used, 2usize.into());
    assert_eq!(sample.bytes.available, 0usize.into());
    assert!(matches!(
        rejection(&bus, event.clone()).await?.reason,
        NGError::ResourceExhausted(_)
    ));
    assert_eq!(bus.quota_snapshot().refused_pending, QuotaAmount(1));

    let waiting = bus.acquire_execution();
    tokio::pin!(waiting);
    assert!(poll!(&mut waiting).is_pending());
    drop(first);
    drop(first_slot);
    assert!(!bus.quota_snapshot().draining);
    assert!(poll!(&mut waiting).is_pending());
    drop(second);
    drop(second_slot);
    let granted = timeout(Duration::from_secs(1), &mut waiting)
        .await
        .map_err(|_| NGError::Error("original event execution domain did not recover".into()))?;

    limits.max_pending = 2;
    limits.max_bytes = 2 * size;
    limits.max_in_flight = 2;
    bus.publish_quota(owner, next, limits)?;
    let new_slot = timeout(Duration::from_secs(1), bus.acquire_execution())
        .await
        .map_err(|_| NGError::Error("increased execution budget did not take effect".into()))?;
    let mut recovered = NorthwardEventSubmission::from(NorthwardIngress::from(event));
    bus.submit(9, Weak::new(), &mut recovered).await?;
    drop(receive(&mut current).await?);
    drop(new_slot);
    drop(granted);
    let sample = bus.quota_snapshot();
    assert_eq!(sample.pending.used, 0usize.into());
    assert_eq!(sample.bytes.used, 0usize.into());
    assert_eq!(sample.execution.used, 0usize.into());
    assert_eq!(sample.bytes.peak, (2 * size).into());
    assert_eq!(sample.execution.peak, 2usize.into());
    Ok(())
}

#[tokio::test]
async fn next_event_validation_reports_real_encoding_refusal_and_retains_older_work() -> NGResult<()>
{
    let event = write_event(NGValue::String(Arc::from("wide".repeat(32))));
    let size = serde_json::to_vec(&event)?.len();
    let startup = settings(2, 2 * size, size, 16)?;
    let (bus, mut events) = fixture(&startup, 2)?;
    let initial = bus.quota_snapshot();
    let mut limits = NorthwardEventQuotaLimits::from(&startup);
    let mut original = NorthwardEventSubmission::from(NorthwardIngress::from(event.clone()));
    bus.submit(9, Weak::new(), &mut original).await?;
    limits.max_event_bytes = size - 1;
    bus.publish_quota(initial.owner_id, initial.policy_revision.0, limits)?;

    let rejected = rejection(&bus, event).await?;
    assert!(matches!(rejected.reason, NGError::ConfigurationError(_)));
    assert!(matches!(rejected.event, NorthwardEvent::WritePoint(value) if value.point_id == 17));
    let sample = bus.quota_snapshot();
    assert_eq!(sample.refused_encoding, QuotaAmount(1));
    assert_eq!(sample.pending.used, 1usize.into());
    assert_eq!(sample.bytes.used, size.into());
    drop(receive(&mut events).await?);
    assert_eq!(bus.quota_snapshot().bytes.used, 0usize.into());
    Ok(())
}

#[tokio::test]
async fn retiring_old_queue_joins_its_real_active_handler() -> NGResult<()> {
    let (bus, previous) = fixture(&settings(2, 4096, 1024, 16)?, 2)?;
    let bus = Arc::new(bus);
    let handler_bus = Arc::clone(&bus);
    let invoked = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let completed = Arc::new(AtomicBool::new(false));
    let handler_invoked = Arc::clone(&invoked);
    let handler_release = Arc::clone(&release);
    let handler_completed = Arc::clone(&completed);
    let mut processor = tokio::spawn(async move {
        handler_bus
            .process(previous, CancellationToken::new(), move |envelope| {
                let invoked = Arc::clone(&handler_invoked);
                let release = Arc::clone(&handler_release);
                let completed = Arc::clone(&handler_completed);
                async move {
                    invoked.notify_one();
                    release.notified().await;
                    drop(envelope);
                    completed.store(true, Ordering::Release);
                }
            })
            .await;
    });
    let mut submission =
        NorthwardEventSubmission::from(NorthwardIngress::from(write_event(NGValue::Boolean(true))));
    bus.submit(9, Weak::new(), &mut submission).await?;
    timeout(Duration::from_secs(1), invoked.notified())
        .await
        .map_err(|_| NGError::Error("original processor did not start the handler".into()))?;

    let metrics = NGMetricsHub::new()?;
    let (next, _current) = bounded(&metrics, "event-processor-replacement", 1)?;
    bus.swap_sender(next);
    assert!(timeout(Duration::from_millis(50), &mut processor)
        .await
        .is_err());
    let sample = bus.quota_snapshot();
    assert_eq!(sample.pending.used, QuotaAmount(1));
    assert_eq!(sample.execution.used, QuotaAmount(1));

    release.notify_one();
    timeout(Duration::from_secs(1), processor)
        .await
        .map_err(|_| NGError::Error("drained event processor did not retire".into()))??;
    assert!(completed.load(Ordering::Acquire));
    let sample = bus.quota_snapshot();
    assert_eq!(sample.pending.used, QuotaAmount(0));
    assert_eq!(sample.execution.used, QuotaAmount(0));
    Ok(())
}

#[tokio::test]
async fn physical_resize_reopens_original_queue_on_expiry_then_joins_and_replaces_it(
) -> Result<(), Box<dyn Error>> {
    let (bus, receiver) = fixture(&settings(3, 4096, 1024, 16)?, 2)?;
    let bus = Arc::new(bus);
    let previous = bus.sender.load_full();
    let process = Arc::clone(&bus);
    let stop = CancellationToken::new();
    let process_stop = stop.clone();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let completion = Arc::new(Notify::new());
    let handler_entered = Arc::clone(&entered);
    let handler_release = Arc::clone(&release);
    let handler_complete = Arc::clone(&completion);
    let task = tokio::spawn(async move {
        process
            .process(receiver, process_stop, move |envelope| {
                let entered = Arc::clone(&handler_entered);
                let release = Arc::clone(&handler_release);
                let completed = Arc::clone(&handler_complete);
                async move {
                    entered.notify_one();
                    release.notified().await;
                    drop(envelope);
                    completed.notify_one();
                }
            })
            .await;
    });
    let timed_out =
        |_| NGError::Error("Physical queue fixture did not reach the expected stage".into());
    let event = write_event(NGValue::Boolean(true));
    let mut first = NorthwardEventSubmission::from(NorthwardIngress::from(event.clone()));
    bus.submit(9, Weak::new(), &mut first).await?;
    timeout(Duration::from_secs(1), entered.notified())
        .await
        .map_err(timed_out)?;
    let metrics = Arc::new(NGMetricsHub::new()?);
    let original = ByteBudget::try_new(20 * 1024 * 1024)?;
    let native = NativeJoinScope::new(&Handle::current(), &original, 1)?;
    let installation = tempdir()?;
    let path = installation.path().join("gateway.toml");
    let configuration_text = "[general.northward]\nqueue_capacity = 1\n";
    fs::write(&path, configuration_text)?;
    let source = Settings::new(path.to_string_lossy().into_owned())?;
    let source_hash = configuration::<NorthwardEventQueueQuotaPatch>(&source)?
        .source_hash
        .ok_or("missing queue configuration digest")?;
    let authentication = AuthFixture::new().await?;
    let principal = authentication.ready().await?;
    let authority = &authentication.service;
    let permission = Permission::Any(vec![
        Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
        Permission::Scope("resource-quota:configure".into()),
    ]);
    let decision = authority
        .authorize(
            principal.user_id,
            principal.credential_generation,
            &permission,
        )
        .await?;
    assert!(decision.allowed);
    let grant = QuotaPublicationGrant::new(
        authority.session_lease(&principal).await?,
        authority.policy_events(),
        decision.policy_revision,
    );
    let cutover = || {
        let (request, withdrawal) = revocable_input_on(&native, || ())?;
        Ok::<_, NGError>((
            QueueCutover {
                context: QuotaApplyContext {
                    request,
                    grant: grant.clone(),
                    confirmed_source_hash: source_hash.clone(),
                },
                settings: source.clone(),
            },
            withdrawal,
        ))
    };
    let initial = bus.queue_quota_snapshot();
    let expected = QuotaPolicyWitness {
        owner_id: initial.owner_id,
        policy_revision: initial.policy_revision,
    };
    let limit = NorthwardEventQueueLimit(1);
    let (request, _) = cutover()?;
    let mut expired = Box::pin(bus.replace_queue(
        Arc::clone(&metrics),
        limit,
        expected,
        request,
        Instant::now() + Duration::from_millis(100),
    ));
    assert!(poll!(&mut expired).is_pending());
    assert!(!bus.quota_snapshot().accepting);
    assert!(matches!(
        rejection(&bus, event.clone()).await?.reason,
        NGError::ResourceExhausted(_)
    ));
    assert_eq!(bus.quota_snapshot().refused_queue_drain, QuotaAmount(1));
    assert!(matches!(expired.await, Err(NGError::InvalidStateError(_))));
    assert!(bus.quota_snapshot().accepting);
    assert!(!previous.is_closed());
    assert_eq!(bus.quota_snapshot().execution.used, QuotaAmount(1));

    let (request, _) = cutover()?;
    let mut cancelled = Box::pin(bus.replace_queue(
        Arc::clone(&metrics),
        limit,
        expected,
        request,
        Instant::now() + Duration::from_secs(1),
    ));
    assert!(poll!(&mut cancelled).is_pending());
    drop(cancelled);
    assert!(bus.quota_snapshot().accepting);
    assert!(!previous.is_closed());

    let (request, withdrawal) = cutover()?;
    let mut withdrawn = Box::pin(bus.replace_queue(
        Arc::clone(&metrics),
        limit,
        expected,
        request,
        Instant::now() + Duration::from_secs(1),
    ));
    assert!(poll!(&mut withdrawn).is_pending());
    withdrawal.cancel();
    release.notify_one();
    assert!(withdrawn.await.is_err());
    drop(withdrawal);
    assert!(bus.queue_quota_snapshot().accepting);
    assert_eq!(
        bus.queue_quota_snapshot().policy_revision,
        expected.policy_revision
    );
    assert!(!previous.is_closed());
    timeout(Duration::from_secs(1), completion.notified())
        .await
        .map_err(timed_out)?;

    fs::write(&path, "[general.northward]\nqueue_capacity = 2\n")?;
    let (request, _) = cutover()?;
    assert!(matches!(
        bus.replace_queue(
            Arc::clone(&metrics),
            limit,
            expected,
            request,
            Instant::now() + Duration::from_secs(1),
        )
        .await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert!(bus.queue_quota_snapshot().accepting);
    assert!(!previous.is_closed());
    fs::write(&path, configuration_text)?;

    let mut towards_cutover = NorthwardEventSubmission::from(NorthwardIngress::from(event.clone()));
    bus.submit(9, Weak::new(), &mut towards_cutover).await?;
    timeout(Duration::from_secs(1), entered.notified())
        .await
        .map_err(timed_out)?;
    let (request, _) = cutover()?;
    let mut replacement = Box::pin(bus.replace_queue(
        Arc::clone(&metrics),
        limit,
        expected,
        request,
        Instant::now() + Duration::from_secs(1),
    ));
    assert!(poll!(&mut replacement).is_pending());
    release.notify_one();
    let revision = replacement.await?;
    assert!(previous.is_closed());
    let live = bus.queue_quota_snapshot();
    assert_eq!(live.limit, QuotaAmount(1));
    assert_eq!(live.policy_revision, QuotaAmount(revision));
    assert_ne!(live.policy_revision, initial.policy_revision);
    assert_eq!(live.owner_id, initial.owner_id);
    assert!(bus.quota_snapshot().accepting);
    assert_eq!(bus.quota_snapshot().pending.used, QuotaAmount(0));
    timeout(Duration::from_secs(1), completion.notified())
        .await
        .map_err(timed_out)?;
    let (request, _) = cutover()?;
    assert!(matches!(
        bus.replace_queue(
            metrics,
            NorthwardEventQueueLimit(2),
            expected,
            request,
            Instant::now() + Duration::from_secs(1)
        )
        .await,
        Err(NGError::ConfigurationConflict(_))
    ));

    let mut after = NorthwardEventSubmission::from(NorthwardIngress::from(event));
    bus.submit(9, Weak::new(), &mut after).await?;
    timeout(Duration::from_secs(1), entered.notified())
        .await
        .map_err(timed_out)?;
    release.notify_one();
    timeout(Duration::from_secs(1), completion.notified())
        .await
        .map_err(timed_out)?;
    stop.cancel();
    timeout(Duration::from_secs(1), task)
        .await
        .map_err(timed_out)??;
    assert_eq!(bus.quota_snapshot().execution.used, QuotaAmount(0));
    native.shutdown().await?;
    drop(native);
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    authentication.close_database().await?;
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

/// Quota refusal leaves the source's exact original payload available for rejection.
#[tokio::test]
async fn refused_submission_retains_original_backing_until_the_source_retires() -> NGResult<()> {
    let (bus, mut receiver) = fixture(&settings(1, 4096, 1024, 16)?, 1)?;
    bus.submit(
        9,
        Weak::new(),
        &mut NorthwardEventSubmission::from(NorthwardIngress::from(write_event(NGValue::Boolean(
            true,
        )))),
    )
    .await?;
    let dropped = Arc::new(AtomicBool::new(false));
    let frame = Bytes::from_owner(TrackedFrame {
        data: vec![0x4a; 1024 * 1024],
        dropped: Arc::clone(&dropped),
    });
    let slice = frame.slice(400..404);
    let canonical: BinaryValue = slice.as_ref().into();
    let original = canonical.as_ptr();
    assert!(!dropped.load(Ordering::Acquire));
    drop(slice);
    drop(frame);
    assert!(dropped.load(Ordering::Acquire));
    let mut submission = NorthwardEventSubmission::from(NorthwardIngress::from(write_event(
        NGValue::Binary(canonical),
    )));
    assert!(matches!(
        bus.submit(9, Weak::new(), &mut submission).await,
        Err(NGError::ResourceExhausted(_))
    ));
    assert!(dropped.load(Ordering::Acquire));
    let (event, _receiving) = submission.into_rejected()?;
    let event = event.ok_or(NGError::DataAdmission)?;
    assert!(matches!(
        &event,
        NorthwardEvent::WritePoint(WritePoint { point_id: 17, value: NGValue::Binary(bytes), .. })
            if bytes.as_ptr() == original && bytes.as_ref() == [0x4a; 4]
    ));
    drop(event);
    assert!(dropped.load(Ordering::Acquire));
    drop(receive(&mut receiver).await?);
    Ok(())
}

/// An admitted but blocked send retires oversized backing before cancellation.
#[tokio::test]
async fn cancelled_blocked_submission_retires_backing_and_recovers_admission() -> NGResult<()> {
    let (bus, mut receiver) = fixture(&settings(2, 4096, 1024, 16)?, 1)?;
    bus.submit(
        9,
        Weak::new(),
        &mut NorthwardEventSubmission::from(NorthwardIngress::from(write_event(NGValue::Boolean(
            true,
        )))),
    )
    .await?;
    let dropped = Arc::new(AtomicBool::new(false));
    let frame = Bytes::from_owner(TrackedFrame {
        data: vec![0x4a; 1024 * 1024],
        dropped: Arc::clone(&dropped),
    });
    let mut submission = NorthwardEventSubmission::from(NorthwardIngress::from(write_event(
        NGValue::Binary(BinaryValue::from(&frame[400..404])),
    )));
    assert!(!dropped.load(Ordering::Acquire));
    drop(frame);
    assert!(dropped.load(Ordering::Acquire));
    let mut blocked = Box::pin(bus.submit(9, Weak::new(), &mut submission));
    assert!(poll!(&mut blocked).is_pending());
    assert!(dropped.load(Ordering::Acquire));
    assert!(matches!(
        rejection(&bus, write_event(NGValue::Boolean(false)))
            .await?
            .reason,
        NGError::ResourceExhausted(_)
    ));
    drop(blocked);
    assert!(matches!(
        submission.into_rejected(),
        Err(NGError::InvalidStateError(_))
    ));
    let processing = receive(&mut receiver).await?;
    bus.submit(
        9,
        Weak::new(),
        &mut NorthwardEventSubmission::from(NorthwardIngress::from(write_event(NGValue::Boolean(
            false,
        )))),
    )
    .await?;
    drop(receive(&mut receiver).await?);
    drop(processing);
    Ok(())
}

#[tokio::test]
async fn queued_binary_slice_releases_its_original_large_backing_frame() -> NGResult<()> {
    let dropped = Arc::new(AtomicBool::new(false));
    let frame = Bytes::from_owner(TrackedFrame {
        data: vec![0x4a; 1024 * 1024],
        dropped: Arc::clone(&dropped),
    });
    let slice = frame.slice(400..404);
    let event = write_event(NGValue::Binary(slice.as_ref().into()));
    assert!(!dropped.load(Ordering::Acquire));
    drop(slice);
    let size = serde_json::to_vec(&event)?.len();
    let (bus, mut receiver) = fixture(&settings(1, size, size, 16)?, 1)?;
    drop(frame);
    assert!(dropped.load(Ordering::Acquire));
    bus.submit(
        9,
        Weak::new(),
        &mut NorthwardEventSubmission::from(NorthwardIngress::from(event)),
    )
    .await?;
    assert!(
        dropped.load(Ordering::Acquire),
        "queued slice retained the oversized backing allocation"
    );
    let envelope = receive(&mut receiver).await?;
    assert!(
        matches!(envelope.input.event.ok().ok_or(NGError::DataAdmission)?, NorthwardEvent::WritePoint(WritePoint {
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
        Some("deep-intent".parse().expect("fixture business key")),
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
        Some("wide-intent".parse().expect("fixture business key")),
        "operate".into(),
        TargetType::SubDevice,
        17,
        "device".into(),
        Value::Array(vec![Value::Null; 513]),
    ));
    assert!(matches!(
        rejection(&bus, too_many_nodes).await?.reason,
        NGError::ConfigurationError(reason) if reason.contains("node budget")
    ));
    bus.submit(
        9,
        Weak::new(),
        &mut NorthwardEventSubmission::from(NorthwardIngress::from(write_event(NGValue::Boolean(
            true,
        )))),
    )
    .await?;
    drop(receive(&mut receiver).await?);
    Ok(())
}

/// Command admission moves original decoded data and its local receipt through the actual bus.
#[tokio::test]
async fn admitted_command_moves_original_backing_and_receiving_through_queue() -> NGResult<()> {
    let original = AdmissionByteBudget::try_new(16 * 1024).map_err(|_| NGError::DataAdmission)?;
    let baseline = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })
    .map_err(|_| NGError::DataAdmission)?;
    receiving.grow(2048).map_err(|_| NGError::DataAdmission)?;
    let mut command = Command::new(
        "original-command".into(),
        Some(
            "original-business-key"
                .parse()
                .expect("fixture business key"),
        ),
        "operation".into(),
        TargetType::SubDevice,
        17,
        "device".into(),
        serde_json::json!({"retained":"original-parameter"}),
    );
    command.receiving = Some(receiving);
    let correlation = command.correlation_id.as_ptr();
    let parameter = command
        .params
        .as_ref()
        .and_then(|value| value["retained"].as_str())
        .ok_or(NGError::DataAdmission)?
        .as_ptr();
    let held = original.used_bytes();
    let (bus, mut receiver) = fixture(&settings(1, 4096, 1024, 16)?, 1)?;
    let mut submission = NorthwardEventSubmission::from(NorthwardIngress::from(
        NorthwardEvent::CommandReceived(command),
    ));
    bus.submit(9, Weak::new(), &mut submission).await?;
    assert!(matches!(
        submission.into_rejected(),
        Err(NGError::InvalidStateError(_))
    ));
    let envelope = receive(&mut receiver).await?;
    match envelope
        .input
        .event
        .as_ref()
        .map_err(|_| NGError::DataAdmission)?
    {
        NorthwardEvent::CommandReceived(command) => {
            assert_eq!(command.correlation_id.as_ptr(), correlation);
            assert_eq!(
                command
                    .params
                    .as_ref()
                    .and_then(|value| value["retained"].as_str())
                    .ok_or(NGError::DataAdmission)?
                    .as_ptr(),
                parameter
            );
            assert!(command
                .receiving
                .as_ref()
                .is_some_and(|owner| owner.is_admitted_by(&original)));
        }
        _ => return Err(NGError::DataAdmission),
    }
    assert_eq!(original.used_bytes(), held);
    drop(envelope);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
