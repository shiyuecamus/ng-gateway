//! Isolated SDK supervisor/native peer; no Core, persistence, control or Host factory.
use super::*;
use crate::{
    attempt::PulsarAttempt,
    config::PulsarPluginConfig,
    connector::PulsarConnector,
    handle::{OutboundPublish, PulsarHandle},
    producer::ProducerCloseFailure,
    test_runtime::NoMetadataRuntime,
};
use ::chrono::Utc;
use ::tokio_util::sync::CancellationToken as SyncCancellationToken;
use ng_gateway_models::broker::{BrokerPosition, IngressReceipt};
use ng_gateway_northward_codec::payload::{
    compiled::{CompiledUplinkPlan, UplinkRouteSpec, UplinkRoutesSpec},
    UplinkEventKind, UplinkPayloadConfig,
};
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::{
    admission::ByteBudget as SdkBudget,
    cancellation::Cancellation,
    delivery::{DeliveryConfirmation, DeliveryFencing, DeliveryRequest, DeliveryTicket},
    error::NorthwardError,
    installation::InstallationRoot,
    northward::{
        envelope::northward::{NorthwardEnvelopePayloadRef, NorthwardEnvelopeRef},
        model::{Command, DeviceConnectedData, ServerRpcResponse},
        supervised::NorthwardHandle,
        types::TargetType,
        NorthwardData, NorthwardEvent, NorthwardInitContext,
    },
    retry::RetryPolicy,
    supervision::{
        observer::NoopObserverFactory,
        protocol::Connector,
        r#loop::{SupervisorHandle, SupervisorLoop, SupervisorParams},
        state::{FailureKind, FailurePhase, Phase},
    },
};
use pulsar::{
    error::ProducerError,
    proto::{MessageMetadata, SingleMessageMetadata},
    Error as PulsarError, Payload,
};
use std::{
    env as std_env,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    path::Path,
    time::Instant,
};
use tokio::{
    sync::mpsc,
    task::{self, JoinHandle},
    time,
};

/// Construct the real Pulsar connector with explicitly absent host services.
fn connector(address: String, budget: &SdkBudget) -> TestResult<PulsarConnector> {
    let mut config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
        "connection": {"serviceUrl": address}, "downlink": {"enabled": false}
    }))?;
    config.uplink.producer.close_timeout_ms = 2000;
    config.uplink.device_connected.enabled = true;
    config.uplink.device_connected.topic =
        "persistent://public/default/session-owner-partition-3".into();
    let (events_tx, _events_rx) = mpsc::channel(1);
    Ok(PulsarConnector::from_init({
        let allocation_budget = budget.clone();
        NorthwardInitContext {
            installation_root: InstallationRoot::new(
                &std_env::current_dir().expect("test launch directory"),
                &allocation_budget,
            )
            .expect("admitted test installation root"),
            allocation_budget,
            extension_store: Arc::new(NoMetadataRuntime),
            app_id: 192,
            app_name: "owned-native-fixture".into(),
            config: Arc::new(config),
            events_tx: events_tx.into(),
            runtime: Arc::new(NoMetadataRuntime),
            retry_policy: RetryPolicy::default(),
            observer_factory: Arc::new(NoopObserverFactory),
        }
    })?)
}

