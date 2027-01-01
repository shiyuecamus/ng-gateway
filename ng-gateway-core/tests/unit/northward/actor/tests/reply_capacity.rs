//! Actual isolated host delivery scheduling/admission; no control registration or driver executes.

use super::*;
use crate::northward::latest_delivery;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::northward::{
    model::{ClientRpcResponse, DeviceConnectedData, DeviceDisconnectedData},
    types::TargetType,
};
use tokio::sync::mpsc::Receiver;

/// Construct synthetic reply data; no command is resolved or physically dispatched.
fn reply(id: &str, device_id: i32) -> Arc<NorthwardData> {
    Arc::new(NorthwardData::RpcResponse(ClientRpcResponse::error(
        id.into(),
        TargetType::SubDevice,
        device_id,
        Some("test-device".into()),
        "synthetic reply".into(),
    )))
}

fn lifecycle(device_id: i32) -> Arc<NorthwardData> {
    Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
        device_id,
        device_name: format!("device-{device_id}"),
        device_type: "test".into(),
    }))
}

/// The task was selected while active but is first polled after shutdown.
#[tokio::test]
async fn shutdown_before_event_issue_prevents_alarm_disconnect_and_reply() -> NGResult<()> {
    for data in [
        Arc::new(NorthwardData::Alarm(AlarmData::new(
            8,
            "test-device".into(),
            "fixture".into(),
            AlarmSeverity::Info,
            "held".into(),
        ))),
        Arc::new(NorthwardData::DeviceDisconnected(DeviceDisconnectedData {
            device_id: 8,
            device_name: "test-device".into(),
            device_type: "test".into(),
        })),
        reply("cutoff", 8),
    ] {
        let original = ByteBudget::try_new(ByteBudget::control_bytes()? + 1024 * 1024)?;
        let (actor, mut submitted, _state) = fixture(original)?;
        let request = DeliveryRequest {
            delivery_id: Uuid::new_v4(),
            data: data.into(),
            deadline: Instant::now() + Duration::from_secs(1),
            max_payload_bytes: actor.queue_policy.delivery_max_payload_bytes as usize,
            fencing: DeliveryFencing::initial(actor.app_instance_id.get()),
        };
        let delivery = await_delivery(
            actor.plugin.clone(),
            request,
            Submission::Active(actor.shutdown_token.clone()),
        );
        actor.fence_deliveries(None);
        tokio::select! {
            biased;
            result = delivery => assert!(matches!(result, Err(failure)
                if failure.error == DeliveryError::Cancelled && failure.withdrawn_before_issue)),
            unexpected = submitted.recv() => panic!("event crossed shutdown: {}", unexpected.is_some()),
            _ = time::sleep(Duration::from_secs(1)) => panic!("withdrawal stalled"),
        }
        assert!(submitted.try_recv().is_err());
    }
    Ok(())
}

/// Observe each boundary with a diagnostic that identifies the missing ticket.
async fn ticket(receiver: &mut Receiver<Submitted>, stage: &'static str) -> NGResult<Submitted> {
    timeout(Duration::from_secs(2), receiver.recv())
        .await
        .ok()
        .flatten()
        .ok_or_else(|| NGError::Error(format!("missing delivery ticket for {stage}")))
}

#[tokio::test]
async fn ordinary_queue_refusals_name_the_actual_boundary_and_return_the_reservation(
) -> NGResult<()> {
    for (connected, drop_policy, expected_counts) in [
        (true, DropPolicy::Discard, [1, 0, 0]),
        (true, DropPolicy::Block, [0, 1, 0]),
        (false, DropPolicy::Discard, [0, 0, 1]),
    ] {
        let original = HostBudget::try_new(64 * 1024 * 1024).map_err(|_| NGError::DataAdmission)?;
        let policy = QueuePolicy {
            capacity: 1,
            buffer_enabled: true,
            buffer_capacity: 1,
            drop_policy,
            block_duration: 1,
            ..QueuePolicy::default()
        };
        let (actor, _, _) = fixture_with_policy(original, policy)?;
        // Keep the real mailbox receiver idle while testing submission.
        actor
            .state
            .store(AppActorState::Running as u8, Ordering::Release);
        if !connected {
            actor
                .conn_state
                .observe(&ConnectionState::now(Phase::Disconnected, 1));
        }
        assert!(actor.send_data(lifecycle(7)).await?);
        assert!(!actor.send_data(lifecycle(8)).await?);
        assert!(actor.send_data(reply("independent", 8)).await?);
        let view = actor.queue_quota_snapshot().ok_or(NGError::DataAdmission)?;
        let refused = view.retention.ordinary_admission_refusals;
        assert_eq!(
            [
                refused.mailbox_full.0,
                refused.mailbox_wait_elapsed.0,
                refused.disconnected_buffer_full.0,
            ],
            expected_counts
        );
        assert_eq!(view.retention.ordinary_events.used.0, 1);
        assert_eq!(view.retention.refusals.ordinary_events.0, 0);
        assert_eq!(view.retention.reply_slots.used.0, 1);
        assert_eq!(view.retention.refusals.reply_slots.0, 0);
        assert_eq!(view.progress.last_completion_age_ms, None);
    }
    Ok(())
}

