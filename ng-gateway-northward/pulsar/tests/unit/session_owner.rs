//! Drive the SDK supervisor against a local peer without host persistence or factory services.

use super::*;
use crate::{
    attempt::connect,
    config::PulsarPluginConfig,
    connector::PulsarConnector,
    handle::{OutboundPublish, PulsarHandle},
    test_runtime::NoMetadataRuntime,
};
use chrono::Utc;
use ng_gateway_models::broker::{BrokerPosition, IngressReceipt};
use ng_gateway_northward_codec::payload::{
    compiled::{CompiledUplinkPlan, UplinkRouteSpec, UplinkRoutesSpec},
    ExprDialect, UplinkEventKind, UplinkPayloadConfig,
};
use ng_gateway_sdk::{
    admission::ByteBudget as SdkBudget,
    cancellation::Cancellation,
    delivery::{
        output::{Output, Recorder},
        DeliveryConfirmation, DeliveryFencing, DeliveryRequest, DeliveryTicket,
    },
    error::NorthwardError,
    installation::InstallationRoot,
    northward::{
        envelope::northward::{NorthwardEnvelopePayloadRef, NorthwardEnvelopeRef},
        model::{Command, DeviceConnectedData, ServerRpcResponse},
        supervised::NorthwardHandle,
        types::TargetType,
        NorthwardData, NorthwardEvent, NorthwardIngress, NorthwardInitContext,
    },
    retry::RetryPolicy,
    supervision::{
        observer::NoopObserverFactory,
        r#loop::{SupervisorHandle, SupervisorLoop, SupervisorParams},
        state::{FailureKind, FailurePhase, Phase},
    },
};
use pulsar::proto::{MessageMetadata, SingleMessageMetadata};
use std::{env, path::Path};
use tokio::sync::mpsc;

fn connector(
    config: PulsarPluginConfig,
    events: mpsc::Sender<NorthwardIngress>,
) -> TestResult<PulsarConnector> {
    let allocation_budget = SdkBudget::try_new(8 * 1024 * 1024)?;
    Ok(PulsarConnector::from_init(NorthwardInitContext {
        installation_root: InstallationRoot::new(&env::current_dir()?, &allocation_budget)?,
        allocation_budget,
        extension_store: Arc::new(NoMetadataRuntime),
        app_id: 201,
        app_name: "pulsar-peer".into(),
        config: Arc::new(config),
        events_tx: events.into(),
        runtime: Arc::new(NoMetadataRuntime),
        retry_policy: RetryPolicy::default(),
        observer_factory: Arc::new(NoopObserverFactory),
    })?)
}

fn publisher(address: String) -> TestResult<PulsarConnector> {
    let mut config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
        "connection": {"serviceUrl": address}, "downlink": {"enabled": false}
    }))?;
    config.uplink.producer.close_timeout_ms = 2000;
    config.uplink.device_connected.enabled = true;
    config.uplink.device_connected.topic =
        "persistent://public/default/session-owner-partition-3".into();
    connector(config, mpsc::channel(1).0)
}

async fn start(connector: PulsarConnector) -> TestResult<(Arc<PulsarHandle>, SupervisorHandle)> {
    let (supervisor, mut states) =
        SupervisorLoop::new_noop(connector, SupervisorParams::default(), None);
    let supervisor = Arc::new(supervisor);
    let stop = Arc::clone(&supervisor).start();
    loop {
        if let Some(handle) = supervisor.load_handle() {
            return Ok((handle, stop));
        }
        states.changed().await?;
    }
}

fn request() -> DeliveryRequest {
    DeliveryRequest {
        delivery_id: Default::default(),
        data: Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
            device_id: 1,
            device_name: "device".into(),
            device_type: "fixture".into(),
        }))
        .into(),
        deadline: Instant::now() + Duration::from_secs(5),
        max_payload_bytes: 16384,
        fencing: DeliveryFencing::initial(0),
    }
}