/// Actual SDK Session failure must remain a failure at the connector owner boundary.
#[tokio::test]
async fn connector_stop_preserves_original_association_after_session_exit() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        disconnect_after_receipt: true,
        ..PeerState::default()
    }));
    let cancel = CancellationToken::new();
    let peer_cancel = cancel.clone();
    let peer_state = Arc::clone(&state);
    let peer_address = address.clone();
    let peer = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                _ = peer_cancel.cancelled() => break,
                accepted = listener.accept(), if connections.len() < 8 => {
                    let (stream, _) = accepted?;
                    connections.spawn(serve_connection(stream, peer_address.clone(), Arc::clone(&peer_state), 0));
                }
                Some(done) = connections.join_next(), if !connections.is_empty() => { done??; }
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        TestResult::Ok(())
    });
    let result = time::timeout(Duration::from_secs(15), async {
        let original = SdkBudget::try_new(2 * 1024 * 1024)?;
        let connector = connector(address, &original)?;
        let (supervisor, mut states) =
            SupervisorLoop::new_noop(connector.clone(), SupervisorParams::default(), None);
        let supervisor = Arc::new(supervisor);
        let stop = Arc::clone(&supervisor).start();
        let handle = loop {
            if let Some(handle) = supervisor.load_handle() {
                break handle;
            }
            states.changed().await?;
        };
        let delivery = handle
            .submit_delivery(DeliveryRequest {
                delivery_id: Default::default(),
                data: Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
                    device_id: 1,
                    device_name: "device".into(),
                    device_type: "fixture".into(),
                })).into(),
                deadline: Instant::now() + Duration::from_secs(5),
                max_payload_bytes: 16384,
                fencing: DeliveryFencing::initial(0),
            })
            .await?;
        delivery.wait().await?;
        assert!(
            stop.stop().await.is_err(),
            "original association remains unconfirmed"
        );
        // run_loop has now dropped the failed Session. Connector still owns its attempt.
        assert!(
            matches!(
                connector.shutdown().await,
                Err(NorthwardError::ShutdownIncomplete { .. })
            ),
            "connector must not forget the necessary native producer after Session exit"
        );
        let attempt = connector.attempt.lock().await.as_ref().map(Shared::clone)
            .ok_or("connector lost its attempt owner")?;
        let origin = {
            let producer = attempt.producer.lock().await;
            let cache = producer.as_ref().ok_or("attempt lost its native cache")?;
            assert_eq!(cache.producers.len(), 1);
            match &cache.close_failure {
                Some(ProducerCloseFailure::Native(PulsarError::Producer(ProducerError::UnconfirmedAssociation(origin)))) => *origin,
                other => return Err(format!("missing typed original association: {other:?}").into()),
            }
        };
        assert!(!origin.connection_id.is_nil());
        let before = {
            let state = state.lock().map_err(|_| "peer state poisoned")?;
            assert_eq!(origin.producer_id, state.producer_names[0].0);
            (state.producer_names.len(), state.close_requests)
        };
        drop(supervisor);
        drop(stop);
        // A new actual SDK loop must refuse before making another native connection.
        let (next, mut next_states) = SupervisorLoop::new_noop(connector.clone(), SupervisorParams::default(), None);
        let next = Arc::new(next);
        let next_stop = Arc::clone(&next).start();
        loop {
            if next_states.borrow().phase == Phase::Failed { break; }
            next_states.changed().await?;
        }
        assert!(next.load_handle().is_none());
        assert!(next_stop.stop().await.is_err());
        let producer = attempt.producer.lock().await;
        let cache = producer.as_ref().ok_or("necessary cache was discarded")?;
        assert!(matches!(&cache.close_failure,
            Some(ProducerCloseFailure::Native(PulsarError::Producer(ProducerError::UnconfirmedAssociation(retained)))) if *retained == origin));
        assert_eq!(cache.producers.len(), 1);
        let state = state.lock().map_err(|_| "peer state poisoned")?;
        assert_eq!((state.producer_names.len(), state.close_requests), before);
        TestResult::Ok(())
    })
    .await;
    cancel.cancel();
    peer.await??;
    result??;
    Ok(())
}

/// Own all local peer connection tasks and close only this fixture's sockets.
pub(super) fn spawn_pending_data_peer(
    listener: TcpListener,
    address: String,
    state: Arc<Mutex<PeerState>>,
    cancel: CancellationToken,
) -> JoinHandle<TestResult> {
    tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                accepted = listener.accept(), if connections.len() < 8 => {
                    let (stream, _) = accepted?;
                    connections.spawn(serve_connection(stream, address.clone(), Arc::clone(&state), 0));
                }
                Some(done) = connections.join_next(), if !connections.is_empty() => {
                    if let Err(error) = done? {
                        // A client can retire its connection before a reply is written.
                        // Keep the listener available for the client's next attempt.
                        let retired = error.downcast_ref::<IoError>().is_some_and(|error| {
                            matches!(
                                error.kind(),
                                StdErrorKind::BrokenPipe | StdErrorKind::ConnectionReset
                            )
                        });
                        if !retired {
                            return Err(error);
                        }
                    }
                }
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        TestResult::Ok(())
    })
}

/// Exercise the production connector, Session publisher, native ACK and SDK ticket path.
async fn start_and_publish(
    connector: PulsarConnector,
) -> TestResult<(Arc<SupervisorLoop<PulsarConnector>>, SupervisorHandle)> {
    let (supervisor, mut states) =
        SupervisorLoop::new_noop(connector, SupervisorParams::default(), None);
    let supervisor = Arc::new(supervisor);
    let stop = Arc::clone(&supervisor).start();
    let handle = loop {
        if let Some(handle) = supervisor.load_handle() {
            break handle;
        }
        states.changed().await?;
    };
    handle
        .submit_delivery(DeliveryRequest {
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
        })
        .await?
        .wait()
        .await?;
    Ok((supervisor, stop))
}

