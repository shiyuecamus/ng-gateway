//! Northward actor delivery and lifecycle regressions.

mod task_activity;

use self::task_activity::TaskActivity;
use super::*;
use crate::{
    gateway::forwarding::Forwarder, northward::router::SubscriptionInfo,
    southward::ingress::tests::Fixture,
};
use ng_gateway_domain::{
    lifecycle::tasks::ProcessTasks,
    settings::{ExtensionStoreSettings, Northward, Southward},
};
use ng_gateway_native::budget::HostBudgetProvider;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_test_support::sqlite::InstalledSqlite;
use serde_json::Value;
use tokio::{
    fs,
    runtime::{Builder, Handle},
    sync::{
        mpsc::{self, Receiver as MpscReceiver, Sender},
        watch::Receiver,
    },
    task,
    time::{self, Instant as TimeInstant},
};

#[path = "reply_capacity.rs"]
mod reply_capacity_tests;
#[path = "reply_receiving.rs"]
mod reply_receiving_tests;
use async_trait::async_trait;
use ng_gateway_error::control::WritePointErrorKind;
use ng_gateway_models::{
    key::SnapshotScope,
    sample::{Freshness, PointSample},
    value::NGValue,
};
use ng_gateway_sdk::{
    delivery::{DeliveryCompletion, DeliveryTicket},
    delivery_view::{BorrowedValue, DeliveryView},
    error::NorthwardResult,
    ingress::SampleIngress,
    northward::{
        model::{
            AlarmData, Command, DeviceConnectedData, DeviceDisconnectedData, TelemetryData,
            WritePoint, WritePointResult,
        },
        types::{AlarmSeverity, TargetType},
        Plugin,
    },
};
use std::{
    error::Error as StdError,
    future::Future,
    iter, mem,
    path::Path,
    pin,
    sync::atomic::AtomicUsize,
    task::{Context, Poll, Waker},
    thread,
    time::Instant as StdTimeInstant,
};

#[test]
fn coalesced_contention_retains_one_identity_or_a_complete_sweep() {
    let request = ContendedDevice::default();
    assert!(!request.pending());
    request.request(20, None);
    request.request(20, None);
    assert_eq!(request.take(), Some(RepairRequest::Device(20, None)));
    assert!(!request.pending());

    request.request(21, None);
    request.request(20, None);
    request.request(21, None);
    assert!(request.pending());
    assert_eq!(request.take(), Some(RepairRequest::Sweep));
    assert_eq!(request.take(), None);
    request.request(20, None);
    assert_eq!(request.take(), Some(RepairRequest::Device(20, None)));
}

#[test]
fn contended_ranges_merge_only_within_the_same_activation() -> Result<(), Box<dyn StdError>> {
    let displaced = ContendedDevice::default();
    let device = DeviceKey::from_raw(9, 1).ok_or("device generation")?;
    let generation = ActivationGeneration::initial();
    let span = |offsets| RepairSpan {
        device,
        generation,
        offsets,
    };
    displaced.request(20, Some(span(41..49)));
    displaced.request(20, Some(span(37..44)));
    assert_eq!(
        displaced.take(),
        Some(RepairRequest::Device(20, Some(span(37..49))))
    );

    displaced.request(20, Some(span(41..49)));
    let mut newer = span(80..84);
    newer.generation = generation.checked_next().ok_or("activation")?;
    displaced.request(20, Some(newer));
    assert_eq!(displaced.take(), Some(RepairRequest::Device(20, None)));

    let simultaneous = displaced.request.lock();
    displaced.request(20, Some(span(7..8)));
    drop(simultaneous);
    assert_eq!(displaced.take(), Some(RepairRequest::Sweep));
    assert!(!displaced.pending());
    Ok(())
}

#[test]
fn a_contended_range_stops_at_its_end_and_preserves_a_later_full_repair(
) -> Result<(), Box<dyn StdError>> {
    let mut ledger = LatestDelivery::new(
        QueuePolicy {
            latest_capacity: 16,
            ..QueuePolicy::default()
        },
        NonZeroU64::MIN,
        RouteGeneration::initial(),
    );
    ledger.mark_repair_range(11, Some(90..110));
    let head = ledger.next_repair().ok_or("head")?;
    assert_eq!((head.offset, head.limit), (90, 16));
    ledger.finish_repair(head, Some(106), SnapshotAdmission::Admitted);
    let tail = ledger.next_repair().ok_or("partial tail")?;
    assert_eq!((tail.offset, tail.limit), (106, 4));
    ledger.finish_repair(tail, Some(110), SnapshotAdmission::Admitted);
    assert!(!ledger.has_repair_devices());

    ledger.mark_repair_range(11, Some(8..11));
    let initial = ledger.next_repair().ok_or("narrow request")?;
    ledger.mark_repair_device(11);
    ledger.finish_repair(initial, Some(11), SnapshotAdmission::Admitted);
    let full = ledger.next_repair().ok_or("full request")?;
    assert_eq!((full.offset, full.limit), (0, 16));
    ledger.finish_repair(full, None, SnapshotAdmission::Admitted);
    assert!(!ledger.has_repair_devices());
    Ok(())
}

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
        let (ticket, completion) =
            DeliveryTicket::pair(request.delivery_id, request.data.observer().cloned());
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

fn snapshot_for(
    device_id: i32,
    device_name: &str,
    revision: u64,
    value: i64,
) -> Arc<CanonicalSampleBatch> {
    let now = Utc::now();
    CanonicalSampleBatch::from_test_parts(
        device_id,
        device_name,
        now,
        SnapshotScope::Telemetry,
        HashMap::new(),
        vec![(
            PointSample::observed(1, Arc::from("p1"), NGValue::Int64(value), now),
            revision,
            0,
        )],
    )
    .expect("valid canonical test batch")
}

fn snapshot(revision: u64, value: i64) -> Arc<CanonicalSampleBatch> {
    snapshot_for(7, "test-device", revision, value)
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
    let io = AppIo::new(&metrics, 701, 71, policy, RouteGeneration::initial())?;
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
        manager: None,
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
        connected.request.data.view(),
        DeliveryView::DeviceConnected(_)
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
        first.request.data.view(),
        DeliveryView::Telemetry(_)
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
        matches!(rpc.request.data.view(), DeliveryView::RpcResponse(_)),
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
        matches!(latest.request.data.view(), DeliveryView::Telemetry(data) if matches!(data.values.get(0).and_then(|s| s.value), Some(BorrowedValue::Int64(30))))
    );
    latest
        .completion
        .complete(Err(DeliveryError::Transient("native transport".into())));
    let retry = next(&mut submitted).await;
    assert!(
        matches!(retry.request.data.view(), DeliveryView::Telemetry(data) if matches!(data.values.get(0).and_then(|s| s.value), Some(BorrowedValue::Int64(30))))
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
async fn a_contended_queue_ledger_has_no_observation_until_the_same_owner_is_visible(
) -> NGResult<()> {
    let (actor, _deliveries, _state) = fixture(HostBudget::try_new(2 * 1024 * 1024)?)?;
    assert!(actor.queue_quota_snapshot().is_none());
    actor.start().await?;
    let before = actor.queue_quota_snapshot().ok_or(NGError::DataAdmission)?;
    {
        let _recording = actor.buffer_queue.ledger.lock().map_err(|_| poisoned())?;
        assert!(actor.queue_quota_snapshot().is_none());
    }
    let after = actor.queue_quota_snapshot().ok_or(NGError::DataAdmission)?;
    assert_eq!(before.owner_id, after.owner_id);
    assert_eq!(before.configuration_revision, after.configuration_revision);
    assert!(after.accepting && after.connected);
    actor.stop(None).await?;
    assert!(actor.queue_quota_snapshot().is_none());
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
        matches!(replay.request.data.view(), DeliveryView::Telemetry(data) if matches!(data.values.get(0).and_then(|s| s.value), Some(BorrowedValue::Int64(2))))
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

/// A completion carrying the same error as a host veto still owns a real ticket.
#[tokio::test]
async fn shutdown_preserves_cancelled_and_unknown_issued_tickets() -> NGResult<()> {
    for (wait_for_fence, failure) in [
        (true, DeliveryError::Cancelled),
        (true, DeliveryError::OutcomeUnknown),
        (false, DeliveryError::Cancelled),
        (false, DeliveryError::OutcomeUnknown),
    ] {
        let (actor, mut submitted, _) = fixture(HostBudget::try_new(2 * 1024 * 1024)?)?;
        actor.start().await?;
        assert!(actor.send_snapshot(&snapshot(1, 1))?);
        let issued = next(&mut submitted).await;
        assert!(!issued.request.delivery_id.is_nil());
        actor.fence_deliveries(None);
        if wait_for_fence {
            timeout(Duration::from_secs(1), async {
                while actor.delivery_drain().captured != 1 {
                    task::yield_now().await;
                }
            })
            .await
            .map_err(|_| NGError::ShutdownError("issued ticket was not captured".into()))?;
        }
        issued.completion.complete(Err(failure));
        let result = actor.stop(None).await;
        let drain = actor.delivery_drain();
        assert!(result.is_err());
        assert_eq!(actor.state(), AppActorState::Error);
        assert_eq!(
            drain,
            DeliveryDrain {
                captured: 1,
                unconfirmed: 1,
                ..DeliveryDrain::default()
            }
        );
        assert!(submitted.try_recv().is_err());
    }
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
    assert!(
        timeout(Duration::from_millis(50), submitted.recv())
            .await
            .is_err(),
        "session change reused an occupied revision"
    );
    // Drain another, independent owner at the same time. A late previous
    // session ACK must be counted for shutdown but cannot clear its point.
    assert!(
        actor
            .send_data(Arc::new(NorthwardData::Alarm(AlarmData::new(
                8,
                "other".into(),
                "status".into(),
                AlarmSeverity::Info,
                "edge".into()
            ))))
            .await?
    );
    let other = next(&mut submitted).await;
    assert_ne!(old.request.delivery_id, other.request.delivery_id);
    assert_eq!(other.request.data.view().device_id(), 8);
    assert_eq!(other.request.fencing.sink_session_generation.get(), 2);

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

    other
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    stop.await?;
    assert_eq!(actor.delivery_drain().broker_acknowledged, 2);
    Ok(())
}

#[tokio::test]
async fn revoked_pending_connect_cannot_acquire_a_new_route() -> Result<(), Box<dyn StdError>> {
    revoked_connect(false).await
}

#[tokio::test]
async fn revoked_submitted_connect_retires_on_original_receipt() -> Result<(), Box<dyn StdError>> {
    revoked_connect(true).await
}

/// Neither mailbox delivery nor reconnect may resurrect an old connection.
#[tokio::test]
async fn queued_connection_cannot_cross_revocation_and_regrant() -> Result<(), Box<dyn StdError>> {
    queued_connection(false).await
}

#[tokio::test]
async fn queued_connection_cannot_cross_revocation_while_offline() -> Result<(), Box<dyn StdError>>
{
    queued_connection(true).await
}

async fn queued_connection(offline: bool) -> Result<(), Box<dyn StdError>> {
    let (actor, mut submitted, state) = fixture_with_policy(
        HostBudget::try_new(2 * 1024 * 1024)?,
        QueuePolicy {
            buffer_enabled: true,
            ..QueuePolicy::default()
        },
    )?;
    if offline {
        state.observe(&ConnectionState::now(Phase::Disconnected, 1));
    }
    actor.start().await?;
    let connect = |id, name: &str| {
        Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
            device_id: id,
            device_name: name.into(),
            device_type: "meter".into(),
        }))
    };
    // The current-thread executor cannot receive these events before the scope changes.
    assert!(actor.try_send_data_immediate(connect(7, "old-A"))?);
    assert!(actor.try_send_data_immediate(connect(8, "continuous-B"))?);
    let withdrawn = RouteGeneration::initial()
        .checked_next()
        .ok_or("first route")?;
    actor.revoke_scope(withdrawn, |device| device == 8)?;
    let restored = withdrawn.checked_next().ok_or("second route")?;
    actor.revoke_scope(restored, |_| true)?;
    if offline {
        state.observe(&ConnectionState::now(Phase::Connected, 2));
    }
    let mut received = Vec::new();
    for reannounce in [false, true] {
        if reannounce {
            assert!(actor.send_data(connect(7, "new-A")).await?);
        }
        timeout(Duration::from_secs(2), async {
            loop {
                if actor
                    .queue_quota_snapshot()
                    .is_some_and(|q| !q.progress.has_pending_work)
                {
                    return Ok::<_, Box<dyn StdError>>(());
                }
                tokio::select! {
                    item = submitted.recv() => {
                        let item = item.ok_or("no submission channel")?;
                        let DeliveryView::DeviceConnected(info) = item.request.data.view() else {
                            return Err("unexpected delivery".into());
                        };
                        assert_eq!(item.request.fencing.route_generation, restored);
                        received.push((info.device_id, info.device_name.to_owned()));
                        item.completion.complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
                    }
                    _ = task::yield_now() => {}
                }
            }
        })
        .await??;
    }
    actor.revoke_scope(restored.checked_next().ok_or("final route")?, |_| false)?;
    let quota = actor.queue_quota_snapshot().ok_or("missing quota")?;
    actor.stop(None).await?;
    assert_eq!(quota.retention.ordinary_bytes.used.0, 0);
    assert_eq!(quota.retention.ordinary_events.used.0, 0);
    assert_eq!(
        received,
        [(8, "continuous-B".to_owned()), (7, "new-A".to_owned())],
        "offline={offline}"
    );
    Ok(())
}