#[tokio::test]
async fn confirmed_session_close_allows_next_attempt_and_records_broker_position() -> TestResult {
    with_peer(PeerState::default(), |address, state| async move {
        let connector = publisher(address)?;
        for _ in 0..2 {
            let (handle, stop) = start(connector.clone()).await?;
            let recorder = Recorder::new(&SdkBudget::try_new(8 * 1024 * 1024)?)?;
            let mut delivery = request();
            delivery.data = delivery.data.with_observer(recorder.clone());
            let receipt = handle.submit_delivery(delivery).await?.wait().await?;
            assert_eq!(
                receipt.confirmation,
                DeliveryConfirmation::BrokerAcknowledged
            );
            let originals = recorder.drain();
            assert!(!originals.gap);
            assert!(originals.frames.iter().any(|frame| matches!(
                serde_json::from_slice::<Output<'_>>(frame),
                Ok(Output::Pulsar {
                    ledger: 17,
                    entry: 39,
                    partition: Some(3),
                    batch: None
                })
            )));
            stop.stop().await?;
            assert!(matches!(
                handle.submit_delivery(request()).await,
                Err(NorthwardError::NotConnected)
            ));
        }
        let state = state.lock().map_err(|_| "peer poisoned")?;
        assert_eq!(state.send_requests, 2);
        assert_eq!(state.producer_ids.len(), 2);
        assert_ne!(state.producer_ids[0], state.producer_ids[1]);
        assert_eq!(state.closed_producers, state.producer_ids);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn missing_message_id_cannot_confirm_delivery() -> TestResult {
    let peer = PeerState {
        omit_receipt_id: true,
        ..Default::default()
    };
    with_peer(peer, |address, _| async move {
        let (handle, stop) = start(publisher(address)?).await?;
        let ticket = handle.submit_delivery(request()).await?;
        assert_eq!(ticket.wait().await, Err(DeliveryError::OutcomeUnknown));
        stop.stop().await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn deadline_or_stop_after_send_keeps_unconfirmed_outcome_unknown() -> TestResult {
    for expire in [true, false] {
        let arrived = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let peer = PeerState {
            hold_command: Some((Type::Send, Arc::clone(&arrived), Arc::clone(&release))),
            ..Default::default()
        };
        with_peer(peer, |address, state| async move {
            let (handle, stop) = start(publisher(address)?).await?;
            let mut delivery = request();
            if expire {
                delivery.deadline = Instant::now() + Duration::from_millis(450);
            }
            let ticket = handle.submit_delivery(delivery).await?;
            arrived.notified().await;
            let mut wait = Box::pin(ticket.wait());
            assert!(time::timeout(Duration::from_millis(30), &mut wait)
                .await
                .is_err());
            let finish = async {
                let result = wait.await;
                release.notify_one();
                assert_eq!(result, Err(DeliveryError::OutcomeUnknown));
            };
            if expire {
                finish.await;
                stop.stop().await?;
            } else {
                let (stopped, ()) = tokio::join!(stop.stop(), finish);
                stopped?;
            }
            assert_eq!(state.lock().map_err(|_| "peer poisoned")?.send_requests, 1);
            Ok(())
        })
        .await?;
    }
    Ok(())
}

/// A full mailbox must reject the request before the empty jq stream can fail evaluation.
#[tokio::test]
async fn full_mailbox_refuses_before_mapping_evaluation() -> TestResult {
    let mut config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
        "connection": {"serviceUrl": "pulsar://127.0.0.1:1"}, "downlink": {"enabled": false}
    }))?;
    config.uplink.device_connected.enabled = true;
    config.uplink.device_connected.topic = "fixed".into();
    config.uplink.device_connected.key = "device".into();
    config.uplink.device_connected.payload = UplinkPayloadConfig::MappedJson {
        expr_dialect: ExprDialect::JqV1,
        limits: Default::default(),
        config: [("value".into(), "empty".into())].into_iter().collect(),
    };
    let sdk_budget = SdkBudget::try_new(1024 * 1024)?;
    let plan = CompiledUplinkPlan::compile(
        194,
        "fixture",
        "pulsar",
        UplinkRoutesSpec {
            enabled: config.uplink.enabled,
            device_connected: UplinkRouteSpec {
                enabled: config.uplink.device_connected.enabled,
                event_kind: UplinkEventKind::DeviceConnected,
                topic: config.uplink.device_connected.topic.as_str(),
                key: config.uplink.device_connected.key.as_str(),
                payload: &config.uplink.device_connected.payload,
            },
            device_disconnected: UplinkRouteSpec {
                enabled: config.uplink.device_disconnected.enabled,
                event_kind: UplinkEventKind::DeviceDisconnected,
                topic: config.uplink.device_disconnected.topic.as_str(),
                key: config.uplink.device_disconnected.key.as_str(),
                payload: &config.uplink.device_disconnected.payload,
            },
            telemetry: UplinkRouteSpec {
                enabled: config.uplink.telemetry.enabled,
                event_kind: UplinkEventKind::Telemetry,
                topic: config.uplink.telemetry.topic.as_str(),
                key: config.uplink.telemetry.key.as_str(),
                payload: &config.uplink.telemetry.payload,
            },
            attributes: UplinkRouteSpec {
                enabled: config.uplink.attributes.enabled,
                event_kind: UplinkEventKind::Attributes,
                topic: config.uplink.attributes.topic.as_str(),
                key: config.uplink.attributes.key.as_str(),
                payload: &config.uplink.attributes.payload,
            },
        },
        &sdk_budget,
    )?;
    let (tx, mut rx) = mpsc::channel(1);
    let (_unused, completion) = DeliveryTicket::pair(Default::default(), None);
    tx.try_send(OutboundPublish {
        topic: "already-queued".into(),
        msg: message(Vec::new()),
        completion,
        deadline: Instant::now() + Duration::from_secs(5),
    })?;
    let make_handle = |cancel: &CancellationToken| {
        PulsarHandle::new(
            Arc::clone(&plan),
            194,
            "fixture".into(),
            Arc::new(NoMetadataRuntime),
            tx.clone(),
            Cancellation::from(cancel),
        )
    };
    let handle = make_handle(&CancellationToken::new());
    assert!(
        matches!(
            handle.submit_delivery(request()).await,
            Err(NorthwardError::QueueFull)
        ),
        "mailbox admission must precede jq evaluation"
    );
    drop(rx.recv().await.ok_or("dummy queue entry missing")?);
    assert!(matches!(
        handle.submit_delivery(request()).await,
        Err(NorthwardError::SerializationError { .. })
    ));
    assert_eq!(
        tx.capacity(),
        1,
        "encoding rejection must release the reserved mailbox slot"
    );
    let cancel = CancellationToken::new();
    let revoked = make_handle(&cancel);
    cancel.cancel();
    assert!(!tx.is_closed());
    assert!(matches!(
        revoked.submit_delivery(request()).await,
        Err(NorthwardError::NotConnected)
    ));
    drop(rx);
    assert!(matches!(
        handle.submit_delivery(request()).await,
        Err(NorthwardError::NotConnected)
    ));
    Ok(())
}

#[tokio::test]
async fn configured_frame_limit_rejects_header_before_waiting_for_body() -> TestResult {
    for declared in [1021, u32::MAX] {
        let peer = PeerState {
            declared_connect_remaining: Some(declared),
            ..Default::default()
        };
        with_peer(peer, |address, _| async move {
            let config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
                "connection": {"serviceUrl": address, "maxFrameBytes": 1024},
                "downlink": {"enabled": false}
            }))?;
            let response = time::timeout(Duration::from_secs(1), connect(
                &config.connection,
                Path::new(env!("CARGO_MANIFEST_DIR")),
                &CancellationToken::new(),
            )).await?;
            assert!(matches!(response, Err(NorthwardError::RuntimeError { ref reason }) if reason.contains("frame")),
                "configured frame ceiling must reject the declared frame before body wait");
            Ok(())
        }).await?;
    }
    Ok(())
}