/// Preserve the original ordinary window while a same-device reply bypasses its lifecycle barrier.
#[tokio::test]
async fn replies_use_additional_tickets_without_crossing_ordinary_lifecycle_order() -> NGResult<()>
{
    let original = ByteBudget::try_new(64 * 1024 * 1024).map_err(|_| NGError::DataAdmission)?;
    let policy = QueuePolicy {
        capacity: 2,
        buffer_capacity: 2,
        latest_capacity: 64,
        latest_max_bytes: 256 * 1024,
        delivery_max_in_flight: 2,
        delivery_max_payload_bytes: 16 * 1024,
        delivery_timeout_ms: 2000,
        delivery_retry_ms: 20,
        reply_capacity: 2,
        reply_max_bytes: 1024 * 1024,
        reply_max_in_flight: 1,
        ..QueuePolicy::default()
    };
    let (actor, mut submitted, _state) = fixture_with_policy(original, policy)?;
    actor.start().await?;
    assert!(
        actor
            .send_data(Arc::new(NorthwardData::DeviceConnected(
                DeviceConnectedData {
                    device_id: 7,
                    device_name: "test-device".into(),
                    device_type: "test".into()
                }
            )))
            .await?
    );
    let connection_notice = ticket(&mut submitted, "device 7 lifecycle").await?;
    assert!(matches!(
        connection_notice.request.data.view(),
        DeliveryView::DeviceConnected(_)
    ));
    assert!(actor.send_snapshot(&snapshot(1, 1))?);
    let other = snapshot_for(9, "independent", 1, 2);
    assert!(actor.send_snapshot(&other)?);
    let ordinary = ticket(&mut submitted, "unrelated device 9 snapshot").await?;
    assert_eq!(ordinary.request.data.view().device_id(), 9);
    // Both original ordinary tickets are now awaiting confirmation.
    assert!(actor.send_data(reply("first", 7)).await?);
    let first = ticket(&mut submitted, "first reply").await?;
    assert!(
        matches!(first.request.data.view(), DeliveryView::RpcResponse(value) if value.request_id == "first")
    );
    assert!(actor.send_data(reply("second", 7)).await?);
    assert!(
        timeout(Duration::from_millis(30), submitted.recv())
            .await
            .is_err(),
        "reply in-flight limit must remain independent and finite"
    );
    first
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    let second = ticket(&mut submitted, "second reply after the first ACK").await?;
    assert!(
        matches!(second.request.data.view(), DeliveryView::RpcResponse(value) if value.request_id == "second")
    );
    second
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    assert!(
        timeout(Duration::from_millis(30), submitted.recv())
            .await
            .is_err(),
        "ordinary device snapshot must still wait for its own lifecycle ACK"
    );
    connection_notice
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    assert!(
        timeout(Duration::from_millis(30), submitted.recv())
            .await
            .is_err(),
        "a second snapshot must preserve the ordinary event slot"
    );
    assert!(actor.send_data(lifecycle(11)).await?);
    let independent_event = ticket(&mut submitted, "independent device 11 lifecycle").await?;
    assert_eq!(independent_event.request.data.view().device_id(), 11);
    independent_event
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    ordinary
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    let released = ticket(&mut submitted, "device 7 snapshot after the lifecycle ACK").await?;
    assert!(
        matches!(released.request.data.view(), DeliveryView::Telemetry(value) if value.device_id == 7)
    );
    released
        .completion
        .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
    actor.stop(None).await?;
    Ok(())
}

/// A full ordinary mailbox and disconnected FIFO cannot consume reply count or flush capacity.
#[tokio::test]
async fn replies_admit_and_flush_while_ordinary_mailbox_and_buffer_are_full() -> NGResult<()> {
    let original = ByteBudget::try_new(64 * 1024 * 1024).map_err(|_| NGError::DataAdmission)?;
    let policy = QueuePolicy {
        capacity: 1,
        buffer_capacity: 1,
        latest_capacity: 64,
        latest_max_bytes: 256 * 1024,
        delivery_max_in_flight: 2,
        delivery_max_payload_bytes: 16 * 1024,
        delivery_timeout_ms: 2000,
        delivery_retry_ms: 20,
        reply_capacity: 1,
        reply_max_bytes: 1024 * 1024,
        reply_max_in_flight: 1,
        ..QueuePolicy::default()
    };
    let (actor, _submitted, _state) = fixture_with_policy(original, policy)?;
    // Exercise real admission/flush without starting an app lifecycle or any plugin task.
    actor
        .state
        .store(AppActorState::Running as u8, Ordering::Release);
    actor
        .conn_state
        .observe(&ConnectionState::now(Phase::Disconnected, 1));
    assert!(actor.send_data(lifecycle(7)).await?);
    assert!(actor.send_data(reply("buffered", 7)).await?);
    assert!(!actor.send_data(reply("overload", 7)).await?);
    actor
        .conn_state
        .observe(&ConnectionState::now(Phase::Connected, 1));
    assert!(actor.send_data(lifecycle(8)).await?);
    assert_eq!(
        AppActor::flush_buffer(
            &actor.buffer_queue,
            &actor.data_tx,
            &actor.reply_tx,
            policy,
            actor.app_id,
            &actor.prom,
            &actor.buffer_observer
        )?,
        1
    );
    assert_eq!(
        actor
            .buffer_queue
            .queue
            .lock()
            .map_err(|_| poisoned())?
            .front()
            .map(|(queued, _)| queued.data.device_id()),
        Some(7)
    );
    let mut replies = actor
        .reply_rx
        .lock()
        .map_err(|_| poisoned())?
        .take()
        .ok_or_else(|| NGError::InvalidStateError("missing reply receiver".into()))?;
    let data = timeout(Duration::from_secs(1), replies.recv())
        .await
        .map_err(|_| NGError::DataAdmission)?
        .ok_or(NGError::DataAdmission)?
        .data;
    assert!(
        matches!(data.as_ref(),NorthwardData::RpcResponse(value) if value.request_id=="buffered")
    );
    assert!(
        !actor.send_data(reply("still-retained", 7)).await?,
        "dequeue cannot return the retained reply reservation"
    );
    actor
        .buffer_queue
        .ledger
        .lock()
        .map_err(|_| poisoned())?
        .release_event(&data, true)?;
    drop(data);
    assert!(actor.send_data(reply("recovered", 7)).await?);
    Ok(())
}

