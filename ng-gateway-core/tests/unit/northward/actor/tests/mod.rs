//! Northward actor delivery and lifecycle regressions.

use super::*;
use ng_gateway_domain::settings::Northward;
use ng_gateway_native::budget::HostBudgetProvider;
use ng_gateway_runtime::admission::ByteBudget;
use serde_json::Value;
use tokio::{
    runtime::{Builder, Handle},
    sync::{
        mpsc::{self, Receiver as MpscReceiver, Sender},
        watch::Receiver,
    },
    time::{self, Instant as TimeInstant},
};

#[path = "reply_capacity.rs"]
mod reply_capacity_tests;
#[path = "reply_receiving.rs"]
mod reply_receiving_tests;
use crate::southward::snapshot_cache::{SnapshotRevision, SnapshotScope};
use async_trait::async_trait;
use ng_gateway_error::control::WritePointErrorKind;
use ng_gateway_models::{sample::PointSample, value::NGValue};
use ng_gateway_sdk::{
    delivery::{DeliveryCompletion, DeliveryTicket},
    error::NorthwardResult,
    northward::{
        model::{
            AlarmData, Command, DeviceConnectedData, TelemetryData, WritePoint, WritePointResult,
        },
        types::{AlarmSeverity, TargetType},
        Plugin,
    },
};
use std::{error::Error as StdError, sync::atomic::AtomicUsize, time::Instant as StdTimeInstant};

struct Submitted {
    request: DeliveryRequest,
    completion: DeliveryCompletion,
}

struct TicketPlugin {
    state: Arc<ConnectionStateCell>,
    submitted: Sender<Submitted>,
}

struct UnconfirmedStopPlugin {
    state: Arc<ConnectionStateCell>,
    stops: Arc<AtomicUsize>,
}

struct SlowStopPlugin {
    state: Arc<ConnectionStateCell>,
    delay: Duration,
}

#[async_trait]
impl Plugin for SlowStopPlugin {
    async fn start(&self) -> NorthwardResult<()> {
        Ok(())
    }
    fn subscribe_connection_state(&self) -> Receiver<Arc<ConnectionState>> {
        self.state.subscribe()
    }
    async fn submit_delivery(&self, _: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        Err(NorthwardError::NotConnected)
    }
    async fn stop(&self) -> NorthwardResult<()> {
        time::sleep(self.delay).await;
        Ok(())
    }
}

#[async_trait]
impl Plugin for UnconfirmedStopPlugin {
    async fn start(&self) -> NorthwardResult<()> {
        Ok(())
    }
    fn subscribe_connection_state(&self) -> Receiver<Arc<ConnectionState>> {
        self.state.subscribe()
    }
    async fn submit_delivery(&self, _: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        Err(NorthwardError::NotConnected)
    }
    async fn stop(&self) -> NorthwardResult<()> {
        if self.stops.fetch_add(1, Ordering::AcqRel) == 0 {
            Err(NorthwardError::ShutdownIncomplete {
                reason: "native worker did not join".into(),
            })
        } else {
            // A later no-op response is not evidence that the first shutdown completed.
            Ok(())
        }
    }
}

#[async_trait]
impl Plugin for TicketPlugin {
    async fn start(&self) -> NorthwardResult<()> {
        Ok(())
    }
    fn subscribe_connection_state(&self) -> Receiver<Arc<ConnectionState>> {
        self.state.subscribe()
    }
    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        let (ticket, completion) = DeliveryTicket::pair(request.delivery_id);
        self.submitted
            .send(Submitted {
                request,
                completion,
            })
            .await
            .map_err(|_| NorthwardError::NotConnected)?;
        Ok(ticket)
    }
    async fn stop(&self) -> NorthwardResult<()> {
        Ok(())
    }
}

fn snapshot(revision: u64, value: i64) -> SnapshotDispatch {
    SnapshotDispatch {
        data: Arc::new(NorthwardData::Telemetry(TelemetryData::new(
            7,
            "test-device",
            vec![PointSample::observed(
                1,
                Arc::from("p1"),
                NGValue::Int64(value),
                Utc::now(),
            )],
        ))),
        revisions: vec![SnapshotRevision {
            scope: SnapshotScope::Telemetry,
            point_id: 1,
            revision,
            observation_revision: 0,
        }],
    }
}