/// A cancelled SDK stop observer leaves the actual close and cache owner in place.
#[tokio::test]
async fn cancelled_stop_observer_retains_pending_close_and_deadline_failure() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        hold_close: true,
        ..PeerState::default()
    }));
    let cancel = CancellationToken::new();
    let peer = spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(15), async {
        let original = SdkBudget::try_new(2 * 1024 * 1024)?;
        let connector = connector(address, &original)?;
        let (_supervisor, stop) = start_and_publish(connector.clone()).await?;
        assert!(time::timeout(Duration::from_millis(20), stop.stop())
            .await
            .is_err());
        loop {
            if state
                .lock()
                .map_err(|_| "peer state poisoned")?
                .close_requests
                > 0
            {
                break;
            }
            task::yield_now().await;
        }
        let attempt = connector
            .attempt
            .lock()
            .await
            .as_ref()
            .map(Shared::clone)
            .ok_or("attempt owner missing")?;
        assert!(
            attempt.producer.try_lock().is_err(),
            "publisher still owns the actual unfinished native close"
        );
        assert!(stop.stop().await.is_err());
        let producer = attempt.producer.lock().await;
        let cache = producer.as_ref().ok_or("native cache lost after timeout")?;
        assert_eq!(cache.producers.len(), 1);
        assert!(matches!(
            cache.close_failure,
            Some(ProducerCloseFailure::Deadline)
        ));
        drop(producer);
        let before = state
            .lock()
            .map_err(|_| "peer state poisoned")?
            .close_requests;
        assert!(connector.shutdown().await.is_err());
        assert_eq!(
            state
                .lock()
                .map_err(|_| "peer state poisoned")?
                .close_requests,
            before
        );
        TestResult::Ok(())
    })
    .await;
    cancel.cancel();
    peer.await??;
    result??;
    Ok(())
}

/// A local deadline may pass after a broker has accepted the physical SEND.
/// Exercise the real publisher and tracked native task, including shutdown.
#[tokio::test]
async fn accepted_send_outlives_deadline_and_shutdown_until_receipt() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let state = Arc::new(Mutex::new(PeerState {
        hold_command: Some((Type::Send, Arc::clone(&arrived), Arc::clone(&release))),
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(15), async {
        let original = SdkBudget::try_new(4 * 1024 * 1024)?;
        let baseline = original.used_bytes();
        let connector = connector(address, &original)?;
        let (supervisor, mut states) =
            SupervisorLoop::new_noop(connector.clone(), SupervisorParams::default(), None);
        let supervisor = Arc::new(supervisor);
        let stop = Arc::clone(&supervisor).start();
        let handle = loop {
            if let Some(h) = supervisor.load_handle() {
                break h;
            }
            states.changed().await?;
        };
        let deadline = Instant::now() + Duration::from_millis(450);
        let ticket = handle
            .submit_delivery(DeliveryRequest {
                delivery_id: Default::default(),
                data: Arc::new(NorthwardData::DeviceConnected(DeviceConnectedData {
                    device_id: 1,
                    device_name: "device".into(),
                    device_type: "fixture".into(),
                }))
                .into(),
                deadline,
                max_payload_bytes: 16384,
                fencing: DeliveryFencing::initial(0),
            })
            .await?;
        arrived.notified().await;
        assert!(Instant::now() < deadline);
        time::sleep_until(deadline.into()).await;
        let mut waiting = Box::pin(ticket.wait());
        assert!(time::timeout(Duration::from_millis(50), &mut waiting)
            .await
            .is_err());
        let mut retiring = Box::pin(stop.stop());
        assert!(time::timeout(Duration::from_millis(50), &mut retiring)
            .await
            .is_err());
        release.notify_one();
        let receipt = waiting.await?;
        assert_eq!(
            receipt.confirmation,
            DeliveryConfirmation::BrokerAcknowledged
        );
        retiring.await?;
        connector.shutdown().await?;
        drop(handle);
        drop(stop);
        drop(supervisor);
        drop(connector);
        assert_eq!(original.used_bytes(), baseline);
        let trace = state.lock().map_err(|_| "peer poisoned")?;
        assert_eq!(trace.original_sends.len(), 1);
        assert_eq!(trace.close_requests, 1);
        TestResult::Ok(())
    })
    .await;
    cancel.cancel();
    peer.await??;
    result??;
    Ok(())
}

/// Confirmed close permits a fresh SDK attempt and releases all original-domain owners.
#[tokio::test]
async fn confirmed_session_close_allows_next_attempt_and_recovers_original_domain() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState::default()));
    let cancel = CancellationToken::new();
    let peer = spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(15), async {
        let original = SdkBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let connector = connector(address, &original)?;
        for _ in 0..2 {
            let (supervisor, stop) = start_and_publish(connector.clone()).await?;
            stop.stop().await?;
            connector.shutdown().await?;
            let attempt = connector
                .attempt
                .lock()
                .await
                .as_ref()
                .map(Shared::clone)
                .ok_or("attempt owner missing")?;
            let producer = attempt.producer.lock().await;
            let cache = producer.as_ref().ok_or("closed cache missing")?;
            assert!(cache.producers.is_empty());
            assert!(cache.close_failure.is_none());
            drop(producer);
            drop(attempt);
            drop(stop);
            drop(supervisor);
        }
        assert_eq!(
            state
                .lock()
                .map_err(|_| "peer state poisoned")?
                .close_requests,
            2
        );
        drop(connector);
        assert_eq!(original.used_bytes(), root);
        TestResult::Ok(())
    })
    .await;
    cancel.cancel();
    peer.await??;
    result??;
    Ok(())
}