async fn revoked_connect(already_submitted: bool) -> Result<(), Box<dyn StdError>> {
    let (actor, mut submitted, state) = fixture(HostBudget::try_new(2 * 1024 * 1024)?)?;
    actor.start().await?;
    let connected = Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
        device_id: 7,
        device_name: "test-device".into(),
        device_type: "meter".into(),
    }));
    assert!(actor.send_data(Arc::clone(&connected)).await?);
    let first = next(&mut submitted).await;
    assert!(matches!(
        first.request.data.view(),
        DeliveryView::DeviceConnected(_)
    ));
    first
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    timeout(Duration::from_secs(1), async {
        while !actor.queue_quota_snapshot().is_some_and(|v| {
            v.progress.completions.broker_acknowledged.0 == 1 && !v.progress.has_pending_work
        }) {
            task::yield_now().await;
        }
    })
    .await?;
    let occupied = if !already_submitted {
        let alarm = Arc::new(NorthwardData::Alarm(AlarmData::new(
            8,
            "other-device".into(),
            "state".into(),
            AlarmSeverity::Info,
            "waiting".into(),
        )));
        assert!(actor.send_data(alarm).await?);
        let held = next(&mut submitted).await;
        assert_eq!(held.request.data.view().device_id(), 8);
        Some(held)
    } else {
        None
    };
    state.observe(&ConnectionState::now(Phase::Disconnected, 1));
    state.observe(&ConnectionState::now(Phase::Connected, 2));
    let held = if let Some(occupied) = occupied {
        timeout(Duration::from_secs(1), async {
            while !actor
                .queue_quota_snapshot()
                .is_some_and(|q| q.retention.ordinary_events.used.0 == 2)
            {
                task::yield_now().await;
            }
        })
        .await?;
        assert!(submitted.try_recv().is_err());
        occupied
    } else {
        let replay = next(&mut submitted).await;
        assert!(matches!(
            replay.request.data.view(),
            DeliveryView::DeviceConnected(_)
        ));
        assert_eq!(replay.request.fencing.sink_session_generation.get(), 2);
        replay
    };
    let route = RouteGeneration::initial()
        .checked_next()
        .ok_or("next route")?;
    actor.revoke_scope(route, |device| device != 7)?;
    assert!(
        actor
            .queue_quota_snapshot()
            .ok_or("missing held claim")?
            .progress
            .has_pending_work
    );
    held.completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    assert!(
        actor
            .send_data(Arc::new(NorthwardData::DeviceDisconnected(
                DeviceDisconnectedData {
                    device_id: 7,
                    device_name: "test-device".into(),
                    device_type: "meter".into(),
                }
            )))
            .await?
    );
    let follow = next(&mut submitted).await;
    assert_eq!(follow.request.fencing.route_generation, route);
    assert!(
        matches!(
            follow.request.data.view(),
            DeliveryView::DeviceDisconnected(_)
        ),
        "revoked connect reissued under newer route, already_submitted={already_submitted}"
    );
    follow
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    assert!(actor.send_snapshot(&snapshot_for(8, "other", 1, 42))?);
    let healthy = next(&mut submitted).await;
    assert_eq!(healthy.request.data.view().device_id(), 8);
    healthy
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    timeout(Duration::from_secs(1), async {
        while !actor.queue_quota_snapshot().is_some_and(|q| {
            !q.progress.has_pending_work && q.retention.ordinary_events.used.0 == 0
        }) {
            task::yield_now().await;
        }
    })
    .await?;
    actor.revoke_scope(route.checked_next().ok_or("last route")?, |_| false)?;
    let final_view = actor.queue_quota_snapshot().ok_or("missing final quota")?;
    assert_eq!(final_view.retention.ordinary_bytes.used.0, 0);
    assert_eq!(
        final_view.progress.completions.broker_acknowledged.0,
        if already_submitted { 3 } else { 4 }
    );
    assert!(submitted.try_recv().is_err());
    actor.stop(None).await?;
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
        reconnect.request.data.view(),
        DeliveryView::DeviceConnected(_)
    ));
    assert!(timeout(Duration::from_millis(40), submitted.recv())
        .await
        .is_err());
    reconnect
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    let replay = next(&mut submitted).await;
    assert!(
        matches!(replay.request.data.view(), DeliveryView::Telemetry(data) if matches!(data.values.get(0).and_then(|s| s.value), Some(BorrowedValue::Int64(1))))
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
        idempotency_key: "before-stop-intent".parse().expect("fixture key"),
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
        idempotency_key: "retained-admission-intent".parse().expect("fixture key"),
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
    match reply.request.data.view() {
        DeliveryView::WritePointResponse(response) => {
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
                Some(
                    "rejected-command-intent"
                        .parse()
                        .expect("fixture business key"),
                ),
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
        matches!(reply.request.data.view(), DeliveryView::RpcResponse(response)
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

#[tokio::test]
async fn actor_stamps_real_fencing_generations_and_rejects_late_old_session_ack() -> NGResult<()> {
    let policy = QueuePolicy {
        delivery_max_in_flight: 4,
        delivery_max_payload_bytes: 16 * 1024,
        latest_max_bytes: 256 * 1024,
        delivery_retry_ms: 20,
        ..QueuePolicy::default()
    };
    let (actor, mut submitted, state) =
        fixture_with_policy(HostBudget::try_new(2 * 1024 * 1024)?, policy)?;
    let instance_id = actor.app_instance_id().get();
    assert!(instance_id > 0);
    actor.start().await?;

    // 1. Lifecycle delivery carries real app_instance_id and initial generations.
    assert!(
        actor
            .send_data(Arc::new(NorthwardData::DeviceConnected(
                DeviceConnectedData {
                    device_id: 7,
                    device_name: "test-device".into(),
                    device_type: "meter".into(),
                }
            )))
            .await?
    );
    let connected = next(&mut submitted).await;
    assert_eq!(connected.request.fencing.app_instance_id, instance_id);
    assert_eq!(connected.request.fencing.sink_session_generation.get(), 1);
    assert_eq!(connected.request.fencing.route_generation.get(), 1);
    assert_eq!(connected.request.fencing.repair_generation.get(), 1);
    connected
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    timeout(Duration::from_secs(1), async {
        loop {
            if let Some(view) = actor.queue_quota_snapshot() {
                if !view.progress.has_pending_work
                    && view.progress.completions.broker_acknowledged.0 == 1
                {
                    break;
                }
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| NGError::Error("initial DeviceConnected was not confirmed".into()))?;

    // 2. Route generation sync propagates into telemetry requests.
    let route_v2 = RouteGeneration::initial()
        .checked_next()
        .ok_or(NGError::DataAdmission)?;
    actor.sync_route_generation(route_v2)?;
    assert!(actor.send_snapshot(&snapshot(1, 100))?);
    let old_session_delivery = next(&mut submitted).await;
    assert!(matches!(
        old_session_delivery.request.data.view(),
        DeliveryView::Telemetry(_)
    ));
    assert_eq!(
        old_session_delivery.request.fencing.app_instance_id,
        instance_id
    );
    assert_eq!(
        old_session_delivery
            .request
            .fencing
            .sink_session_generation
            .get(),
        1
    );
    assert_eq!(
        old_session_delivery.request.fencing.route_generation,
        route_v2
    );
    assert_eq!(
        old_session_delivery.request.fencing.repair_generation.get(),
        1
    );

    // 3. Reconnect advances sink_session_generation and repair_generation.
    state.observe(&ConnectionState::now(Phase::Disconnected, 1));
    state.observe(&ConnectionState::now(Phase::Connected, 2));
    assert!(actor.send_snapshot(&snapshot(2, 200))?);

    // Lifecycle replay must precede the new session's telemetry replay.
    let replayed_connect = next(&mut submitted).await;
    assert!(matches!(
        replayed_connect.request.data.view(),
        DeliveryView::DeviceConnected(_)
    ));
    assert_eq!(
        replayed_connect
            .request
            .fencing
            .sink_session_generation
            .get(),
        2
    );
    assert_eq!(replayed_connect.request.fencing.repair_generation.get(), 2);
    replayed_connect
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));

    assert!(timeout(Duration::from_millis(40), submitted.recv())
        .await
        .is_err());
    // 4. Late ACK from old session cannot clear the new session's pending revision.
    old_session_delivery
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    let new_session_delivery = next(&mut submitted).await;
    assert_eq!(
        new_session_delivery.request.fencing.app_instance_id,
        instance_id
    );
    assert_eq!(
        new_session_delivery
            .request
            .fencing
            .sink_session_generation
            .get(),
        2
    );
    assert_eq!(
        new_session_delivery.request.fencing.route_generation,
        route_v2
    );
    assert_eq!(
        new_session_delivery.request.fencing.repair_generation.get(),
        2
    );

    time::sleep(Duration::from_millis(40)).await;
    let during_pending = actor.queue_quota_snapshot().ok_or(NGError::DataAdmission)?;
    assert!(during_pending.progress.has_pending_work);
    assert_eq!(during_pending.progress.completions.broker_acknowledged.0, 2);

    // 5. Completing the new session's own attempt confirms and clears pending work.
    new_session_delivery
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    timeout(Duration::from_secs(1), async {
        loop {
            if let Some(view) = actor.queue_quota_snapshot() {
                if !view.progress.has_pending_work
                    && view.progress.completions.broker_acknowledged.0 == 3
                {
                    break;
                }
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| NGError::Error("new session confirmation did not clear dirty state".into()))?;
    actor.stop(None).await?;
    Ok(())
}

#[tokio::test]
async fn healthy_sink_continues_unblocked_while_degraded_sink_retries_and_revokes_independently(
) -> NGResult<()> {
    let healthy_budget = ByteBudget::try_new(1024 * 1024).map_err(|_| NGError::DataAdmission)?;
    let degraded_budget = ByteBudget::try_new(1024 * 1024).map_err(|_| NGError::DataAdmission)?;
    let policy = QueuePolicy {
        latest_capacity: 64,
        latest_max_bytes: 256 * 1024,
        delivery_max_in_flight: 4,
        reply_max_in_flight: 1,
        delivery_max_payload_bytes: 16 * 1024,
        delivery_timeout_ms: 2000,
        delivery_retry_ms: 25,
        ..QueuePolicy::default()
    };
    let (healthy_actor, mut healthy_rx, _healthy_state) =
        fixture_with_policy(healthy_budget, policy)?;
    let (degraded_actor, mut degraded_rx, degraded_state) =
        fixture_with_policy(degraded_budget, policy)?;
    healthy_actor.start().await?;
    degraded_actor.start().await?;

    let connected = Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
        device_id: 7,
        device_name: "isolated-dev".into(),
        device_type: "sensor".into(),
    }));
    healthy_actor.try_send_data_immediate(Arc::clone(&connected))?;
    degraded_actor.try_send_data_immediate(Arc::clone(&connected))?;
    next(&mut healthy_rx)
        .await
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    next(&mut degraded_rx)
        .await
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));

    // Fan out one shared CanonicalSampleBatch across both sinks; hold degraded_sink in-flight
    // (simulating a delayed/stalled sink) while healthy_sink receives revisions 1..=4 continuously.
    let batch1 = snapshot_for(7, "isolated-dev", 1, 10);
    assert!(healthy_actor.send_snapshot(&batch1)?);
    assert!(degraded_actor.send_snapshot(&batch1)?);

    let healthy_d1 = next(&mut healthy_rx).await;
    let degraded_stalled = next(&mut degraded_rx).await;
    healthy_d1
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));

    for rev in 2..=4u64 {
        let batch = snapshot_for(7, "isolated-dev", rev, (rev as i64) * 10);
        // Both sinks share the exact same Arc<CanonicalPointEntry> without cloning point samples.
        assert!(healthy_actor.send_snapshot(&batch)?);
        assert!(degraded_actor.send_snapshot(&batch)?);

        let delivered = next(&mut healthy_rx).await;
        match delivered.request.data.view() {
            DeliveryView::Telemetry(t) => {
                assert_eq!(t.values.len(), 1);
                assert!(matches!(
                    t.values.get(0).and_then(|s| s.value),
                    Some(BorrowedValue::Int64(v)) if v == (rev as i64) * 10
                ));
            }
            other => panic!("expected telemetry on healthy sink, got {other:?}"),
        }
        delivered
            .completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    }

    // Healthy sink has completely drained its backlog (zero pending work, 5 confirmations).
    timeout(Duration::from_secs(1), async {
        loop {
            if let Some(view) = healthy_actor.queue_quota_snapshot() {
                if !view.progress.has_pending_work
                    && view.progress.completions.broker_acknowledged.0 == 5
                {
                    break;
                }
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| NGError::Error("healthy sink did not confirm all revisions".into()))?;

    // Degraded sink fails rev 1 transiently -> only degraded sink retries latest coalesced rev 4!
    degraded_stalled
        .completion
        .complete(Err(DeliveryError::Transient("broker busy".into())));
    let degraded_retry = next(&mut degraded_rx).await;
    match degraded_retry.request.data.view() {
        DeliveryView::Telemetry(t) => {
            assert!(matches!(
                t.values.get(0).and_then(|s| s.value),
                Some(BorrowedValue::Int64(40))
            ));
        }
        other => panic!("expected latest coalesced telemetry rev 4 on retry, got {other:?}"),
    }

    // Disconnect + reconnect replays lifecycle barrier before latest rev 4 on degraded sink alone.
    degraded_state.observe(&ConnectionState::now(Phase::Disconnected, 1));
    degraded_state.observe(&ConnectionState::now(Phase::Connected, 2));
    let replayed_connect = next(&mut degraded_rx).await;
    assert!(matches!(
        replayed_connect.request.data.view(),
        DeliveryView::DeviceConnected(_)
    ));
    replayed_connect
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    assert!(timeout(Duration::from_millis(40), degraded_rx.recv())
        .await
        .is_err());
    // Late ACK from session 1 must NOT confirm session 2's replayed rev 4.
    degraded_retry
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    let replayed_rev4 = next(&mut degraded_rx).await;
    assert_eq!(
        replayed_rev4.request.fencing.sink_session_generation.get(),
        2
    );

    time::sleep(Duration::from_millis(30)).await;
    assert!(
        degraded_actor
            .queue_quota_snapshot()
            .ok_or(NGError::DataAdmission)?
            .progress
            .has_pending_work
    );

    // Revoking device 7 from degraded sink clears pending work and fences the in-flight attempt.
    let revoked_route = RouteGeneration::from_raw(2).ok_or(NGError::DataAdmission)?;
    degraded_actor.revoke_scope(revoked_route, |device_id| device_id != 7)?;
    replayed_rev4
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    timeout(Duration::from_secs(1), async {
        loop {
            if let Some(view) = degraded_actor.queue_quota_snapshot() {
                if !view.progress.has_pending_work {
                    break;
                }
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| NGError::Error("scope revocation did not clear pending state".into()))?;
    // Healthy sink remains unaffected.
    assert_eq!(
        healthy_actor
            .queue_quota_snapshot()
            .ok_or(NGError::DataAdmission)?
            .progress
            .completions
            .broker_acknowledged
            .0,
        5
    );

    healthy_actor.stop(None).await?;
    degraded_actor.stop(None).await?;
    Ok(())
}

/// Keep all external wake sources fixed while a later arrival is already due.
#[tokio::test]
async fn event_owners_and_full_windows_do_not_arm_an_unschedulable_timer() -> NGResult<()> {
    for maximum in [2u32, 4] {
        let (mut actor, mut submitted, _state) = fixture_with_policy(
            HostBudget::try_new(4 * 1024 * 1024)?,
            QueuePolicy {
                delivery_max_in_flight: maximum,
                reply_max_in_flight: 1,
                delivery_timeout_ms: 200,
                delivery_retry_ms: 1000,
                delivery_max_payload_bytes: 16384,
                latest_max_bytes: 262144,
                ..Default::default()
            },
        )?;
        let activity = TaskActivity::observe(&mut actor);
        actor.start().await?;
        let alarm = |device| {
            Arc::new(NorthwardData::Alarm(AlarmData::new(
                device,
                format!("device-{device}"),
                "state".into(),
                AlarmSeverity::Info,
                "edge".into(),
            )))
        };
        assert!(actor.send_data(alarm(7)).await?);
        let first = next(&mut submitted).await;
        assert!(actor.send_data(alarm(7)).await?);
        assert!(actor.send_data(alarm(8)).await?);
        if maximum > 2 {
            let independent = next(&mut submitted).await;
            assert_eq!(independent.request.data.view().device_id(), 8);
            independent
                .completion
                .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        }
        assert!(
            actor
                .send_data(Arc::new(NorthwardData::RpcResponse(
                    ClientRpcResponse::success(
                        "independent".into(),
                        TargetType::SubDevice,
                        7,
                        Some("device-7".into()),
                        serde_json::json!({"ok":true})
                    )
                )))
                .await?
        );
        let reply = next(&mut submitted).await;
        assert!(matches!(
            reply.request.data.view(),
            DeliveryView::RpcResponse(_)
        ));
        reply
            .completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        timeout(Duration::from_secs(2), async {
            while !actor.queue_quota_snapshot().is_some_and(|q| {
                q.retention.reply_slots.used.0 == 0
                    && q.progress.completions.broker_acknowledged.0 == 1 + u64::from(maximum > 2)
            }) {
                task::yield_now().await;
            }
        })
        .await
        .expect("reply and unfenced device confirmations");
        let baseline = activity.polls();
        time::sleep(Duration::from_millis(100)).await;
        let held = activity.polls() - baseline;
        assert!(submitted.try_recv().is_err());
        first
            .completion
            .complete(Err(DeliveryError::PayloadRejected(
                "invalid original event".into(),
            )));
        if maximum == 2 {
            let independent = next(&mut submitted).await;
            assert_eq!(independent.request.data.view().device_id(), 8);
            independent
                .completion
                .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        }
        timeout(Duration::from_secs(2), async {
            while activity.polls() == baseline
                || !actor.queue_quota_snapshot().is_some_and(|q| {
                    q.progress.completions.broker_acknowledged.0 == 2
                        && q.retention.ordinary_events.used.0 == 2
                })
            {
                task::yield_now().await;
            }
        })
        .await
        .expect("rejected head retained while independent confirmations complete");
        let baseline = activity.polls();
        time::sleep(Duration::from_millis(100)).await;
        let blocked = activity.polls() - baseline;
        assert!(submitted.try_recv().is_err());
        actor.stop(None).await?;
        assert_eq!((held, blocked), (0, 0));
    }
    Ok(())
}

#[tokio::test]
async fn late_owner_keeps_original_revision_exclusive_until_terminal_across_session_change(
) -> NGResult<()> {
    let (actor, mut submitted, state) = fixture_with_policy(
        HostBudget::try_new(4 * 1024 * 1024)?,
        QueuePolicy {
            delivery_max_in_flight: 4,
            reply_max_in_flight: 1,
            delivery_timeout_ms: 200,
            delivery_retry_ms: 1000,
            delivery_max_payload_bytes: 16384,
            latest_max_bytes: 262144,
            ..Default::default()
        },
    )?;
    actor.start().await?;
    assert!(actor.send_snapshot(&snapshot(1, 100))?);
    let first = next(&mut submitted).await;
    time::sleep(Duration::from_millis(250)).await;
    assert!(first.request.deadline <= StdTimeInstant::now());
    state.observe(&ConnectionState::now(Phase::Disconnected, 1));
    state.observe(&ConnectionState::now(Phase::Connected, 2));
    assert!(actor.send_snapshot(&snapshot(2, 200))?);
    let early = timeout(Duration::from_millis(1750), submitted.recv()).await;
    assert!(
        early.is_err(),
        "old owner was still alive when the replacement was submitted"
    );
    first
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    let next = next(&mut submitted).await;
    assert_eq!(next.request.fencing.sink_session_generation.get(), 2);
    assert_ne!(first.request.delivery_id, next.request.delivery_id);
    assert_eq!(
        actor
            .queue_quota_snapshot()
            .ok_or(NGError::DataAdmission)?
            .progress
            .completions
            .broker_acknowledged
            .0,
        0
    );
    next.completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    actor.stop(None).await?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GateInterruption {
    None,
    Shutdown,
    Deadline,
    RevokedRoute,
    LostCoverage,
    HotUpdate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeliveryGap {
    ShutdownBeforeAdmission,
    FirstAnnouncementContended,
    ContendedAdmission,
    AnnouncementBackpressure,
    RearmedWithWaitingSibling,
    WriterContention,
    FirstSubmission,
    Retry,
    Repaired,
    NewCurrent,
    HotUpdates,
    Waiting(GateInterruption),
}

#[tokio::test]
async fn rearmed_device_yields_the_next_free_repair_slot_to_its_waiting_sibling(
) -> Result<(), Box<dyn StdError>> {
    delivery_gap(DeliveryGap::RearmedWithWaitingSibling).await
}

#[tokio::test]
async fn shutdown_withdraws_unissued_selection_before_plugin_admission(
) -> Result<(), Box<dyn StdError>> {
    delivery_gap(DeliveryGap::ShutdownBeforeAdmission).await
}

#[tokio::test]
async fn a_full_event_slot_does_not_spin_or_strand_the_first_announcement(
) -> Result<(), Box<dyn StdError>> {
    delivery_gap(DeliveryGap::AnnouncementBackpressure).await
}

#[tokio::test]
async fn contended_first_observation_announces_and_delivers_without_another_sample(
) -> Result<(), Box<dyn StdError>> {
    delivery_gap(DeliveryGap::FirstAnnouncementContended).await
}

#[tokio::test]
async fn a_busy_sender_does_not_block_admission_of_a_contended_revision(
) -> Result<(), Box<dyn StdError>> {
    delivery_gap(DeliveryGap::ContendedAdmission).await
}

#[tokio::test]
async fn pre_submit_contention_keeps_one_selection_and_rechecks_retirement(
) -> Result<(), Box<dyn StdError>> {
    for interrupt in [
        GateInterruption::None,
        GateInterruption::HotUpdate,
        GateInterruption::Shutdown,
        GateInterruption::Deadline,
        GateInterruption::RevokedRoute,
        GateInterruption::LostCoverage,
    ] {
        delivery_gap(DeliveryGap::Waiting(interrupt)).await?;
    }
    Ok(())
}

#[tokio::test]
async fn delivery_gap_defers_contention_without_forgetting_b() -> Result<(), Box<dyn StdError>> {
    delivery_gap(DeliveryGap::WriterContention).await
}

impl AppActor {
    /// Inspect the selected source revision while an independent relay holds its ACK.
    pub(in crate::northward) fn selected_sample(
        &self,
        device: i32,
        point: i32,
        revision: u64,
        value: NGValue,
    ) -> Result<Uuid, Box<dyn StdError>> {
        let ledger = self.buffer_queue.ledger.lock().map_err(|_| poisoned())?;
        let id = ledger.selected_attempt().ok_or("no selected sample")?;
        let fencing = ledger.current_fencing().ok_or("no current fencing")?;
        let selected = ledger.pending_selection(id, fencing).ok_or("wrong fence")?;
        let [entry] = selected.entries.as_slice() else {
            return Err("expected one selected sample".into());
        };
        assert_eq!((entry.device_id, entry.sample.point_id), (device, point));
        assert_eq!(entry.token.semantic, revision);
        assert_eq!(entry.sample.value, Some(value));
        Ok(id)
    }

    /// Pin the registry shard only after source installation. The worker must
    /// own a selection, but the last host gate cannot authorize that attempt.
    /// Return the withdrawn identity for comparison with earlier deliveries.
    pub(in crate::northward) async fn stop_before_admission(
        &self,
        manager: &NGNorthwardManager,
        batch: &CanonicalSampleBatch,
    ) -> Result<Uuid, Box<dyn StdError>> {
        let route = manager.router.app_route_generation(self.app_id);
        let shard = manager
            .app_actors
            .get_mut(&self.app_id)
            .ok_or("missing actor")?;
        assert!(self.offer_snapshot(manager, route, batch));
        let id = timeout(Duration::from_secs(1), async {
            loop {
                if let Some(id) = self
                    .buffer_queue
                    .ledger
                    .lock()
                    .map_err(|_| poisoned())?
                    .selected_attempt()
                {
                    return Ok::<_, Box<dyn StdError>>(id);
                }
                task::yield_now().await;
            }
        })
        .await??;
        {
            let ledger = self.buffer_queue.ledger.lock().map_err(|_| poisoned())?;
            let fencing = ledger.current_fencing().ok_or("no current fence")?;
            let selected = ledger
                .pending_selection(id, fencing)
                .ok_or("lost selection")?;
            assert_eq!(selected.entries.len(), batch.entries.len());
            for (actual, expected) in selected.entries.iter().zip(batch.entries.iter()) {
                assert!(Arc::ptr_eq(actual, expected));
            }
        }
        self.fence_deliveries(None);
        timeout(Duration::from_secs(1), async {
            while !self.data_tx.is_closed() {
                task::yield_now().await;
            }
        })
        .await?;
        drop(shard);
        let stopped = self.stop(None).await;
        let drain = self.delivery_drain();
        stopped?;
        assert_eq!(drain, DeliveryDrain::default());
        assert_eq!(self.state(), AppActorState::Stopped);
        assert!(self.tasks.lock().await.is_empty());
        assert_eq!(
            self.buffer_queue
                .ledger
                .lock()
                .map_err(|_| poisoned())?
                .quota_retention()
                .ordinary_bytes
                .used
                .0,
            0
        );
        Ok(id)
    }

    /// Hold the real selection lock for the first poll, then let exactly
    /// this encoded operation proceed to the independent QoS 1 relay.
    pub(in crate::northward) async fn verify_contended_delivery(
        &self,
        manager: &NGNorthwardManager,
        batch: &CanonicalSampleBatch,
        seen: &Path,
        release: &Path,
    ) -> Result<(), Box<dyn StdError>> {
        let guard = Submission::Latest {
            app_id: self.app_id,
            manager: self.manager.clone().ok_or("missing delivery owner")?,
        };
        let route = manager.router.app_route_generation(self.app_id);
        let ledger = || self.buffer_queue.ledger.lock().map_err(|_| poisoned());
        let (mut delivery, id, fencing) = {
            let mut active = ledger()?;
            assert_eq!(
                manager.admit_snapshot(self.app_id, route, batch, &mut active),
                SnapshotAdmission::Admitted
            );
            let request = active
                .next_attempt(Instant::now())
                .ok_or("no native selection")?;
            let id = request.delivery_id;
            let fencing = request.fencing;
            let mut delivery = Box::pin(await_delivery(self.plugin.clone(), request, guard));
            let first = Future::poll(delivery.as_mut(), &mut Context::from_waker(Waker::noop()));
            assert!(
                first.is_pending(),
                "native admission lost on ledger contention: {first:?}"
            );
            assert!(!seen.exists());
            let selected = active
                .pending_selection(id, fencing)
                .ok_or("ticket detached")?;
            assert_eq!(selected.entries.len(), batch.entries.len());
            for point in &selected.entries {
                assert!(batch.entries.iter().any(|item| Arc::ptr_eq(item, point)));
            }
            assert!(active.next_retry_deadline().is_none());
            (delivery, id, fencing)
        };
        tokio::select! {
            early = delivery.as_mut() => return Err(format!("completed before held PUBACK: {early:?}").into()),
            observed = timeout(Duration::from_secs(6), async {
                while !seen.is_file() { time::sleep(Duration::from_millis(5)).await; }
            }) => observed?,
        }
        assert!(timeout(Duration::from_millis(150), delivery.as_mut())
            .await
            .is_err());
        {
            let mut active = ledger()?;
            assert!(active.pending_selection(id, fencing).is_some());
            assert!(active.next_attempt(Instant::now()).is_none());
            assert!(active.next_retry_deadline().is_none());
        }
        let before = self.queue_quota_snapshot().ok_or("no pre-ack quota")?;
        assert!(before.progress.has_pending_work);
        assert_eq!(before.progress.completions.broker_acknowledged.0, 0);
        let packet = u16::from_be_bytes(
            fs::read(seen)
                .await?
                .try_into()
                .map_err(|_| "bad packet length")?,
        );
        assert_ne!(packet, 0, "QoS 1 publish requires a packet identifier");
        fs::write(release, b"release\n").await?;
        let result = timeout(Duration::from_secs(5), delivery).await?;
        let receipt = result.as_ref().map_err(|e| e.to_string())?;
        assert_eq!(receipt.delivery_id, id);
        assert_eq!(
            receipt.confirmation,
            DeliveryConfirmation::BrokerAcknowledged
        );
        let mut active = ledger()?;
        assert_eq!(
            active.complete(id, fencing, &result, Instant::now()),
            CompletionOutcome::Confirmed
        );
        assert_eq!(
            active.complete(id, fencing, &result, Instant::now()),
            CompletionOutcome::Obsolete
        );
        assert!(active
            .next_attempt(Instant::now() + Duration::from_secs(3))
            .is_none());
        assert!(active.next_retry_deadline().is_none());
        drop(active);
        let after = self.queue_quota_snapshot().ok_or("no post-ack quota")?;
        assert!(!after.progress.has_pending_work);
        assert_eq!(after.progress.completions.broker_acknowledged.0, 1);
        Ok(())
    }
}

#[tokio::test]
async fn delivery_gap_before_first_submission() -> Result<(), Box<dyn StdError>> {
    delivery_gap(DeliveryGap::FirstSubmission).await
}

#[tokio::test]
async fn delivery_gap_before_retry() -> Result<(), Box<dyn StdError>> {
    delivery_gap(DeliveryGap::Retry).await
}

#[tokio::test]
async fn delivery_gap_before_submission_after_repair() -> Result<(), Box<dyn StdError>> {
    delivery_gap(DeliveryGap::Repaired).await
}

#[tokio::test]
async fn delivery_gap_before_submission_after_new_current() -> Result<(), Box<dyn StdError>> {
    delivery_gap(DeliveryGap::NewCurrent).await
}

#[tokio::test]
async fn delivery_gap_ordinary_hot_updates_allow_in_order_progress() -> Result<(), Box<dyn StdError>>
{
    delivery_gap(DeliveryGap::HotUpdates).await
}

/// Hold the destination ledger only for the original offer. Use the new
/// payload's retained bytes and unchanged ACK count to witness admission
/// independently of the later send or any successor.
async fn offer_while_receipt_is_pending(
    actor: &AppActor,
    manager: &NGNorthwardManager,
    previous: &CanonicalSampleBatch,
    replacement: Arc<CanonicalSampleBatch>,
) -> Result<bool, Box<dyn StdError>> {
    let [old] = previous.entries.as_ref() else {
        return Err("expected one original point".into());
    };
    let [new] = replacement.entries.as_ref() else {
        return Err("expected one replacement point".into());
    };
    assert_eq!(old.point_key, new.point_key);
    let cost = new
        .encoded_bytes()
        .checked_sub(old.encoded_bytes())
        .filter(|bytes| *bytes != 0)
        .ok_or("expected distinguishable retained sizes")?;
    let before = actor.queue_quota_snapshot().ok_or("queue not observable")?;
    let expected = before.retention.ordinary_bytes.used.0 + u64::try_from(cost)?;
    let confirmed = before.progress.completions.broker_acknowledged;
    let admissions = actor.snapshot_admissions()?;
    {
        let _guard = actor.buffer_queue.ledger.lock().map_err(|_| poisoned())?;
        assert!(!manager.route_canonical_batch(&replacement));
    }
    let shared = Arc::downgrade(&replacement);
    drop(replacement);
    assert!(shared.upgrade().is_none());
    let retained = timeout(Duration::from_secs(1), async {
        loop {
            if actor.queue_quota_snapshot().is_some_and(|q| {
                q.retention.ordinary_bytes.used.0 == expected
                    && q.progress.completions.broker_acknowledged == confirmed
            }) {
                break;
            }
            task::yield_now().await;
        }
    })
    .await;
    Ok(retained.is_ok() && actor.snapshot_admissions()? == admissions + 1)
}

async fn delivery_gap(scenario: DeliveryGap) -> Result<(), Box<dyn StdError>> {
    let memory = ByteBudget::try_new(ByteBudget::control_bytes()? + 1024 * 1024)?;
    let source = Fixture::delivery_source(&memory)?;
    let southward = Arc::new(source.manager.clone());
    let store = source.ingress.require_state_store()?;
    let directory = tempfile::tempdir()?;
    let repository = InstalledSqlite::open_at(&directory.path().join("extension.sqlite")).await?;
    let manager = NGNorthwardManager::new(
        Arc::default(),
        Arc::clone(&southward.metrics_hub),
        Arc::clone(&southward),
        repository.app_extensions(),
        Handle::current(),
        ExtensionStoreSettings::default(),
    )?;
    let (mut actor, mut submitted, _state) = if scenario == DeliveryGap::AnnouncementBackpressure {
        fixture_with_policy(
            manager.allocation_budget.clone(),
            QueuePolicy {
                capacity: 1,
                buffer_enabled: false,
                delivery_max_in_flight: 2,
                delivery_retry_ms: 50,
                ..QueuePolicy::default()
            },
        )?
    } else {
        fixture(manager.allocation_budget.clone())?
    };
    actor.manager = Some(Arc::downgrade(&manager));
    let actor = Arc::new(actor);
    manager.app_actors.insert(701, Arc::clone(&actor));
    if matches!(
        scenario,
        DeliveryGap::FirstAnnouncementContended
            | DeliveryGap::ShutdownBeforeAdmission
            | DeliveryGap::AnnouncementBackpressure
    ) {
        // Drain the initial sync before introducing the subscription. Startup
        // must not hide the loss of the sole dirty notification under test.
        actor.start().await?;
        timeout(Duration::from_secs(1), async {
            while actor.buffer_queue.sync_requested.load(Ordering::Acquire) {
                task::yield_now().await;
            }
        })
        .await?;
    }
    manager.router.update(SubscriptionInfo::new(
        &manager.allocation_budget,
        701,
        true,
        None,
        0,
    )?)?;
    let route = manager.router.app_route_generation(701);
    let mut batches = southward.take_pending_canonical_batches();
    batches.sort_by_key(|b| b.device_id);
    let [a, b] = batches.as_slice() else {
        return Err("expected A,B".into());
    };
    let time = Instant::now();
    let ledger = || actor.buffer_queue.ledger.lock().map_err(|_| poisoned());
    if scenario == DeliveryGap::RearmedWithWaitingSibling {
        {
            let mut active = ledger()?;
            active.set_route_generation(route, time);
            for batch in [a, b] {
                active.set_announcement(
                    batch.device_id,
                    batch.entries[0].device_key,
                    store.connected_source.load().as_deref().copied(),
                );
            }
            active.mark_repair_device(10);
        }
        actor.start().await?;
        let mut order = Vec::new();
        for turn in 0..3 {
            let ticket = next(&mut submitted).await;
            let DeliveryView::Telemetry(data) = ticket.request.data.view() else {
                return Err("unexpected event in repair queue".into());
            };
            let Some(BorrowedValue::Int32(value)) = data.values.get(0).and_then(|v| v.value) else {
                return Err("missing repaired sample".into());
            };
            order.push((data.device_id, value));
            if turn == 0 {
                // Only the previously requested second pass may see this change.
                source.deliver_update(18)?;
            }
            ticket
                .completion
                .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        }
        actor.stop(None).await?;
        assert!(submitted.try_recv().is_err());
        assert_eq!(order, [(10, 17), (11, 19), (10, 18)]);
        return Ok(());
    }
    if matches!(
        scenario,
        DeliveryGap::FirstAnnouncementContended | DeliveryGap::AnnouncementBackpressure
    ) {
        actor.sync_route_generation(route)?;
        let held_event = if scenario == DeliveryGap::AnnouncementBackpressure {
            let alarm = Arc::new(NorthwardData::Alarm(AlarmData::new(
                8,
                "test-device".into(),
                "fixture".into(),
                AlarmSeverity::Info,
                "held".into(),
            )));
            assert!(actor.send_data(alarm).await?);
            Some(next(&mut submitted).await)
        } else {
            None
        };
        let start = StdTimeInstant::now();
        {
            let held = ledger()?;
            assert!(!manager.route_canonical_batch(a));
            assert!(actor.buffer_queue.contended.pending());
            assert_eq!(held.repair_count(), 0);
        }
        let mut observed = None;
        if let Some(event) = held_event {
            time::sleep(Duration::from_millis(125)).await;
            let refused = ledger()?.quota_retention().refusals.ordinary_events.0;
            let periods =
                start.elapsed().as_millis() / u128::from(actor.queue_policy.delivery_retry_ms);
            observed = Some((refused, periods));
            event
                .completion
                .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        }
        let expected = if observed.is_some() { 3 } else { 2 };
        let received = timeout(Duration::from_secs(2), async {
            let connect = submitted.recv().await.ok_or("missing connect")?;
            assert!(matches!(connect.request.data.view(), DeliveryView::DeviceConnected(d) if d.device_id == 10));
            connect.completion.complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
            let data = submitted.recv().await.ok_or("missing telemetry")?;
            assert!(matches!(data.request.data.view(), DeliveryView::Telemetry(d)
                if d.device_id == 10 && d.values.len() == 1 &&
                    matches!(d.values.get(0).and_then(|s| s.value), Some(BorrowedValue::Int32(17)))));
            data.completion.complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
            while !actor.queue_quota_snapshot().is_some_and(|s|
                !s.progress.has_pending_work && s.progress.completions.broker_acknowledged.0 == expected) {
                task::yield_now().await;
            }
            Ok::<_, Box<dyn StdError>>(())
        }).await;
        actor.stop(None).await?;
        received??;
        assert!(submitted.try_recv().is_err());
        if let Some((refused, periods)) = observed {
            assert!(
                refused > 0 && u128::from(refused) <= periods + 1,
                "{refused} refusals in {periods} retry periods"
            );
        }
        return Ok(());
    }
    if scenario == DeliveryGap::ShutdownBeforeAdmission {
        {
            let mut active = ledger()?;
            active.set_route_generation(route, time);
            active.set_announcement(
                10,
                a.entries[0].device_key,
                store.connected_source.load().as_deref().copied(),
            );
            let cursor = active.next_repair().ok_or("missing initial cursor")?;
            active.finish_repair(cursor, None, SnapshotAdmission::Admitted);
        }
        let withdrawn = actor.stop_before_admission(&manager, a).await?;
        assert!(!withdrawn.is_nil());
        assert!(submitted.try_recv().is_err());
        return Ok(());
    }
    {
        let mut active = ledger()?;
        active.set_route_generation(route, time);
        for batch in [a, b] {
            active.set_announcement(
                batch.device_id,
                batch.entries[0].device_key,
                store.connected_source.load().as_deref().copied(),
            );
        }
        assert_eq!(
            manager.admit_snapshot(701, route, a, &mut active),
            SnapshotAdmission::Admitted
        );
        if scenario == DeliveryGap::ContendedAdmission {
            // The announcement is already installed. Only the offered revision
            // below may create new work for this device.
            while let Some(position) = active.next_repair() {
                active.finish_repair(position, None, SnapshotAdmission::Admitted);
            }
        }
    }
    if scenario == DeliveryGap::ContendedAdmission {
        actor.start().await?;
        let held = next(&mut submitted).await;
        source.deliver_update(180_000)?;
        let revision = southward
            .take_pending_canonical_batches()
            .pop()
            .ok_or("missing contended revision")?;
        let admitted = offer_while_receipt_is_pending(&actor, &manager, a, revision).await?;
        assert!(submitted.try_recv().is_err());
        source.deliver_update(19)?;
        let successor = southward
            .take_pending_canonical_batches()
            .pop()
            .ok_or("missing successor")?;
        assert!(manager.route_canonical_batch(&successor));
        held.completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        let last = next(&mut submitted).await;
        assert!(
            matches!(last.request.data.view(), DeliveryView::Telemetry(value)
            if value.device_id == 10 && matches!(value.values.get(0).and_then(|s| s.value), Some(BorrowedValue::Int32(19))))
        );
        last.completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        actor.stop(None).await?;
        assert!(submitted.try_recv().is_err());
        assert_eq!(ledger()?.quota_retention().ordinary_bytes.used.0, 0);
        assert!(
            admitted,
            "contended revision was never admitted before its successor"
        );
        return Ok(());
    }
    let guard = || Submission::Latest {
        app_id: 701,
        manager: Arc::downgrade(&manager),
    };
    if let DeliveryGap::Waiting(interrupt) = scenario {
        let mut request = ledger()?.next_attempt(time).ok_or("missing selection")?;
        let id = request.delivery_id;
        let fencing = request.fencing;
        if interrupt == GateInterruption::Deadline {
            request.deadline = Instant::now() + Duration::from_millis(20);
        }
        let mut operation = pin::pin!(await_delivery(actor.plugin.clone(), request, guard()));
        {
            let mut held = ledger()?;
            let first = Future::poll(operation.as_mut(), &mut Context::from_waker(Waker::noop()));
            assert!(submitted.try_recv().is_err());
            if let Poll::Ready(outcome) = first {
                let now = Instant::now();
                let status = held.complete(id, fencing, &outcome, now);
                let next = held
                    .next_retry_deadline()
                    .and_then(|due| held.next_attempt(due));
                let retried = next.and_then(|req| {
                    held.pending_selection(req.delivery_id, req.fencing)
                        .map(|s| (req.delivery_id, Arc::ptr_eq(&s.context, &a.entries[0])))
                });
                return Err(format!("contended selection {id} lost its owner: {outcome:?} {status:?}, retry and same revision={retried:?}").into());
            }
            assert!(held.pending_selection(id, fencing).is_some());
            assert!(held.next_attempt(Instant::now()).is_none());
            assert!(held.next_retry_deadline().is_none());
        }
        let mut pin = None;
        match interrupt {
            GateInterruption::None => {}
            GateInterruption::HotUpdate => source.deliver_update(18)?,
            GateInterruption::Shutdown => actor.shutdown_token.cancel(),
            GateInterruption::Deadline => time::sleep(Duration::from_millis(25)).await,
            GateInterruption::RevokedRoute => manager.router.remove(701),
            GateInterruption::LostCoverage => {
                pin = Some(
                    memory
                        .reserve(memory.limit() - memory.used_bytes())
                        .ok_or("loss pin")?,
                );
                assert!(store
                    .apply_freshness_where(Freshness::Stale, Utc::now(), |slot| slot.meta.point_id
                        == 7)
                    .is_err());
                assert!(store.has_pending_loss());
            }
        }
        let deliver = matches!(
            interrupt,
            GateInterruption::None | GateInterruption::HotUpdate
        );
        let outcome = if deliver {
            let (receipt, ()) = tokio::join!(operation.as_mut(), async {
                let message = next(&mut submitted).await;
                assert_eq!(message.request.delivery_id, id);
                assert_eq!(message.request.fencing, fencing);
                message
                    .completion
                    .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
            });
            assert!(receipt.is_ok());
            receipt
        } else {
            let rejected = timeout(Duration::from_millis(100), operation.as_mut()).await?;
            let failure = rejected
                .as_ref()
                .err()
                .ok_or("old selection was submitted")?;
            assert_eq!(
                failure.error,
                if interrupt == GateInterruption::Deadline {
                    DeliveryError::TimedOut
                } else {
                    DeliveryError::Cancelled
                }
            );
            rejected
        };
        drop(pin);
        let mut state = ledger()?;
        let status = state.complete(id, fencing, &outcome, Instant::now());
        assert!(state.pending_selection(id, fencing).is_none());
        assert!(submitted.try_recv().is_err());
        if deliver {
            assert_eq!(status, CompletionOutcome::Confirmed);
            assert!(state.next_retry_deadline().is_none());
            assert!(state
                .next_attempt(Instant::now() + Duration::from_secs(3))
                .is_none());
        }
        return Ok(());
    }
    if scenario == DeliveryGap::Retry {
        let mut active = ledger()?;
        let attempt = active.next_attempt(time).ok_or("first selection")?;
        drop(active);
        assert!(guard().check(attempt.delivery_id, attempt.fencing) == Some(true));
        ledger()?.complete(
            attempt.delivery_id,
            attempt.fencing,
            &Err(DeliveryError::Disconnected.into()),
            time,
        );
    }
    if scenario == DeliveryGap::HotUpdates {
        for next_value in 18..=50 {
            let request = ledger()?
                .next_attempt(Instant::now())
                .ok_or("missing ordinary update")?;
            let id = request.delivery_id;
            let fencing = request.fencing;
            source.deliver_update(next_value)?;
            assert!(
                guard().check(id, fencing) == Some(true),
                "ordinary updates starved the frozen selection"
            );
            let result = Ok(DeliveryReceipt {
                delivery_id: id,
                confirmation: DeliveryConfirmation::BrokerAcknowledged,
            });
            assert_eq!(
                ledger()?.complete(id, fencing, &result, Instant::now()),
                CompletionOutcome::Confirmed
            );
            let latest = southward
                .take_pending_canonical_batches()
                .pop()
                .ok_or("incoming")?;
            let mut active = ledger()?;
            assert_eq!(
                manager.admit_snapshot(701, route, &latest, &mut active),
                SnapshotAdmission::Admitted
            );
        }
        return Ok(());
    }
    let mut pin = Some(
        memory
            .reserve(memory.limit() - memory.used_bytes())
            .ok_or("state pin")?,
    );
    assert!(store
        .apply_freshness_where(Freshness::Stale, Utc::now(), |view| view.meta.point_id == 7)
        .is_err());
    assert!(store.has_pending_loss());
    if scenario == DeliveryGap::WriterContention {
        let (stale, healthy) = {
            let mut active = ledger()?;
            let outcome =
                source.while_writer_held(|| manager.admit_snapshot(701, route, b, &mut active))?;
            assert_eq!(outcome, SnapshotAdmission::Deferred);
            assert_eq!(
                manager.admit_snapshot(701, route, b, &mut active),
                SnapshotAdmission::Admitted
            );
            let stale = active.next_attempt(time).ok_or("stale selection")?;
            let healthy = active.next_attempt(time).ok_or("healthy selection")?;
            let id = healthy.delivery_id;
            let fence = healthy.fencing;
            assert_eq!(
                active
                    .pending_selection(id, fence)
                    .ok_or("no selection")?
                    .context
                    .device_id,
                b.device_id
            );
            (stale, healthy)
        };
        let id = healthy.delivery_id;
        let fence = healthy.fencing;
        let mut ready = pin::pin!(await_delivery(actor.plugin.clone(), healthy, guard()));
        let first = source.while_writer_held(|| {
            Future::poll(ready.as_mut(), &mut Context::from_waker(Waker::noop()))
        })?;
        assert!(
            first.is_pending(),
            "healthy selection rejected while writer was busy: {first:?}"
        );
        assert!(submitted.try_recv().is_err());
        let (outcome, ()) = tokio::join!(ready.as_mut(), async {
            let message = next(&mut submitted).await;
            assert_eq!(message.request.delivery_id, id);
            message
                .completion
                .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        });
        assert_eq!(
            ledger()?.complete(id, fence, &outcome, Instant::now()),
            CompletionOutcome::Confirmed
        );
        let (old_id, old_fence) = (stale.delivery_id, stale.fencing);
        let failed = await_delivery(actor.plugin.clone(), stale, guard()).await;
        assert!(matches!(&failed,Err(e) if e.error==DeliveryError::Cancelled));
        ledger()?.complete(old_id, old_fence, &failed, Instant::now());
        assert!(submitted.try_recv().is_err());
        return Ok(());
    }
    let recovered = matches!(scenario, DeliveryGap::Repaired | DeliveryGap::NewCurrent);
    if recovered {
        drop(pin.take());
        store.repair_loss()?;
        if scenario == DeliveryGap::NewCurrent {
            source.deliver_update(17)?;
        }
    }
    let selected = ledger()?
        .next_attempt(time + Duration::from_millis(50))
        .ok_or("selection")?;
    let id = selected.delivery_id;
    let fencing = selected.fencing;
    let result = tokio::select! {
        result=await_delivery(actor.plugin.clone(),selected,guard())=>result,
        unexpected=submitted.recv()=>panic!("old Current submitted {} during {scenario:?}",unexpected.is_some()),
    };
    assert!(matches!(
        result,
        Err(DeliveryFailure {
            error: DeliveryError::Cancelled,
            ..
        })
    ));
    assert!(submitted.try_recv().is_err());
    let now = Instant::now();
    assert_eq!(
        ledger()?.complete(id, fencing, &result, now),
        CompletionOutcome::Retry
    );
    assert!(ledger()?.next_attempt(now).is_none());
    if !recovered {
        drop(pin.take());
        store.repair_loss()?;
    }
    let latest = southward
        .snapshot_fragment(10, 0, 64)?
        .and_then(|f| f.batch)
        .ok_or("repair")?;
    assert_eq!(
        latest.entries[0].sample.freshness,
        if scenario == DeliveryGap::NewCurrent {
            Freshness::Current
        } else {
            Freshness::Stale
        }
    );
    assert!(latest.entries[0].token.semantic > a.entries[0].token.semantic);
    {
        let mut active = ledger()?;
        assert_eq!(
            manager.admit_snapshot(701, route, a, &mut active),
            SnapshotAdmission::Deferred
        );
        assert_eq!(
            manager.admit_snapshot(701, route, &latest, &mut active),
            SnapshotAdmission::Admitted
        );
    }
    let new = ledger()?
        .next_attempt(Instant::now())
        .ok_or("replacement not admitted")?;
    let id = new.delivery_id;
    let fencing = new.fencing;
    let (result, ()) = tokio::join!(await_delivery(actor.plugin.clone(), new, guard()), async {
        let received = next(&mut submitted).await;
        assert_eq!(received.request.delivery_id, id);
        assert!(
            matches!(received.request.data.view(),DeliveryView::Telemetry(data) if data.values.get(0).is_some_and(|row|row.freshness==latest.entries[0].sample.freshness))
        );
        received
            .completion
            .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    });
    assert_eq!(
        ledger()?.complete(id, fencing, &result, Instant::now()),
        CompletionOutcome::Confirmed
    );
    assert_eq!(ledger()?.retry_timer_count(), 0);
    assert!(ledger()?
        .next_attempt(Instant::now() + Duration::from_secs(1))
        .is_none());
    assert!(submitted.try_recv().is_err());
    Ok(())
}

/// A owns the only latest slot. A second revision waits behind its real
/// receipt. B is already announced and has exactly one repair opportunity.
#[tokio::test]
async fn delivery_gap_full_window_repair_without_any_successor_sample(
) -> Result<(), Box<dyn StdError>> {
    let memory = ByteBudget::try_new(ByteBudget::control_bytes()? + 1024 * 1024)?;
    let base = memory.used_bytes();
    let source = Fixture::delivery_source(&memory)?;
    let southward = Arc::new(source.manager.clone());
    let store = source.ingress.require_state_store()?;
    let directory = tempfile::tempdir()?;
    let repository = InstalledSqlite::open_at(&directory.path().join("extension.sqlite")).await?;
    let manager = NGNorthwardManager::new(
        Arc::default(),
        Arc::clone(&southward.metrics_hub),
        Arc::clone(&southward),
        repository.app_extensions(),
        Handle::current(),
        ExtensionStoreSettings::default(),
    )?;
    let (mut actor, mut submitted, _state) = fixture(manager.allocation_budget.clone())?;
    actor.manager = Some(Arc::downgrade(&manager));
    let activity = TaskActivity::observe(&mut actor);
    let actor = Arc::new(actor);
    manager.app_actors.insert(701, Arc::clone(&actor));
    manager.router.update(SubscriptionInfo::new(
        &manager.allocation_budget,
        701,
        true,
        None,
        0,
    )?)?;
    let route = manager.router.app_route_generation(701);
    let mut batches = southward.take_pending_canonical_batches();
    batches.sort_by_key(|b| b.device_id);
    let [a, b] = batches.as_slice() else {
        return Err("expected A and B".into());
    };
    let ledger = || actor.buffer_queue.ledger.lock().map_err(|_| poisoned());
    {
        let mut active = ledger()?;
        active.set_route_generation(route, Instant::now());
        for batch in [a, b] {
            active.set_announcement(
                batch.device_id,
                batch.entries[0].device_key,
                store.connected_source.load().as_deref().copied(),
            );
            let job = active.next_repair().ok_or("initial announcement cursor")?;
            active.finish_repair(job, None, SnapshotAdmission::Admitted);
        }
        assert_eq!(
            manager.admit_snapshot(701, route, a, &mut active),
            SnapshotAdmission::Admitted
        );
        assert_eq!(active.repair_count(), 0);
    }
    actor.start().await?;
    let first = next(&mut submitted).await;
    assert!(
        matches!(first.request.data.view(),DeliveryView::Telemetry(d) if d.device_id==10 && matches!(d.values.get(0).and_then(|s|s.value),Some(BorrowedValue::Int32(17))))
    );
    source.deliver_update(18)?;
    let newest = southward
        .take_pending_canonical_batches()
        .pop()
        .ok_or("A2")?;
    assert!(manager.route_canonical_batch(&newest));
    let reader = store.load_full();
    let _ = source.bus.take_lifecycle_dirty();
    let forward = Forwarder::new();
    let failure = CancellationToken::new();
    let tasks = ProcessTasks::new(
        &manager.allocation_budget,
        Handle::current(),
        Uuid::new_v4(),
        8,
        failure.clone().into(),
    )?;
    forward
        .start(
            &tasks,
            Arc::clone(&manager),
            Arc::clone(&southward),
            Arc::clone(&source.bus),
        )
        .await?;
    let registry = tasks.registry.clone();
    let supervisor = tokio::spawn(async move { registry.drive().await });
    let pin = memory
        .reserve(memory.limit() - memory.used_bytes())
        .ok_or("pin")?;
    assert!(store
        .apply_freshness_where(Freshness::Stale, Utc::now(), |v| v.meta.point_id == 7)
        .is_err());
    assert!(store.has_pending_loss());
    ledger()?.mark_repair_device(11);
    actor.buffer_queue.notify.notify_one();
    first
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    let other = next(&mut submitted).await;
    assert!(
        matches!(other.request.data.view(),DeliveryView::Telemetry(d) if d.device_id==11 && matches!(d.values.get(0).and_then(|s|s.value),Some(BorrowedValue::Int32(19))))
    );
    other
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    let baseline = activity.polls();
    time::sleep(Duration::from_millis(175)).await;
    assert!(store.has_pending_loss());
    assert!(submitted.try_recv().is_err());
    let wakes = activity.polls() - baseline;
    assert!(wakes < 20, "unbounded timer retries: {wakes}");
    drop(pin);
    // No manager reads, repair calls, or additional samples may drive recovery.
    let recovered = next(&mut submitted).await;
    assert!(
        matches!(recovered.request.data.view(),DeliveryView::Telemetry(d) if d.device_id==10 && d.values.get(0).is_some_and(|s|s.freshness==Freshness::Stale && matches!(s.value,Some(BorrowedValue::Int32(18)))))
    );
    assert_ne!(recovered.request.delivery_id, first.request.delivery_id);
    recovered
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    assert!(!store.has_pending_loss());
    assert_eq!(
        reader
            .slot_by_point_id(7)
            .ok_or("old reader")?
            .slot
            .flags
            .freshness(),
        Freshness::Current
    );
    time::timeout(Duration::from_secs(1), async {
        loop {
            if actor.queue_quota_snapshot().is_some_and(|s| {
                !s.progress.has_pending_work && s.progress.completions.broker_acknowledged.0 == 3
            }) {
                break;
            }
            task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(ledger()?.retry_timer_count(), 0);
    assert_eq!(ledger()?.repair_count(), 0);
    time::timeout(Duration::from_secs(1), forward.finish()).await??;
    assert!(forward.watermark().await.is_some());
    tasks.registry.close();
    time::timeout(Duration::from_secs(1), supervisor).await???;
    assert!(!failure.is_cancelled());
    time::timeout(Duration::from_secs(1), actor.stop(None)).await??;
    assert!(submitted.try_recv().is_err());
    drop((
        actor, manager, source, store, southward, reader, newest, batches,
    ));
    assert_eq!(memory.used_bytes(), base);
    Ok(())
}

#[tokio::test]
async fn oversized_repair_slots_never_strand_deliverable_siblings() -> Result<(), Box<dyn StdError>>
{
    let mut missed = Vec::new();
    for (n, index) in [(2, 0), (3, 1), (3, 2)] {
        let source = Fixture::replay_source(n, Some(index), Southward::default())?;
        let southward = Arc::new(source.manager.clone());
        let store = source.ingress.require_state_store()?;
        let directory = tempfile::tempdir()?;
        let repository = InstalledSqlite::open_at(&directory.path().join("replay.sqlite")).await?;
        let manager = NGNorthwardManager::new(
            Arc::default(),
            Arc::clone(&southward.metrics_hub),
            Arc::clone(&southward),
            repository.app_extensions(),
            Handle::current(),
            ExtensionStoreSettings::default(),
        )?;
        let policy = QueuePolicy {
            delivery_max_in_flight: 2,
            delivery_max_payload_bytes: 64 * 1024,
            latest_max_bytes: 264 * 1024,
            delivery_retry_ms: 20,
            ..QueuePolicy::default()
        };
        policy.validate()?;
        let (mut actor, mut submitted, _state) =
            fixture_with_policy(manager.allocation_budget.clone(), policy)?;
        actor.manager = Some(Arc::downgrade(&manager));
        let activity = TaskActivity::observe(&mut actor);
        let actor = Arc::new(actor);
        manager.app_actors.insert(701, Arc::clone(&actor));
        manager.router.update(SubscriptionInfo::new(
            &manager.allocation_budget,
            701,
            false,
            Some(&[11]),
            0,
        )?)?;
        let route = manager.router.app_route_generation(701);
        let batch = southward
            .take_pending_canonical_batches()
            .pop()
            .ok_or("source")?;
        let large = 9 + i32::try_from(index)?;
        assert_eq!(batch.entries.len(), n);
        assert!(batch.entries[index].encoded_bytes() > 8192);
        assert!(batch
            .entries
            .iter()
            .filter(|p| p.sample.point_id != large)
            .all(|p| p.encoded_bytes() < 8192));
        let ledger = || actor.buffer_queue.ledger.lock().map_err(|_| poisoned());
        {
            let mut active = ledger()?;
            active.set_route_generation(route, Instant::now());
            assert_eq!(active.quota_retention().ordinary_bytes.limit.0, 8192);
            active.set_announcement(
                11,
                batch.entries[0].device_key,
                store.connected_source.load().as_deref().copied(),
            );
            assert_eq!(active.repair_count(), 1);
        }
        actor.start().await?;
        let mut delivered = Vec::new();
        while delivered.len() < n - 1 {
            let Ok(Some(ticket)) = timeout(Duration::from_millis(320), submitted.recv()).await
            else {
                break;
            };
            if let DeliveryView::DeviceConnected(info) = ticket.request.data.view() {
                assert_eq!(info.device_id, 11);
                ticket
                    .completion
                    .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
                continue;
            }
            let DeliveryView::Telemetry(data) = ticket.request.data.view() else {
                return Err("unexpected event".into());
            };
            assert_eq!(data.device_id, 11);
            delivered.extend(data.values.iter().map(|s| s.point_id));
            ticket
                .completion
                .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        }
        time::sleep(Duration::from_millis(85)).await;
        let before = actor.queue_quota_snapshot().ok_or("active sink")?;
        let refusals = ledger()?
            .quota_retention()
            .refusals
            .ordinary_retained_bytes
            .0;
        delivered.sort_unstable();
        let expected = (9..9 + i32::try_from(n)?)
            .filter(|&id| id != large)
            .collect::<Vec<_>>();
        if delivered != expected || refusals == 0 || !before.progress.has_pending_work {
            missed.push(index);
        } else {
            assert!(submitted.try_recv().is_err());
            assert_eq!(ledger()?.repair_count(), 0);
            let old_wakes = activity.polls();
            time::sleep(Duration::from_millis(60)).await;
            assert_eq!(activity.polls(), old_wakes);
            source.replace_large(large)?;
            let updated = southward
                .take_pending_canonical_batches()
                .pop()
                .ok_or("replacement")?;
            assert!(manager.route_canonical_batch(&updated));
            let replacement = next(&mut submitted).await;
            assert!(
                matches!(replacement.request.data.view(),DeliveryView::Telemetry(data) if data.values.len()==1 && data.values.get(0).is_some_and(|s|s.point_id==large))
            );
            replacement
                .completion
                .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
            time::sleep(Duration::from_millis(75)).await;
            assert!(submitted.try_recv().is_err());
            assert!(
                !actor
                    .queue_quota_snapshot()
                    .ok_or("missing progress")?
                    .progress
                    .has_pending_work
            );
        }
        actor.revoke_scope(route.checked_next().ok_or("route")?, |_| false)?;
        assert_eq!(ledger()?.repair_count(), 0);
        assert!(
            !actor
                .queue_quota_snapshot()
                .ok_or("retired scope")?
                .progress
                .has_pending_work
        );
        timeout(Duration::from_secs(2), actor.stop(None)).await??;
    }
    assert!(
        missed.is_empty(),
        "unresolved or invisible oversized slots: {missed:?}"
    );
    Ok(())
}

#[tokio::test]
async fn independent_oversized_revisions_do_not_rescan_a_hot_device(
) -> Result<(), Box<dyn StdError>> {
    let n = 100_000usize;
    let first = 9;
    let last = first + i32::try_from(n)? - 1;
    let hot = first + i32::try_from(n / 2)?;
    // The source must retain 100,000 KiB plus two larger values before
    // the independently limited 8 KiB destination can exercise backpressure.
    let settings: Southward = serde_json::from_value(serde_json::json!({
        "ingress_max_channel_bytes": 128 * 1024 * 1024,
    }))?;
    assert_eq!(settings.ingress_max_channel_bytes(), 128 * 1024 * 1024);
    let source = Fixture::replay_source(n, Some(0), settings)?;
    let publish = |id, value: String| -> Result<(), Box<dyn StdError>> {
        let receipt = source.ingress.accept(
            source.ingress.generation()?,
            &[NorthwardData::Telemetry(TelemetryData::new(
                11,
                "other",
                vec![PointSample::observed(
                    id,
                    Arc::from(format!("point-{id}")),
                    NGValue::String(Arc::from(value)),
                    Utc::now(),
                )],
            ))],
        )?;
        assert_eq!(receipt.accepted_samples, 1);
        Ok(())
    };
    publish(last, "y".repeat(10 * 1024))?;
    let southward = Arc::new(source.manager.clone());
    let store = source.ingress.require_state_store()?;
    let directory = tempfile::tempdir()?;
    let repository = InstalledSqlite::open_at(&directory.path().join("replay.sqlite")).await?;
    let manager = NGNorthwardManager::new(
        Arc::default(),
        Arc::clone(&southward.metrics_hub),
        Arc::clone(&southward),
        repository.app_extensions(),
        Handle::current(),
        ExtensionStoreSettings::default(),
    )?;
    let policy = QueuePolicy {
        delivery_max_in_flight: 2,
        delivery_max_payload_bytes: 65536,
        latest_max_bytes: 264 * 1024,
        delivery_retry_ms: 20,
        ..QueuePolicy::default()
    };
    policy.validate()?;
    let (mut actor, mut submitted, _state) =
        fixture_with_policy(manager.allocation_budget.clone(), policy)?;
    actor.manager = Some(Arc::downgrade(&manager));
    let activity = TaskActivity::observe(&mut actor);
    let actor = Arc::new(actor);
    manager.app_actors.insert(701, Arc::clone(&actor));
    manager.router.update(SubscriptionInfo::new(
        &manager.allocation_budget,
        701,
        false,
        Some(&[11]),
        0,
    )?)?;
    let route = manager.router.app_route_generation(701);
    let ledger = || actor.buffer_queue.ledger.lock().map_err(|_| poisoned());
    let mut refused = Vec::new();
    {
        let mut ledger = ledger()?;
        ledger.set_route_generation(route, Instant::now());
        let initial = southward.take_pending_canonical_batches();
        for entry in initial.iter().flat_map(|batch| batch.entries.iter()) {
            if [first, last].contains(&entry.sample.point_id) {
                assert!(entry.encoded_bytes() > 8192);
                refused.push((entry.point_key, entry.token.semantic));
            } else {
                assert!(entry.encoded_bytes() <= 8192);
            }
        }
        assert_eq!(refused.len(), 2);
        refused.sort_unstable();
        assert_eq!(initial.iter().map(|b| b.entries.len()).sum::<usize>(), n);
        let head = initial
            .first()
            .and_then(|batch| batch.entries.first())
            .ok_or("empty source")?;
        ledger.set_announcement(
            11,
            head.device_key,
            store.connected_source.load().as_deref().copied(),
        );
        assert_eq!(ledger.quota_retention().ordinary_bytes.limit.0, 8192);
    }
    actor.start().await?;
    let result=async {
        let mut received=vec![false;n];
        let mut total=0usize;
        let mut confirmations=0u64;
        timeout(Duration::from_secs(180),async {
            while total<n-2 {
                let message=submitted.recv().await.ok_or("delivery channel closed")?;
                match message.request.data.view(){
                    DeliveryView::DeviceConnected(info)=>assert_eq!(info.device_id,11),
                    DeliveryView::Telemetry(data)=>{
                        assert_eq!(data.device_id,11);
                        for row in data.values.iter(){
                            let index=usize::try_from(row.point_id-first)?;
                            assert!((1..n-1).contains(&index));
                            assert!(!mem::replace(&mut received[index],true),"duplicate baseline point {index}");
                            total+=1;
                        }
                    }
                    _=>return Err("unexpected native event".into()),
                }
                message.completion.complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
                confirmations+=1;
            }
            Ok::<_,Box<dyn StdError>>(())
        }).await??;
        assert!(received[1..n-1].iter().all(|value|*value));
        timeout(Duration::from_secs(3),async{
            loop{
                let drained=ledger()?.repair_count()==0;
                if drained && actor.queue_quota_snapshot().is_some_and(|q|q.progress.completions.broker_acknowledged.0==confirmations){
                    break;
                }
                time::sleep(Duration::from_millis(1)).await;
            }
            Ok::<_,Box<dyn StdError>>(())
        }).await??;
        let initial_admissions=ledger()?.snapshot_admissions();
        assert!(initial_admissions>0);
        assert_eq!(ledger()?.indexed_refusals(11),refused);
        let pressure=ledger()?.quota_retention().refusals.ordinary_retained_bytes.0;
        assert_eq!(pressure,2,"repair repeatedly probed a full latest window");
        for (turn,point) in iter::repeat_n(hot,32).chain([first,hot,last]).enumerate(){
            publish(point,format!("changed-{turn}"))?;
            let updated=southward.take_pending_canonical_batches();
            assert_eq!(updated.len(),1);
            assert_eq!(updated[0].entries.len(),1);
            assert!(manager.route_canonical_batch(&updated[0]));
            let ticket=next(&mut submitted).await;
            let DeliveryView::Telemetry(data)=ticket.request.data.view() else {return Err("unexpected update kind".into());};
            assert_eq!(data.values.len(),1);
            let row = data.values.get(0).ok_or("missing update")?;
            assert_eq!(row.point_id,point);
            assert!(matches!(row.value, Some(BorrowedValue::String(value)) if value == format!("changed-{turn}")));
            ticket.completion.complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
            confirmations+=1;
            let quota=timeout(Duration::from_secs(2),async{
                loop {
                    if let Some(q)=actor.queue_quota_snapshot() {
                        if q.progress.completions.broker_acknowledged.0==confirmations{break q;}
                    }
                    task::yield_now().await;
                }
            }).await?;
            assert_eq!(quota.retention.refusals.ordinary_retained_bytes.0,pressure);
            if point == first || point == last {
                let old = refused.len();
                refused.retain(|(key,_)| *key!=updated[0].entries[0].point_key);
                assert_eq!(refused.len()+1,old);
            }
            assert_eq!(ledger()?.indexed_refusals(11),refused);
            assert_eq!(quota.progress.has_pending_work,point!=last);
            assert_eq!(ledger()?.repair_count(),0);
            // Count all actual snapshot admissions, even when the recipient
            // would later coalesce them and conceal a repeated scan.
            assert_eq!(ledger()?.snapshot_admissions(),initial_admissions+u64::try_from(turn)?+1);
            assert!(ledger()?.next_retry_deadline().is_none());
        }
        let baseline=activity.polls();
        time::sleep(Duration::from_millis(65)).await;
        assert!(submitted.try_recv().is_err());
        assert_eq!(ledger()?.snapshot_admissions(),initial_admissions+35);
        assert_eq!(activity.polls(),baseline);
        // The last point now fits. Holding its send slot must not force the
        // next revision through a replay of the other 99,999 points.
        publish(last, "held".to_owned())?;
        let previous = southward.take_pending_canonical_batches().pop().ok_or("missing held entry")?;
        assert!(manager.route_canonical_batch(&previous));
        let held = next(&mut submitted).await;
        publish(last, "replacement under contention".to_owned())?;
        let tail = southward.take_pending_canonical_batches().pop().ok_or("missing tail")?;
        let visible = offer_while_receipt_is_pending(&actor, &manager, &previous, tail).await?;
        assert!(submitted.try_recv().is_err());
        held.completion.complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        if !visible {
            actor.revoke_scope(route.checked_next().ok_or("route")?, |_| false)?;
            return Err("tail not admitted in isolation".into());
        }
        let replay = next(&mut submitted).await;
        let DeliveryView::Telemetry(data) = replay.request.data.view() else {
            return Err("expected the recovered tail".into());
        };
        let last_sample = data.values.get(0).ok_or("missing recovered tail")?;
        assert_eq!(data.values.len(), 1);
        assert_eq!(last_sample.point_id, last);
        assert!(matches!(last_sample.value, Some(BorrowedValue::String("replacement under contention"))));
        replay.completion.complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        actor.revoke_scope(route.checked_next().ok_or("route")?,|_|false)?;
        assert_eq!(ledger()?.quota_retention().ordinary_bytes.used.0,0);
        Ok::<_,Box<dyn StdError>>(())
    }.await;
    timeout(Duration::from_secs(3), actor.stop(None)).await??;
    result
}

#[test]
fn repair_window_recovers_after_one_transient_deferral() -> Result<(), Box<dyn StdError>> {
    let source = Fixture::replay_source(100_000, None, Southward::default())?;
    let manager = &source.manager;
    let mut ledger = LatestDelivery::new(
        QueuePolicy {
            latest_capacity: 128,
            delivery_retry_ms: 5,
            ..QueuePolicy::default()
        },
        NonZeroU64::MIN,
        RouteGeneration::initial(),
    );
    ledger.mark_repair_device(11);
    let refused = ledger.next_repair().ok_or("initial repair")?;
    assert_eq!((refused.offset, refused.limit), (0, 64));
    ledger.finish_repair(refused, None, SnapshotAdmission::Deferred);
    let mut accepted = 0;
    let mut fragments = 0;
    let mut last = 0;
    while let Some(position) = ledger.next_repair() {
        if let Some(retry) = position.retry_at {
            if let Some(delay) = retry.checked_duration_since(Instant::now()) {
                thread::sleep(delay);
            }
        }
        let fragment = manager
            .snapshot_fragment(11, position.offset, position.limit)?
            .ok_or("lost cursor")?;
        let batch = fragment.batch.ok_or("missing replay batch")?;
        for entry in batch.entries.iter() {
            assert_eq!(entry.sample.point_id, 9 + accepted);
            accepted += 1;
        }
        last = batch.entries.len();
        fragments += 1;
        ledger.finish_repair(position, fragment.next, SnapshotAdmission::Admitted);
    }
    assert_eq!(accepted, 100_000);
    assert_eq!((fragments, last), (1563, 32));
    Ok(())
}