fn fixture(
    original: ByteBudget,
) -> NGResult<(AppActor, MpscReceiver<Submitted>, Arc<ConnectionStateCell>)> {
    let policy = QueuePolicy {
        latest_capacity: 64,
        latest_max_bytes: 256 * 1024,
        delivery_max_in_flight: 2,
        reply_max_in_flight: 1,
        delivery_max_payload_bytes: 16 * 1024,
        delivery_timeout_ms: 2000,
        delivery_retry_ms: 20,
        ..QueuePolicy::default()
    };
    fixture_with_policy(original, policy)
}

fn fixture_with_policy(
    original: ByteBudget,
    policy: QueuePolicy,
) -> NGResult<(AppActor, MpscReceiver<Submitted>, Arc<ConnectionStateCell>)> {
    let connected = ConnectionState::now(Phase::Connected, 1);
    let (submitted, receiver) = mpsc::channel(16);
    let metrics = NGMetricsHub::new()?;
    let io = AppIo::new(&metrics, 701, 71, policy)?;
    io.conn_state.observe(&connected);
    let state = Arc::clone(&io.conn_state);
    let (_, events_rx) = mpsc::channel(8);
    let reply_budget = HostBudgetProvider::retained_sdk(&original)?;
    let actor = AppActor::new(AppActorParams {
        original: original.clone(),
        reply_budget: reply_budget.clone(),
        host_runtime: Handle::current(),
        app_id: 701,
        app_name: "ticket-test".into(),
        plugin_id: 71,
        configuration_revision: 1,
        capabilities: InstalledDefinitions::Linked(&[]),
        plugin: AppInstance::fixture(
            Shared::try_new(&reply_budget, || TicketPlugin {
                state: Arc::clone(&state),
                submitted,
            })?
            .map(|value| value as &dyn Plugin),
        ),
        events_rx,
        queue_policy: policy,
        shutdown_token: CancellationToken::new(),
        io,
    })?;
    Ok((actor, receiver, state))
}

async fn next(receiver: &mut MpscReceiver<Submitted>) -> Submitted {
    timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("delivery was scheduled")
        .expect("submission channel remains open")
}