/// Full mailbox capacity must reject before the deliberately invalid mapping can run.
#[tokio::test]
async fn full_mailbox_refuses_before_mapping_evaluation() -> TestResult {
    let mut config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
        "connection": {"serviceUrl": "pulsar://127.0.0.1:1"}, "downlink": {"enabled": false}
    }))?;
    config.uplink.device_connected.enabled = true;
    config.uplink.device_connected.topic = "fixed".into();
    config.uplink.device_connected.key = "device".into();
    config.uplink.device_connected.payload = UplinkPayloadConfig::MappedJson {
        limits: Default::default(),
        config: [("value".into(), "unknown_fn(@)".into())]
            .into_iter()
            .collect(),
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
        msg: OutboundMessage {
            data_owner: None,
            payload: Vec::new(),
            partition_key: Some("device".into()),
            properties: HashMap::new(),
            event_time: None,
        },
        completion,
        deadline: Instant::now() + Duration::from_secs(5),
    })?;
    let handle = PulsarHandle::new(
        plan,
        194,
        "fixture".into(),
        Arc::new(NoMetadataRuntime),
        tx.clone(),
        Cancellation::from(SyncCancellationToken::new()),
        ByteBudget::try_new(1024 * 1024)?,
    );
    let request = || DeliveryRequest {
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
    };
    assert!(
        matches!(
            handle.submit_delivery(request()).await,
            Err(NorthwardError::QueueFull)
        ),
        "full count admission must happen before mapping compilation/evaluation"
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
    drop(rx);
    assert!(matches!(
        handle.submit_delivery(request()).await,
        Err(NorthwardError::NotConnected)
    ));
    Ok(())
}

/// Cancellation is original attempt authority even before the SDK receiver has been dropped.
#[tokio::test]
async fn cancelled_attempt_rejects_cpu_submission_before_native_work() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState::default()));
    let cancel = CancellationToken::new();
    let peer = spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result =
        time::timeout(Duration::from_secs(15), async {
            let original = SdkBudget::try_new(2 * 1024 * 1024)?;
            let connector = connector(address, &original)?;
            let (supervisor, mut states) =
                SupervisorLoop::new_noop(connector.clone(), SupervisorParams::default(), None);
            let supervisor = Arc::new(supervisor);
            let stop = Arc::clone(&supervisor).start();
            let handle = loop {
                if let Some(handle) = supervisor.load_handle() {
                    break handle;
                }
                states.changed().await?;
            };
            let attempt = connector
                .attempt
                .lock()
                .await
                .as_ref()
                .map(Shared::clone)
                .ok_or("attempt missing")?;
            attempt.cancel.cancel();
            // No yield separates original revocation and the CPU-only submit path.
            let submitted = handle
                .submit_delivery(DeliveryRequest {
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
                })
                .await;
            assert!(matches!(submitted,Err(NorthwardError::NotConnected)),
            "original attempt cancellation must stop CPU admission while receiver is still alive");
            stop.stop().await?;
            assert!(state
                .lock()
                .map_err(|_| "peer state poisoned")?
                .producer_names
                .is_empty());
            TestResult::Ok(())
        })
        .await;
    cancel.cancel();
    peer.await??;
    result??;
    Ok(())
}