/// Ordinary count saturation cannot consume reply byte/count reservations, and dequeue is not release.
#[test]
fn reply_ledger_count_and_bytes_recover_independently_of_ordinary_saturation() -> NGResult<()> {
    let ordinary = Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
        device_id: 7,
        device_name: "test".into(),
        device_type: "test".into(),
    }));
    let response = reply("logical-budget", 7);
    let ordinary_bytes = latest_delivery::encoded_size(ordinary.as_ref(), 16 * 1024)?;
    let reply_bytes = latest_delivery::encoded_size(response.as_ref(), 16 * 1024)?;
    let policy = QueuePolicy {
        capacity: 1,
        buffer_capacity: 1,
        delivery_max_in_flight: 2,
        delivery_max_payload_bytes: 16 * 1024,
        latest_max_bytes: (2 * 16 * 1024 * 2 + ordinary_bytes * 4) as u64,
        reply_capacity: 1,
        reply_max_in_flight: 1,
        reply_max_bytes: (16 * 1024 * 2 + reply_bytes) as u64,
        ..QueuePolicy::default()
    };
    policy
        .validate()
        .map_err(|error| NGError::Error(error.to_string()))?;
    let mut ledger = LatestDelivery::new(policy, NonZeroU64::MIN, RouteGeneration::initial());
    assert!(ledger.reserve_event(&ordinary)?);
    assert!(ledger.reserve_event(&ordinary)?);
    assert!(!ledger.reserve_event(&ordinary)?);
    assert!(ledger.reserve_event(&response)?);
    ledger.received_event(&response)?;
    assert!(!ledger.reserve_event(&response)?);
    ledger.release_event(&response, true)?;
    assert!(ledger.reserve_event(&response)?);
    assert!(!ledger.reserve_event(&ordinary)?);
    ledger.release_event(&ordinary, false)?;
    assert!(ledger.reserve_event(&ordinary)?);
    let scope = ledger.quota_retention();
    assert_eq!(scope.ordinary_events.used.0, 2);
    assert_eq!(scope.ordinary_events.peak.0, 2);
    assert_eq!(scope.ordinary_bytes.used.0, (ordinary_bytes * 4) as u64);
    assert_eq!(scope.refusals.ordinary_events.0, 2);
    assert_eq!(scope.reply_slots.used.0, 1);
    assert_eq!(scope.reply_slots.peak.0, 1);
    assert_eq!(scope.reply_bytes.used.0, reply_bytes as u64);
    assert_eq!(scope.refusals.reply_slots.0, 1);
    assert_eq!(scope.reserved_reply_encoding_bytes.0, 2 * 16 * 1024);

    let mut byte_limited = LatestDelivery::new(
        QueuePolicy {
            reply_capacity: 2,
            ..policy
        },
        NonZeroU64::MIN,
        RouteGeneration::initial(),
    );
    assert!(byte_limited.reserve_event(&response)?);
    assert!(byte_limited.quota_progress(Instant::now()).has_pending_work);
    assert!(!byte_limited.reserve_event(&response)?);
    let refused = byte_limited.quota_retention();
    assert_eq!(refused.reply_slots.available.0, 1);
    assert_eq!(refused.reply_bytes.available.0, 0);
    assert_eq!(refused.refusals.reply_slots.0, 0);
    assert_eq!(refused.refusals.reply_retained_bytes.0, 1);
    byte_limited.release_event(&response, true)?;
    assert!(!byte_limited.quota_progress(Instant::now()).has_pending_work);
    let recovered = byte_limited.quota_retention();
    assert_eq!(recovered.reply_bytes.used.0, 0);
    assert_eq!(recovered.reply_bytes.peak.0, reply_bytes as u64);
    assert!(byte_limited.reserve_event(&response)?);
    Ok(())
}