#[test]
fn delivery_workers_outlive_the_requests_runtime() -> Result<(), Box<dyn StdError>> {
    let host = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let request_runtime = Builder::new_current_thread().enable_all().build()?;
    let (actor, mut submitted, _) = host.block_on(async {
        fixture({
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(256 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })
    })?;
    request_runtime.block_on(actor.start())?;
    drop(request_runtime);
    host.block_on(async {
        assert!(
            actor
                .send_data(Arc::new(NorthwardData::DeviceConnected(
                    DeviceConnectedData {
                        device_id: 1,
                        device_name: "fixture".into(),
                        device_type: "fixture".into(),
                    }
                )))
                .await?
        );
        let delivery = next(&mut submitted).await;
        delivery
            .completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        actor.stop(None).await
    })?;
    Ok(())
}

#[tokio::test]
async fn snapshots_notifications_lifecycle_and_rpc_do_not_block_each_other() -> NGResult<()> {
    let (actor, mut submitted, _) = fixture({
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(256 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    })?;
    actor.start().await?;
    actor
        .send_data(Arc::new(NorthwardData::DeviceConnected(
            DeviceConnectedData {
                device_id: 7,
                device_name: "test-device".into(),
                device_type: "test".into(),
            },
        )))
        .await?;
    assert!(actor.send_snapshot(&snapshot(1, 1))?);
    let connected = next(&mut submitted).await;
    assert!(matches!(
        connected.request.data.as_ref(),
        NorthwardData::DeviceConnected(_)
    ));
    assert!(
        timeout(Duration::from_millis(40), submitted.recv())
            .await
            .is_err(),
        "snapshot crossed an unconfirmed lifecycle barrier"
    );
    connected
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    let first = next(&mut submitted).await;
    assert!(matches!(
        first.request.data.as_ref(),
        NorthwardData::Telemetry(_)
    ));

    for revision in 2..=30 {
        assert!(actor.send_snapshot(&snapshot(revision, revision as i64))?);
    }
    assert!(
        actor
            .send_data(Arc::new(NorthwardData::RpcResponse(
                ClientRpcResponse::success(
                    "rpc-1".into(),
                    TargetType::SubDevice,
                    7,
                    Some("test-device".into()),
                    serde_json::json!({"ok": true}),
                )
            )))
            .await?
    );
    let rpc = next(&mut submitted).await;
    assert!(
        matches!(rpc.request.data.as_ref(), NorthwardData::RpcResponse(_)),
        "RPC was held behind a snapshot ACK"
    );
    rpc.completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    assert!(
        timeout(Duration::from_millis(40), submitted.recv())
            .await
            .is_err(),
        "same point acquired a second in-flight attempt"
    );
    first
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    let latest = next(&mut submitted).await;
    assert!(
        matches!(latest.request.data.as_ref(), NorthwardData::Telemetry(data) if data.values[0].value == Some(NGValue::Int64(30)))
    );
    latest
        .completion
        .complete(Err(DeliveryError::Transient("native transport".into())));
    let retry = next(&mut submitted).await;
    assert!(
        matches!(retry.request.data.as_ref(), NorthwardData::Telemetry(data) if data.values[0].value == Some(NGValue::Int64(30)))
    );
    retry
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    assert!(timeout(Duration::from_millis(50), submitted.recv())
        .await
        .is_err());
    actor.stop(None).await?;
    assert!(actor.tasks.lock().await.is_empty());
    assert_eq!(actor.state(), AppActorState::Stopped);
    Ok(())
}

#[tokio::test]
async fn session_repair_replays_latest_and_stop_joins_pending_receipts() -> NGResult<()> {
    let (actor, mut submitted, state) = fixture({
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(256 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    })?;
    actor.start().await?;
    actor.send_snapshot(&snapshot(1, 1))?;
    let first = next(&mut submitted).await;
    first
        .completion
        .complete(Err(DeliveryError::ConfigurationRejected(
            "schema needs repair".into(),
        )));
    actor.send_snapshot(&snapshot(2, 2))?;
    assert!(timeout(Duration::from_millis(80), submitted.recv())
        .await
        .is_err());
    state.observe(&ConnectionState::now(Phase::Connected, 2));
    let replay = next(&mut submitted).await;
    assert!(
        matches!(replay.request.data.as_ref(), NorthwardData::Telemetry(data) if data.values[0].value == Some(NGValue::Int64(2)))
    );
    let stop = actor.stop(Some(TimeInstant::now() + Duration::from_secs(1)));
    tokio::pin!(stop);
    assert!(timeout(Duration::from_millis(40), &mut stop).await.is_err());
    assert_eq!(actor.delivery_drain().captured, 1);
    replay
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    stop.await?;
    assert!(actor.tasks.lock().await.is_empty());
    assert_eq!(actor.delivery_drain().broker_acknowledged, 1);
    assert!(actor.send_snapshot(&snapshot(3, 3)).is_err());
    Ok(())
}

#[tokio::test]
async fn an_unconfirmed_receipt_keeps_its_owner_after_the_process_cutoff() -> NGResult<()> {
    let (actor, mut submitted, _) = fixture(HostBudget::try_new(2 * 1024 * 1024)?)?;
    actor.start().await?;
    actor.send_snapshot(&snapshot(1, 1))?;
    let issued = next(&mut submitted).await;
    let deadline = TimeInstant::now() + Duration::from_millis(50);
    assert!(actor.stop(Some(deadline)).await.is_err());
    assert_eq!(actor.state(), AppActorState::Error);
    assert_eq!(actor.delivery_drain().captured, 1);
    assert!(!actor.tasks.lock().await.is_empty());
    assert!(actor.native_stop.lock().await.is_none());
    issued.completion.complete(Err(DeliveryError::TimedOut));
    while let Some(result) = actor.tasks.lock().await.join_next().await {
        result.map_err(NGError::JoinError)?;
    }
    assert_eq!(actor.delivery_drain().unconfirmed, 1);
    assert!(actor
        .stop(Some(deadline + Duration::from_secs(5)))
        .await
        .is_err());
    assert_eq!(actor.retirement_deadline.get(), Some(&deadline));
    Ok(())
}

#[tokio::test]
async fn a_disconnected_destination_retires_without_claiming_pending_state() -> NGResult<()> {
    let (actor, mut submitted, state) = fixture(HostBudget::try_new(2 * 1024 * 1024)?)?;
    state.observe(&ConnectionState::now(Phase::Disconnected, 2));
    actor.start().await?;
    assert!(actor.send_snapshot(&snapshot(1, 1))?);
    let deadline = TimeInstant::now() + Duration::from_millis(500);
    actor.stop(Some(deadline)).await?;
    assert_eq!(actor.delivery_drain(), DeliveryDrain::default());
    assert!(submitted.try_recv().is_err());
    Ok(())
}

/// An old session's real ticket can retire while its replay still owns an unconfirmed attempt.
#[tokio::test]
async fn late_old_session_ack_does_not_confirm_a_replayed_snapshot() -> NGResult<()> {
    let policy = QueuePolicy {
        delivery_max_in_flight: 3,
        delivery_max_payload_bytes: 16 * 1024,
        latest_max_bytes: 256 * 1024,
        delivery_retry_ms: 20,
        ..QueuePolicy::default()
    };
    let (actor, mut submitted, state) =
        fixture_with_policy(HostBudget::try_new(2 * 1024 * 1024)?, policy)?;
    actor.start().await?;
    assert!(actor.send_snapshot(&snapshot(1, 1))?);
    let old = next(&mut submitted).await;
    state.observe(&ConnectionState::now(Phase::Disconnected, 1));
    state.observe(&ConnectionState::now(Phase::Connected, 2));
    let replay = next(&mut submitted).await;
    assert_ne!(old.request.delivery_id, replay.request.delivery_id);
    assert_eq!(
        old.request.data.as_ref().device_id(),
        replay.request.data.as_ref().device_id()
    );

    let stop = actor.stop(Some(TimeInstant::now() + Duration::from_secs(2)));
    tokio::pin!(stop);
    assert!(timeout(Duration::from_millis(40), &mut stop).await.is_err());
    assert_eq!(actor.delivery_drain().captured, 2);
    old.completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    timeout(Duration::from_secs(1), async {
        while actor.delivery_drain().broker_acknowledged != 1 {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| NGError::Error("The retired session's ACK was not observed".into()))?;
    let pending = actor
        .queue_quota_snapshot()
        .ok_or(NGError::DataAdmission)?
        .progress;
    assert!(pending.has_pending_work);
    assert!(pending.last_completion_age_ms.is_none());
    assert!(futures::poll!(stop.as_mut()).is_pending());

    replay
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    stop.await?;
    assert_eq!(actor.delivery_drain().broker_acknowledged, 2);
    Ok(())
}

#[tokio::test]
async fn northward_reconnect_reannounces_device_before_full_snapshot() -> NGResult<()> {
    let (actor, mut submitted, state) = fixture({
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(256 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    })?;
    actor.start().await?;
    actor
        .send_data(Arc::new(NorthwardData::DeviceConnected(
            DeviceConnectedData {
                device_id: 7,
                device_name: "test-device".into(),
                device_type: "test".into(),
            },
        )))
        .await?;
    actor.send_snapshot(&snapshot(1, 1))?;
    next(&mut submitted)
        .await
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    next(&mut submitted)
        .await
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    assert!(timeout(Duration::from_millis(40), submitted.recv())
        .await
        .is_err());
    state.observe(&ConnectionState::now(Phase::Connected, 2));
    let reconnect = next(&mut submitted).await;
    assert!(matches!(
        reconnect.request.data.as_ref(),
        NorthwardData::DeviceConnected(_)
    ));
    assert!(timeout(Duration::from_millis(40), submitted.recv())
        .await
        .is_err());
    reconnect
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    let replay = next(&mut submitted).await;
    assert!(
        matches!(replay.request.data.as_ref(), NorthwardData::Telemetry(data) if data.values[0].value == Some(NGValue::Int64(1)))
    );
    replay
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    actor.stop(None).await?;
    Ok(())
}

#[tokio::test]
async fn cancelling_blocked_event_admission_releases_its_lifecycle_barrier() -> NGResult<()> {
    let original = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(256 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let (mut actor, _, _) = fixture_with_policy(
        original,
        QueuePolicy {
            capacity: 2,
            ..QueuePolicy::default()
        },
    )?;
    // Fill the ordinary event channel without touching the independent reply queue.
    actor
        .state
        .store(AppActorState::Running as u8, Ordering::Release);
    let event = Arc::new(NorthwardData::Alarm(AlarmData::new(
        8,
        "test-device".into(),
        "fixture".into(),
        AlarmSeverity::Info,
        "queued event".into(),
    )));
    for _ in 0..actor.queue_policy.capacity {
        assert!(actor.send_data(Arc::clone(&event)).await?);
    }
    assert_eq!(actor.data_tx.len(), actor.data_tx.capacity());
    actor.queue_policy.drop_policy = DropPolicy::Block;
    actor.queue_policy.block_duration = 10_000;
    let connected = Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
        device_id: 7,
        device_name: "test-device".into(),
        device_type: "test".into(),
    }));
    assert!(
        timeout(Duration::from_millis(10), actor.send_data(connected))
            .await
            .is_err()
    );
    assert!(actor.send_snapshot(&snapshot(1, 1))?);
    assert!(
        actor
            .buffer_queue
            .ledger
            .lock()
            .map_err(|_| poisoned())?
            .next_attempt(Instant::now())
            .is_some(),
        "cancelled lifecycle admission left a permanent barrier"
    );
    actor.stop(None).await?;
    Ok(())
}

#[tokio::test]
async fn failed_stop_quarantines_actor_and_joins_its_exact_source_event_bridge() -> NGResult<()> {
    let original = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(256 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let (mut actor, _, state) = fixture(original.clone())?;
    let stops = Arc::new(AtomicUsize::new(0));
    actor.plugin = AppInstance::fixture(
        Shared::try_new(&actor.reply_budget, || UnconfirmedStopPlugin {
            state,
            stops: Arc::clone(&stops),
        })
        .map_err(|error| {
            NGError::Error(format!(
                "fixture replacement plugin admission refused: {error}"
            ))
        })?
        .map(|value| value as &dyn Plugin),
    );
    let (events, receiver) = mpsc::channel(4);
    *actor.events_rx.lock().map_err(|_| poisoned())? = Some(receiver);
    let actor = Arc::new(actor);
    let metrics = Arc::new(NGMetricsHub::new()?);
    let (sender, mut bus_receiver) = bounded(&metrics, "bridge-stop-test", 4)?;
    let bus = Arc::new(NorthwardEventsBus::new(sender, &Northward::default())?);
    actor.attach_event_bridge(metrics, bus).await?;
    actor.start().await?;
    let request = WritePoint {
        received_at: StdTimeInstant::now(),
        request_id: "before-stop".into(),
        idempotency_key: "before-stop-intent".into(),
        point_id: 1,
        value: NGValue::Boolean(true),
        timestamp: Utc::now(),
        timeout_ms: Some(100),
    };
    events
        .send(NorthwardEvent::WritePoint(request.clone()).into())
        .await
        .map_err(|error| NGError::Error(error.to_string()))?;
    let envelope = timeout(Duration::from_secs(1), bus_receiver.recv())
        .await
        .map_err(|_| NGError::Error("bridge did not forward".into()))?
        .ok_or_else(|| NGError::Error("bridge bus closed".into()))?;
    let source = envelope
        .source
        .upgrade()
        .ok_or_else(|| NGError::Error("bridge lost source".into()))?;
    assert!(Arc::ptr_eq(&actor, &source));
    assert_eq!(envelope.app_id, actor.app_id());
    let error = actor
        .stop(None)
        .await
        .expect_err("unconfirmed native stop must propagate");
    assert!(
        matches!(error, NGError::StdError(ref source) if matches!(source.downcast_ref::<NorthwardError>(), Some(NorthwardError::ShutdownIncomplete { .. })))
    );
    assert_eq!(actor.state(), AppActorState::Error);
    assert!(actor.tasks.lock().await.is_empty());
    assert!(
        events
            .send(NorthwardEvent::WritePoint(request).into())
            .await
            .is_err(),
        "quarantined bridge retained its source receiver"
    );
    assert!(
        actor.stop(None).await.is_err(),
        "repeated stop silently removed quarantine"
    );
    assert_eq!(stops.load(Ordering::Acquire), 1);
    assert!(actor.start().await.is_err());
    Ok(())
}

#[tokio::test]
async fn unstarted_actor_still_requires_confirmed_native_cleanup() -> NGResult<()> {
    let original = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(256 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let (mut actor, _, state) = fixture(original.clone())?;
    let stops = Arc::new(AtomicUsize::new(0));
    actor.plugin = AppInstance::fixture(
        Shared::try_new(&actor.reply_budget, || UnconfirmedStopPlugin {
            state,
            stops: Arc::clone(&stops),
        })
        .map_err(|error| {
            NGError::Error(format!(
                "fixture replacement plugin admission refused: {error}"
            ))
        })?
        .map(|value| value as &dyn Plugin),
    );
    assert_eq!(actor.state(), AppActorState::Uninitialized);
    assert!(actor.stop(None).await.is_err());
    assert_eq!(stops.load(Ordering::Acquire), 1);
    assert_eq!(actor.state(), AppActorState::Error);
    Ok(())
}

#[tokio::test]
async fn saturated_gateway_returns_rejections_to_the_exact_source_without_execution() -> NGResult<()>
{
    let (actor, mut submitted, _) = fixture({
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(256 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    })?;
    let (events, receiver) = mpsc::channel(4);
    *actor.events_rx.lock().map_err(|_| poisoned())? = Some(receiver);
    let actor = Arc::new(actor);
    let metrics = Arc::new(NGMetricsHub::new()?);
    let (sender, mut bus_receiver) = bounded(&metrics, "bridge-rejection-test", 4)?;
    let settings = serde_json::from_value(serde_json::json!({
        "events_max_pending": 1,
        "events_max_in_flight": 1,
    }))?;
    let bus = Arc::new(NorthwardEventsBus::new(sender, &settings)?);
    actor.attach_event_bridge(metrics, bus).await?;
    actor.start().await?;
    let request = WritePoint {
        received_at: StdTimeInstant::now(),
        request_id: "retained-admission".into(),
        idempotency_key: "retained-admission-intent".into(),
        point_id: 7,
        value: NGValue::Boolean(true),
        timestamp: Utc::now(),
        timeout_ms: Some(100),
    };
    events
        .send(NorthwardEvent::WritePoint(request.clone()).into())
        .await
        .map_err(|error| NGError::Error(error.to_string()))?;
    let retained = timeout(Duration::from_secs(1), bus_receiver.recv())
        .await
        .map_err(|_| NGError::Error("first event was not admitted".into()))?
        .ok_or_else(|| NGError::Error("event bus closed".into()))?;
    let mut rejected_request = request;
    rejected_request.request_id = "rejected-write".into();
    events
        .send(NorthwardEvent::WritePoint(rejected_request).into())
        .await
        .map_err(|error| NGError::Error(error.to_string()))?;
    let reply = next(&mut submitted).await;
    match reply.request.data.as_ref() {
        NorthwardData::WritePointResponse(response) => {
            assert_eq!(response.request_id, "rejected-write");
            assert!(matches!(&response.result,
                WritePointResult::Rejected { error } if error.kind == WritePointErrorKind::ResourceExhausted));
        }
        other => panic!("unexpected rejection response: {other:?}"),
    }
    reply
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    events
        .send(
            NorthwardEvent::CommandReceived(Command::new(
                "rejected-command".into(),
                Some("rejected-command-intent".into()),
                "operate".into(),
                TargetType::SubDevice,
                7,
                "device".into(),
                Value::Null,
            ))
            .into(),
        )
        .await
        .map_err(|error| NGError::Error(error.to_string()))?;
    let reply = next(&mut submitted).await;
    assert!(
        matches!(reply.request.data.as_ref(), NorthwardData::RpcResponse(response)
        if response.request_id == "rejected-command" && response.result.is_none() && response.error.is_some())
    );
    reply
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    assert!(
        timeout(Duration::from_millis(20), bus_receiver.recv())
            .await
            .is_err(),
        "rejected requests reached the gateway execution queue"
    );
    drop(retained);
    actor.stop(None).await?;
    Ok(())
}

#[tokio::test]
async fn native_stop_and_owned_task_join_share_one_configured_deadline() -> NGResult<()> {
    let original = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(256 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let (mut actor, _, state) = fixture(original.clone())?;
    actor.queue_policy.delivery_timeout_ms = 200;
    actor.plugin = AppInstance::fixture(
        Shared::try_new(&actor.reply_budget, || SlowStopPlugin {
            state,
            delay: Duration::from_millis(120),
        })
        .map_err(|error| {
            NGError::Error(format!(
                "fixture replacement plugin admission refused: {error}"
            ))
        })?
        .map(|value| value as &dyn Plugin),
    );
    actor.start().await?;
    actor.tasks.lock().await.spawn(async {
        time::sleep(Duration::from_millis(350)).await;
    });
    let started = Instant::now();
    assert!(
        actor.stop(None).await.is_err(),
        "a second full join budget hid the incomplete shutdown"
    );
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "shutdown exceeded its shared deadline"
    );
    assert_eq!(actor.state(), AppActorState::Error);
    let mut tasks = actor.tasks.lock().await;
    while tasks.join_next().await.is_some() {}
    drop(tasks);
    assert!(
        actor.stop(None).await.is_err(),
        "draining later must not silently reset quarantine"
    );
    Ok(())
}