/// A logical partitioned downlink must reach the original logical route through real SDK events.
#[tokio::test]
async fn partitioned_downlink_keeps_logical_route_before_ack() -> TestResult {
    verify_frozen_downlink(
        Some(2),
        &[
            "persistent://public/default/partition-proof-partition-0",
            "persistent://public/default/partition-proof-partition-1",
        ],
    )
    .await
}

/// The SDK's original unpartitioned route stays exact when metadata changes after discovery.
#[tokio::test]
async fn downlink_does_not_reexpand_an_admitted_unpartitioned_topic() -> TestResult {
    verify_frozen_downlink(None, &["persistent://public/default/partition-proof"]).await
}

async fn verify_frozen_downlink(partitions: Option<u32>, expected_topics: &[&str]) -> TestResult {
    let event = NorthwardEvent::RpcResponseReceived(ServerRpcResponse {
        request_id: "partition-proof".into(),
        target_type: TargetType::Gateway,
        result: Some(serde_json::json!({"state": "ready"})),
        error: None,
        timestamp: Utc::now(),
    });
    let envelope = NorthwardEnvelopeRef::boot(NorthwardEnvelopePayloadRef::Event(&event));
    let peer = PeerState {
        advertised_partitions: partitions,
        partitions_after_first_lookup: Some(2),
        consumer_payloads: vec![Payload {
            metadata: MessageMetadata {
                producer_name: "peer".into(),
                sequence_id: 1,
                publish_time: 0,
                ..Default::default()
            },
            data: serde_json::to_vec(&envelope)?,
        }],
        ..Default::default()
    };
    with_peer(peer, |address, state| async move {
        let config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
            "connection": {"serviceUrl": address}, "uplink": {"enabled": false},
            "downlink": {
                "enabled": true, "maxPhysicalConsumers": expected_topics.len(),
                "maxSubscriptionTopicBytes": 4096, "receiverQueueSize": 4,
                "rpcResponseReceived": {
                    "enabled": true, "topic": "persistent://public/default/partition-proof",
                    "ackPolicy": "on_success"
                }
            }
        }))?;
        let (events_tx, mut events) = mpsc::channel(4);
        let (_handle, stop) = start(connector(config, events_tx)?).await?;
        let event = events
            .recv()
            .await
            .ok_or("no downlink event")?
            .into_parts()
            .0
            .event;
        assert!(matches!(
            event,
            Ok(NorthwardEvent::RpcResponseReceived(value)) if value.request_id == "partition-proof"
        ));
        let ack = Arc::clone(&state.lock().map_err(|_| "peer poisoned")?.ack_received);
        ack.notified().await;
        stop.stop().await?;
        let mut trace = state.lock().map_err(|_| "peer poisoned")?;
        trace.subscribed_topics.sort();
        assert_eq!(
            trace.metadata_requests, 1,
            "native constructors must keep the frozen routes"
        );
        assert_eq!(trace.subscribed_topics, expected_topics);
        assert_eq!(trace.acknowledgements.len(), 1);
        assert!(trace.acknowledgements[0].request_id.is_some());
        Ok(())
    })
    .await
}