/// Exhausting the actual init domain must refuse output capacity before native producer work.
#[tokio::test]
async fn original_domain_refuses_encoded_backing_before_queue_and_recovers() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState::default()));
    let cancel = CancellationToken::new();
    let peer = spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(15), async {
        let original = SdkBudget::try_new(2 * 1024 * 1024)?;
        let connector = connector(address, &original)?;
        let (supervisor, mut states) =
            SupervisorLoop::new_noop(connector.clone(), SupervisorParams::default(), None);
        let supervisor = Arc::new(supervisor);
        let stop = Arc::clone(&supervisor).start();
        let handle = loop {
            if let Some(handle) = supervisor.load_handle() {
                break handle;
            }
            states.changed().await?;
        };
        let request = || DeliveryRequest {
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
        };
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("pressure reservation")?;
        let refused = handle.submit_delivery(request()).await;
        assert!(
            matches!(refused, Err(NorthwardError::MemoryAdmission { .. })),
            "encoded backing must use the actual original init budget before queue/native work"
        );
        assert!(state
            .lock()
            .map_err(|_| "peer poisoned")?
            .producer_names
            .is_empty());
        drop(pressure);
        handle.submit_delivery(request()).await?.wait().await?;
        stop.stop().await?;
        TestResult::Ok(())
    })
    .await;
    cancel.cancel();
    peer.await??;
    result??;
    Ok(())
}

/// A real connection must reject a declared frame before waiting for its withheld body.
#[tokio::test]
async fn configured_frame_limit_rejects_header_before_waiting_for_body() -> TestResult {
    for declared in [1021, u32::MAX] {
        reject_declared_frame_before_body(declared).await?;
    }
    Ok(())
}

/// Keep both the exact configured boundary and the maximum protocol header counterexample.
async fn reject_declared_frame_before_body(declared: u32) -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        declared_connect_remaining: Some(declared),
        ..PeerState::default()
    }));
    let peer_cancel = CancellationToken::new();
    let peer = spawn_pending_data_peer(listener, address.clone(), state, peer_cancel.clone());
    let config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
        "connection": {"serviceUrl": address, "maxFrameBytes": 1024},
        "downlink": {"enabled": false}
    }))?;
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let root = original.used_bytes();
    let attempt =
        PulsarAttempt::new(&original, &config.connection, CancellationToken::new()).await?;
    let response = time::timeout(
        Duration::from_secs(1),
        attempt.connect(
            &config.connection,
            &config.uplink.producer,
            Path::new(env!("CARGO_MANIFEST_DIR")),
        ),
    )
    .await;
    let cleanup = attempt.shutdown().await;
    drop(attempt);
    peer_cancel.cancel();
    peer.await??;
    cleanup?;
    assert!(
        matches!(response, Ok(Err(NorthwardError::RuntimeError { ref reason })) if reason.contains("frame")),
        "original configured frame ceiling must reject the declared frame before body wait"
    );
    assert_eq!(original.used_bytes(), root);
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
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let event = NorthwardEvent::RpcResponseReceived(ServerRpcResponse {
        request_id: "partition-proof".into(),
        target_type: TargetType::Gateway,
        result: Some(serde_json::json!({"state": "ready"})),
        error: None,
        timestamp: Utc::now(),
    });
    let envelope = NorthwardEnvelopeRef::boot(NorthwardEnvelopePayloadRef::Event(&event));
    let state = Arc::new(Mutex::new(PeerState {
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
            data_owner: None,
        }],
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(15), async {
        let original = SdkBudget::try_new(8 * 1024 * 1024)?;
        let root = original.used_bytes();
        let config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
            "connection": {"serviceUrl": address}, "uplink": {"enabled": false},
            "downlink": {"enabled": true, "maxPhysicalConsumers": expected_topics.len(), "maxSubscriptionTopicBytes": 4096,
                "receiverQueueSize": 4, "rpcResponseReceived": {"enabled": true,
                    "topic": "persistent://public/default/partition-proof", "ackPolicy": "on_success"}}
        }))?;
        let (events_tx, mut events) = mpsc::channel(4);
        let connector = PulsarConnector::from_init({ let allocation_budget=original.clone(); NorthwardInitContext { installation_root:InstallationRoot::new(&std_env::current_dir().expect("test launch directory"), &allocation_budget).expect("admitted test installation root"),
            allocation_budget, extension_store: Arc::new(NoMetadataRuntime), app_id: 201,
            app_name: "partitioned-downlink-fixture".into(), config: Arc::new(config), events_tx: events_tx.into(),
            runtime: Arc::new(NoMetadataRuntime), retry_policy: RetryPolicy::default(),
            observer_factory: Arc::new(NoopObserverFactory),
        } })?;
        let (supervisor, mut states) = SupervisorLoop::new_noop(connector, SupervisorParams::default(), None);
        let supervisor = Arc::new(supervisor);
        let stop = Arc::clone(&supervisor).start();
        loop {
            if supervisor.load_handle().is_some() { break; }
            states.changed().await?;
        }
        let received = time::timeout(Duration::from_secs(1), events.recv()).await;
        let delivered = matches!(received.map(|event| event.and_then(|ingress| ingress.into_parts().0.event.ok())), Ok(Some(NorthwardEvent::RpcResponseReceived(ref value))) if value.request_id=="partition-proof");
        let acked = if delivered {
            time::timeout(Duration::from_secs(1), async {
                loop {
                    if state.lock().map_err(|_| "peer poisoned")?.consumer_acks != 0 {
                        return TestResult::Ok(());
                    }
                    task::yield_now().await;
                }
            }).await.is_ok_and(|result| result.is_ok())
        } else {
            false
        };
        stop.stop().await?;
        supervisor.shutdown_connector().await?;
        drop(stop); drop(supervisor);
        let (metadata_requests, mut names) = {
            let state = state.lock().map_err(|_| "peer poisoned")?;
            (state.metadata_requests, state.subscribed_topics.clone())
        };
        names.sort();
        let restored = original.used_bytes() == root;
        TestResult::Ok((delivered, acked, metadata_requests, names, restored))
    }).await;
    cancel.cancel();
    peer.await??;
    let (delivered, acked, metadata_requests, names, restored) = result??;
    assert_eq!(
        metadata_requests, 1,
        "native constructors must keep the frozen routes"
    );
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    assert_eq!(names.as_slice(), expected_topics);
    assert!(
        delivered && acked,
        "the frozen downlink must deliver before ACK"
    );
    assert!(
        restored,
        "closing the supervisor must return the original budget"
    );
    Ok(())
}