/// Both discovery limits refuse before native subscriptions or a published Ready handle.
#[tokio::test]
async fn discovery_limits_refuse_before_subscribe_and_ready() -> TestResult {
    for (max_consumers, byte_limit, alias) in [(1, 4096, false), (4, 80, false), (4, 4096, true)] {
        let peer = PeerState {
            advertised_partitions: Some(2),
            ..Default::default()
        };
        with_peer(peer, |address, state| async move {
            let config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
                "connection": {"serviceUrl": address}, "uplink": {"enabled": false},
                "downlink": {"enabled": true, "maxPhysicalConsumers": max_consumers,
                    "maxSubscriptionTopicBytes": byte_limit, "receiverQueueSize": 4,
                    "rpcResponseReceived": {
                        "enabled": true, "topic": "persistent://public/default/partition-proof"
                    },
                    "commandReceived": {
                        "enabled": alias,
                        "topic": "persistent://public/default/partition-proof-partition-0"
                    }
                }
            }))?;
            let (events_tx, _events) = mpsc::channel(1);
            let connector = connector(config, events_tx)?;
            let (supervisor, mut states) =
                SupervisorLoop::new_noop(connector, SupervisorParams::default(), None);
            let supervisor = Arc::new(supervisor);
            let stop = Arc::clone(&supervisor).start();
            let failed = loop {
                let observed = Arc::clone(&states.borrow());
                if observed.phase == Phase::Failed {
                    break observed;
                }
                states.changed().await?;
            };
            let failure = failed
                .last_failure
                .as_ref()
                .ok_or("missing original discovery refusal")?;
            assert_eq!(failure.kind, FailureKind::Fatal);
            assert_eq!(failure.phase, FailurePhase::Init);
            let expected = if alias {
                "multiple logical routes resolve"
            } else if max_consumers == 1 {
                "consumer partition count exceeds"
            } else {
                "subscription topic byte quota exceeded"
            };
            assert!(
                failure.summary.contains(expected),
                "unexpected discovery refusal: {}",
                failure.summary
            );
            let ready = supervisor.load_handle().is_some();
            let subscriptions = state
                .lock()
                .map_err(|_| "peer poisoned")?
                .subscribed_topics
                .len();
            stop.stop().await?;
            supervisor.shutdown_connector().await?;
            assert!(!ready, "refused discovery cannot publish a Ready handle");
            assert_eq!(subscriptions, 0, "refusal precedes any native Subscribe");
            Ok(())
        })
        .await?;
    }
    Ok(())
}

/// Two independent control deliveries share one physical ledger entry.
/// Never release that entry until both durable receipts have arrived.
#[tokio::test]
async fn batched_control_refuses_early_ack_and_replays_the_entire_unconfirmed_entry() -> TestResult
{
    let mut data = Vec::new();
    for index in 0..2 {
        let key = format!("batch-{index}");
        let event = NorthwardEvent::CommandReceived(Command::new(
            key.clone(),
            Some(key.parse()?),
            "switch".into(),
            TargetType::SubDevice,
            7,
            "device".into(),
            serde_json::json!({"switch":true}),
        ));
        let encoded = serde_json::to_vec(&NorthwardEnvelopeRef::boot(
            NorthwardEnvelopePayloadRef::Event(&event),
        ))?;
        let member = SingleMessageMetadata {
            payload_size: i32::try_from(encoded.len())?,
            ..Default::default()
        };
        data.extend_from_slice(&u32::try_from(member.encoded_len())?.to_be_bytes());
        member.encode(&mut data)?;
        data.extend_from_slice(&encoded);
    }
    let make = || Payload {
        metadata: MessageMetadata {
            producer_name: "independent".into(),
            sequence_id: 1,
            publish_time: 0,
            num_messages_in_batch: Some(2),
            ..Default::default()
        },
        data: data.clone(),
    };
    let peer = PeerState {
        consumer_payloads: vec![make()],
        repeat_entry: Some(make()),
        ..Default::default()
    };
    with_peer(peer, |address, state| async move {
        let config = serde_json::from_value(serde_json::json!({
            "connection": {"serviceUrl": address},
            "uplink": {"enabled": false},
            "downlink": {
                "enabled": true, "receiverQueueSize": 4,
                "controlRegistrationTimeoutMs": 300, "negativeAckRedeliveryDelayMs": 30,
                "commandReceived": {
                    "enabled": true, "topic": "persistent://public/default/batched-control",
                    "ackPolicy": "on_success", "failurePolicy": "error"
                }
            }
        }))?;
        let (events_tx, mut events) = mpsc::channel(4);
        let (_handle, stop) = start(connector(config, events_tx)?).await?;
        for index in [0, 1, 0, 1] {
            let (input, slot, _owner) = time::timeout(Duration::from_secs(2), events.recv())
                .await?
                .ok_or("no message")?
                .into_parts();
            let rpc = match input.event.map_err(|_| "malformed command")? {
                NorthwardEvent::CommandReceived(cmd) => cmd,
                _ => return Err("wrong event type".into()),
            };
            assert_eq!(rpc.correlation_id, format!("batch-{index}"));
            assert!(matches!(
                input.broker.ok_or("missing position")?.position,
                BrokerPosition::Pulsar {
                    ledger: 1, entry: 0, batch_index: Some(member), ..
                } if member == index
            ));
            let mut answer = slot.ok_or("missing registration observer")?;
            let retry = !state
                .lock()
                .map_err(|_| "peer poisoned")?
                .redeliveries
                .is_empty();
            if index == 1 && !retry {
                answer.closed().await;
                let early = state
                    .lock()
                    .map_err(|_| "peer poisoned")?
                    .acknowledgements
                    .len();
                assert_eq!(early, 0, "first member cannot acknowledge its sibling");
                assert!(answer.send(IngressReceipt::Unknown).is_err());
            } else {
                let operation = format!("00000000-0000-4000-8000-00000000005{index}").parse()?;
                answer
                    .send(IngressReceipt::Registered(operation))
                    .map_err(|_| "receipt expired")?;
            }
        }
        let ack = Arc::clone(&state.lock().map_err(|_| "peer poisoned")?.ack_received);
        ack.notified().await;
        stop.stop().await?;
        let trace = state.lock().map_err(|_| "peer poisoned")?;
        assert_eq!(trace.acknowledgements.len(), 1);
        assert_eq!(trace.redeliveries.len(), 1);
        let ack = &trace.acknowledgements[0];
        assert!(ack.request_id.is_some());
        assert_eq!(ack.message_id.len(), 1);
        assert_eq!(
            ack.message_id[0],
            MessageIdData {
                ledger_id: 1,
                entry_id: 0,
                ..Default::default()
            }
        );
        assert_eq!(trace.redeliveries[0].message_ids, ack.message_id);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn send_error_and_permanent_rebuild_failure_keep_authorization_classification() -> TestResult
{
    for deny_rebuild in [false, true] {
        let peer = PeerState {
            send_error: Some(if deny_rebuild {
                ServerError::PersistenceError
            } else {
                ServerError::AuthorizationError
            }),
            deny_rebuild,
            ..Default::default()
        };
        with_peer(peer, |address, state| async move {
            let (handle, stop) = start(publisher(address)?).await?;
            let result = handle.submit_delivery(request()).await?.wait().await;
            assert!(
                matches!(result, Err(DeliveryError::ConfigurationRejected(_))),
                "unexpected delivery result {result:?}"
            );
            stop.stop().await?;
            let state = state.lock().map_err(|_| "peer poisoned")?;
            assert_eq!(state.send_requests, 1);
            assert_eq!(state.producers.len(), if deny_rebuild { 2 } else { 1 });
            Ok(())
        })
        .await?;
    }
    Ok(())
}

/// Use a real SDK readback context and replay the exact compressed SEND at its receipt position.
#[tokio::test]
async fn zstd_readback_uses_an_exclusive_cursor_and_closes_without_ack() -> TestResult {
    use ng_gateway_error::capability::CapabilityError;
    use ng_gateway_sdk::{
        admission::ByteLease,
        cancellation::Authority,
        capability::{Context, ResponseReservation},
        delivery::readback::{Locator, Observation, Reader, Request, Sink},
    };
    use std::collections::BTreeMap;
    struct Reservation(SdkBudget);
    impl ResponseReservation for Reservation {
        fn response_limit(&self) -> usize {
            4096
        }
        fn allocation_budget(&self) -> &SdkBudget {
            &self.0
        }
        fn reserve_response(&self, bytes: usize) -> Result<ByteLease, CapabilityError> {
            self.0
                .reserve(bytes)
                .ok_or(CapabilityError::ResourceExhausted {
                    resource: "readback fixture",
                })
        }
    }
    with_peer(PeerState::default(), |address, state| async move {
        let config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
            "connection": {"serviceUrl": address},
            "uplink": {"producer": {"compression": "zstd"}}
        }))?;
        let cancel = CancellationToken::new();
        let client = connect(&config.connection, Path::new("."), &cancel).await?;
        let mut cache = ProducerCache::new(client, config.uplink.producer.clone())?;
        let topic = "persistent://public/default/readback-partition-3";
        let body = vec![42; 131_072];
        let mut outbound = message(body.clone());
        outbound.event_time = Some(1234);
        let deadline = Instant::now() + Duration::from_secs(4);
        let receipt = cache
            .send(deadline, &cancel, topic.into(), outbound, None)
            .await?
            .await?;
        let id = receipt.message_id.ok_or("missing position")?;
        cache.close().await?;
        let encoding = state
            .lock()
            .map_err(|_| "peer poisoned")?
            .published
            .as_ref()
            .and_then(|payload| payload.metadata.compression);
        assert_eq!(encoding, Some(pulsar::proto::CompressionType::Zstd as i32));
        let locator = Locator::Pulsar {
            topic: topic.into(),
            ledger: id.ledger_id,
            entry: id.entry_id,
            partition: id.partition,
            batch: id.batch_index,
        };
        let expected = Observation::record(
            locator.clone(),
            &body,
            b"fixed-device",
            &BTreeMap::new(),
            1234,
        )?;
        let reader = Reader {
            identity: "fixture".into(),
            app_id: 201,
            revision: 1,
            sink: Sink::Pulsar,
            endpoint: address,
            device_id: None,
            entity: None,
            credential_file: None,
            max_bytes: 131_072,
            timeout_ms: 4000,
        };
        let budget = SdkBudget::try_new(1 << 20)?;
        let ctx = Context::new(
            deadline,
            Authority::new(budget.clone())?,
            Arc::new(Reservation(budget)),
        )?;
        let actual =
            crate::readback::read(&config, Path::new("."), Request { reader, locator }, &ctx)
                .await?;
        assert_eq!(
            serde_json::to_value(actual)?,
            serde_json::to_value(expected)?
        );
        let trace = state.lock().map_err(|_| "peer poisoned")?;
        let sub = trace
            .readback
            .as_ref()
            .ok_or("no non-durable subscription")?;
        assert_eq!(sub.sub_type, pulsar::SubType::Exclusive as i32);
        assert_eq!(sub.start_message_id.as_ref(), Some(&id));
        assert_eq!(trace.subscribed_topics, [topic]);
        assert_eq!(trace.metadata_requests, 0);
        assert!(trace.acknowledgements.is_empty());
        assert_eq!(trace.closed_consumers, [sub.consumer_id]);
        Ok(())
    })
    .await
}