/// Both discovery limits refuse before native subscriptions or a published Ready handle.
#[tokio::test]
async fn discovery_limits_refuse_before_subscribe_and_ready() -> TestResult {
    for (max_consumers, byte_limit, alias) in [(1, 4096, false), (4, 80, false), (4, 4096, true)] {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = format!("pulsar://{}", listener.local_addr()?);
        let state = Arc::new(Mutex::new(PeerState {
            advertised_partitions: Some(2),
            ..Default::default()
        }));
        let cancel = CancellationToken::new();
        let peer = spawn_pending_data_peer(
            listener,
            address.clone(),
            Arc::clone(&state),
            cancel.clone(),
        );
        let result = time::timeout(Duration::from_secs(10), async {
            let original = SdkBudget::try_new(8 * 1024 * 1024)?;
            let root = original.used_bytes();
            let config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
                "connection": {"serviceUrl": address}, "uplink": {"enabled": false},
                "downlink": {"enabled": true, "maxPhysicalConsumers": max_consumers,
                    "maxSubscriptionTopicBytes": byte_limit, "receiverQueueSize": 4,
                    "rpcResponseReceived": {"enabled": true, "topic": "persistent://public/default/partition-proof"},
                    "commandReceived": {"enabled": alias, "topic": "persistent://public/default/partition-proof-partition-0"}}
            }))?;
            let (events_tx, _events) = mpsc::channel(1);
            let connector = PulsarConnector::from_init({ let allocation_budget=original.clone(); NorthwardInitContext { installation_root:InstallationRoot::new(&std_env::current_dir().expect("test launch directory"), &allocation_budget).expect("admitted test installation root"),
                allocation_budget, extension_store: Arc::new(NoMetadataRuntime), app_id: 201,
                app_name: "bounded-discovery-fixture".into(), config: Arc::new(config), events_tx: events_tx.into(),
                runtime: Arc::new(NoMetadataRuntime), retry_policy: RetryPolicy::default(),
                observer_factory: Arc::new(NoopObserverFactory),
            } })?;
            let (supervisor, mut states) = SupervisorLoop::new_noop(connector, SupervisorParams::default(), None);
            let supervisor = Arc::new(supervisor);
            let stop = Arc::clone(&supervisor).start();
            let failed = loop {
                let observed = Arc::clone(&states.borrow());
                if observed.phase == Phase::Failed { break observed; }
                states.changed().await?;
            };
            let failure = failed.last_failure.as_ref().ok_or("missing original discovery refusal")?;
            assert_eq!(failure.kind, FailureKind::Fatal);
            assert_eq!(failure.phase, FailurePhase::Init);
            let expected = if alias { "multiple logical routes resolve" } else if max_consumers == 1 {
                "consumer partition count exceeds" } else { "subscription topic byte quota exceeded" };
            assert!(failure.summary.contains(expected), "unexpected discovery refusal: {}", failure.summary);
            let ready = supervisor.load_handle().is_some();
            let subscriptions = state.lock().map_err(|_| "peer poisoned")?.consumer_subscriptions;
            stop.stop().await?; supervisor.shutdown_connector().await?;
            drop(stop); drop(supervisor);
            assert!(!ready, "refused discovery cannot publish a Ready handle");
            assert_eq!(subscriptions, 0, "refusal precedes any native Subscribe");
            assert_eq!(original.used_bytes(), root);
            TestResult::Ok(())
        }).await;
        cancel.cancel();
        let peer_result = peer.await?;
        result??;
        if let Err(error) = peer_result {
            let expected = error.downcast_ref::<IoError>().is_some_and(|error| {
                matches!(
                    error.kind(),
                    StdErrorKind::BrokenPipe
                        | StdErrorKind::ConnectionReset
                        | StdErrorKind::UnexpectedEof
                )
            });
            if !expected {
                return Err(error);
            }
            eprintln!("Expected peer retirement after proven SDK discovery refusal: {error}");
        }
    }
    Ok(())
}

/// The connector retains the canceled init's original Subscribe and shutdown failure.
#[tokio::test]
async fn stopping_sdk_init_joins_original_subscription_rollback() -> TestResult {
    let topic = "persistent://public/default/sdk-init-subscribe-owner";
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        advertised_partitions: Some(0),
        hold_subscribe_topic: Some(topic.into()),
        reject_consumer_close: true,
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = SdkBudget::try_new(8 * 1024 * 1024)?;
        let root = original.used_bytes();
        let config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
            "connection": {"serviceUrl": address}, "uplink": {"enabled": false},
            "downlink": {"enabled": true, "maxPhysicalConsumers": 1,
                "receiverQueueSize": 4, "rpcResponseReceived": {"enabled": true, "topic": topic}}
        }))?;
        let (events_tx, _events) = mpsc::channel(1);
        let connector = PulsarConnector::from_init({
            let allocation_budget = original.clone();
            NorthwardInitContext {
                installation_root: InstallationRoot::new(
                    &std_env::current_dir().expect("test launch directory"),
                    &allocation_budget,
                )
                .expect("admitted test installation root"),
                allocation_budget,
                extension_store: Arc::new(NoMetadataRuntime),
                app_id: 205,
                app_name: "init-rollback-fixture".into(),
                config: Arc::new(config),
                events_tx: events_tx.into(),
                runtime: Arc::new(NoMetadataRuntime),
                retry_policy: RetryPolicy::default(),
                observer_factory: Arc::new(NoopObserverFactory),
            }
        })?;
        let (supervisor, _states) =
            SupervisorLoop::new_noop(connector.clone(), SupervisorParams::default(), None);
        let supervisor = Arc::new(supervisor);
        let stop = Arc::clone(&supervisor).start();
        loop {
            if state
                .lock()
                .map_err(|_| "peer poisoned")?
                .consumer_subscriptions
                == 1
            {
                break;
            }
            task::yield_now().await;
        }
        let published = supervisor.load_handle().is_some();
        let failed = stop.stop().await.is_err();
        let repeated = connector.shutdown().await;
        let retained = matches!(repeated, Err(NorthwardError::ShutdownIncomplete { reason })
            if reason.contains("consumer association remains unconfirmed"));
        let original_close = {
            let state = state.lock().map_err(|_| "peer poisoned")?;
            state.consumer_subscribe_ids.len() == 1
                && state.consumer_close_ids.len() == 1
                && state.consumer_close_ids[0] == state.consumer_subscribe_ids[0].1
        };
        drop(stop);
        drop(supervisor);
        drop(connector);
        TestResult::Ok((
            published,
            failed,
            retained,
            original_close,
            original.used_bytes() == root,
        ))
    })
    .await;
    cancel.cancel();
    peer.await??;
    let (published, failed, retained, original_close, restored) = result??;
    assert!(!published && failed && retained && original_close && restored);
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
        data_owner: None,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        consumer_payloads: vec![make()],
        repeat_entry: Some(make()),
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result=time::timeout(Duration::from_secs(15),async{
        let original=SdkBudget::try_new(16*1024*1024)?;
        let root=original.used_bytes();
        let config:PulsarPluginConfig=serde_json::from_value(serde_json::json!({
            "connection":{"serviceUrl":address},"uplink":{"enabled":false},
            "downlink":{"enabled":true,"receiverQueueSize":4,"controlRegistrationTimeoutMs":300,"negativeAckRedeliveryDelayMs":30,
                "commandReceived":{"enabled":true,"topic":"persistent://public/default/batched-control","ackPolicy":"on_success","failurePolicy":"error"}}
        }))?;
        let (events_tx, mut events) = mpsc::channel(4);
        let connector = PulsarConnector::from_init({ let allocation_budget=original.clone(); NorthwardInitContext { installation_root:InstallationRoot::new(&std_env::current_dir().expect("test launch directory"), &allocation_budget).expect("admitted test installation root"),
            allocation_budget, extension_store: Arc::new(NoMetadataRuntime), app_id: 201,
            app_name: "partitioned-downlink-fixture".into(), config: Arc::new(config), events_tx: events_tx.into(),
            runtime: Arc::new(NoMetadataRuntime), retry_policy: RetryPolicy::default(),
            observer_factory: Arc::new(NoopObserverFactory),
        } })?;
        let (supervisor, mut states) = SupervisorLoop::new_noop(connector, SupervisorParams::default(), None);
        let supervisor = Arc::new(supervisor);
        let stop = Arc::clone(&supervisor).start();
        loop {
            if supervisor.load_handle().is_some() { break; }
            states.changed().await?;
        }

        for index in [0,1,0,1]{
            let (input,slot,owner)=time::timeout(Duration::from_secs(2),events.recv()).await?.ok_or("no message")?.into_parts();
            let rpc=match input.event.map_err(|_|"malformed command")?{
               NorthwardEvent::CommandReceived(cmd)=>cmd,
               _=>return Err("wrong event type".into()),
            };
            assert_eq!(rpc.correlation_id,format!("batch-{index}"));
            assert!(matches!(input.broker.ok_or("missing position")?.position,
               BrokerPosition::Pulsar{ledger:1,entry:0,batch_index:Some(member),..} if member==index));
            let answer=slot.ok_or("missing registration observer")?;
            let retry=!state.lock().map_err(|_|"peer poisoned")?.redeliveries.is_empty();
            if index==1&&!retry{
                time::sleep(Duration::from_millis(100)).await;
                let early=state.lock().map_err(|_|"peer poisoned")?.consumer_acks;
                assert_eq!(early,0,"first member cannot acknowledge its sibling");
                time::sleep(Duration::from_millis(260)).await;
                assert!(answer.send(IngressReceipt::Unknown).is_err());
            }else{
                answer.send(IngressReceipt::Registered(format!("00000000-0000-4000-8000-00000000005{index}").parse()?)).map_err(|_|"receipt expired")?;
            }
            drop((owner,rpc));
        }
        time::timeout(Duration::from_secs(2),async{
            loop{
                if state.lock().map_err(|_|"peer poisoned")?.consumer_acks!=0{break;}
                task::yield_now().await;
            }
            TestResult::Ok(())
        }).await??;
        stop.stop().await?;
        drop(stop);drop(supervisor);drop(events);drop(states);
        let trace=state.lock().map_err(|_|"peer poisoned")?;
        assert_eq!(trace.acknowledgements.len(),1);
        assert_eq!(trace.redeliveries.len(),1);
        let ack=&trace.acknowledgements[0];
        assert!(ack.request_id.is_some());
        assert_eq!(ack.message_id.len(),1);
        assert_eq!(ack.message_id[0],MessageIdData{ledger_id:1,entry_id:0,..Default::default()});
        assert_eq!(trace.redeliveries[0].message_ids,ack.message_id);
        assert_eq!(original.used_bytes(),root);
        TestResult::Ok(())
    }).await;
    cancel.cancel();
    peer.await??;
    result??;
    Ok(())
}
