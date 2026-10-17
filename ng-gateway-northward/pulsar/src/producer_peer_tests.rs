//! A local protocol peer verifies construction against racing partition metadata.

use super::ProducerCache;
use crate::{config::PulsarProducerConfig, handle::OutboundMessage};
use prost::Message;
use pulsar::{
    proto::{self, base_command::Type, BaseCommand},
    Pulsar, TokioExecutor,
};
use std::{
    collections::{BTreeMap, HashMap},
    error::Error,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Default)]
struct PeerState {
    metadata_requests: usize,
    producers: BTreeMap<u64, String>,
    producer_names: Vec<(u64, String)>,
    disconnect_after_receipt: bool,
    hold_close: bool,
    close_requests: usize,
    wrong_reclaimed_name: bool,
    interrupt_handshakes_after_receipt: usize,
    pending_handshake_interruptions: usize,
    interrupted_handshakes: usize,
    deny_reclaimed_auth: bool,
    authentication_rejections: usize,
}

async fn read_command(stream: &mut TcpStream) -> TestResult<Option<BaseCommand>> {
    let size = match stream.read_u32().await {
        Ok(size) => size as usize,
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !(4..=65536).contains(&size) {
        return Err("peer frame exceeded test budget".into());
    }
    let mut frame = vec![0; size];
    stream.read_exact(&mut frame).await?;
    let command_len = u32::from_be_bytes(frame[..4].try_into()?) as usize;
    let command = frame
        .get(4..4 + command_len)
        .ok_or("truncated peer command")?;
    Ok(Some(BaseCommand::decode(command)?))
}

async fn write_command(stream: &mut TcpStream, command: BaseCommand) -> TestResult {
    let command = command.encode_to_vec();
    stream.write_u32((command.len() + 4).try_into()?).await?;
    stream.write_u32(command.len().try_into()?).await?;
    stream.write_all(&command).await?;
    Ok(())
}

async fn serve_connection(
    mut stream: TcpStream,
    address: String,
    state: Arc<Mutex<PeerState>>,
) -> TestResult {
    while let Some(command) = read_command(&mut stream).await? {
        let disconnect_after_response = if Type::try_from(command.r#type)? == Type::Send {
            let mut state = state.lock().map_err(|_| "peer state poisoned")?;
            let disconnect = std::mem::take(&mut state.disconnect_after_receipt);
            if disconnect {
                state.pending_handshake_interruptions = state.interrupt_handshakes_after_receipt;
            }
            disconnect
        } else {
            false
        };
        let response = match Type::try_from(command.r#type)? {
            Type::Connect => {
                let denied = {
                    let mut state = state.lock().map_err(|_| "peer state poisoned")?;
                    if state.pending_handshake_interruptions > 0 {
                        state.pending_handshake_interruptions -= 1;
                        state.interrupted_handshakes += 1;
                        return Ok(());
                    }
                    let denied = state.deny_reclaimed_auth && !state.producer_names.is_empty();
                    if denied {
                        state.authentication_rejections += 1;
                    }
                    denied
                };
                if denied {
                    BaseCommand {
                        r#type: Type::Error as i32,
                        error: Some(proto::CommandError {
                            request_id: 0,
                            error: proto::ServerError::AuthenticationError as i32,
                            message: "close recovery authentication denied".into(),
                        }),
                        ..Default::default()
                    }
                } else {
                    BaseCommand {
                        r#type: Type::Connected as i32,
                        connected: Some(proto::CommandConnected {
                            server_version: "metadata-race-peer".into(),
                            protocol_version: Some(21),
                            max_message_size: Some(65536),
                        }),
                        ..Default::default()
                    }
                }
            }
            Type::PartitionedMetadata => {
                let request = command
                    .partition_metadata
                    .ok_or("missing metadata command")?;
                let partitions = {
                    let mut state = state.lock().map_err(|_| "peer state poisoned")?;
                    state.metadata_requests += 1;
                    // Metadata changes immediately after the gateway's one route
                    // lookup. Any constructor relookup would see 64 partitions.
                    if state.metadata_requests == 1 {
                        0
                    } else {
                        64
                    }
                };
                BaseCommand { r#type: Type::PartitionedMetadataResponse as i32, partition_metadata_response: Some(proto::CommandPartitionedTopicMetadataResponse { request_id: request.request_id, partitions: Some(partitions), response: Some(proto::command_partitioned_topic_metadata_response::LookupType::Success as i32), ..Default::default() }), ..Default::default() }
            }
            Type::Lookup => {
                let request = command.lookup_topic.ok_or("missing lookup command")?;
                BaseCommand {
                    r#type: Type::LookupResponse as i32,
                    lookup_topic_response: Some(proto::CommandLookupTopicResponse {
                        request_id: request.request_id,
                        broker_service_url: Some(address.clone()),
                        response: Some(
                            proto::command_lookup_topic_response::LookupType::Connect as i32,
                        ),
                        authoritative: Some(true),
                        proxy_through_service_url: Some(false),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            }
            Type::Producer => {
                let request = command.producer.ok_or("missing producer command")?;
                let mut name = request
                    .producer_name
                    .unwrap_or_else(|| format!("peer-{}", request.producer_id));
                {
                    let mut state = state.lock().map_err(|_| "peer state poisoned")?;
                    if state.wrong_reclaimed_name && !state.producer_names.is_empty() {
                        name = "different-owner".into();
                    }
                    state.producers.insert(request.producer_id, request.topic);
                    state
                        .producer_names
                        .push((request.producer_id, name.clone()));
                }
                BaseCommand {
                    r#type: Type::ProducerSuccess as i32,
                    producer_success: Some(proto::CommandProducerSuccess {
                        request_id: request.request_id,
                        producer_name: name,
                        producer_ready: Some(true),
                        last_sequence_id: Some(-1),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            }
            Type::Send => {
                let request = command.send.ok_or("missing send command")?;
                BaseCommand {
                    r#type: Type::SendReceipt as i32,
                    send_receipt: Some(proto::CommandSendReceipt {
                        producer_id: request.producer_id,
                        sequence_id: request.sequence_id,
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            }
            Type::CloseProducer => {
                let request = command.close_producer.ok_or("missing close command")?;
                {
                    let mut state = state.lock().map_err(|_| "peer state poisoned")?;
                    state.close_requests += 1;
                    if state.hold_close {
                        continue;
                    }
                }
                BaseCommand {
                    r#type: Type::Success as i32,
                    success: Some(proto::CommandSuccess {
                        request_id: request.request_id,
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            }
            Type::Ping => BaseCommand {
                r#type: Type::Pong as i32,
                pong: Some(proto::CommandPong {}),
                ..Default::default()
            },
            kind => return Err(format!("unexpected peer command {kind:?}").into()),
        };
        write_command(&mut stream, response).await?;
        if disconnect_after_response {
            return Ok(());
        }
    }
    Ok(())
}

/// Verify closure requires a broker acknowledgement even after the original TCP disappears.
async fn verify_close_after_transport_loss(scenario: CloseScenario) -> TestResult {
    let hold_close = matches!(scenario, CloseScenario::MissingAck);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        disconnect_after_receipt: !hold_close,
        hold_close,
        wrong_reclaimed_name: matches!(scenario, CloseScenario::WrongIdentity),
        interrupt_handshakes_after_receipt: usize::from(matches!(
            scenario,
            CloseScenario::HandshakeInterrupted
        )) * 2,
        deny_reclaimed_auth: matches!(scenario, CloseScenario::AuthenticationDenied),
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
                    connections.spawn(serve_connection(stream, peer_address.clone(), Arc::clone(&peer_state)));
                }
                Some(result) = connections.join_next(), if !connections.is_empty() => { result??; }
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        TestResult::Ok(())
    });
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        let client = Pulsar::builder(address, TokioExecutor).build().await?;
        let mut cache = ProducerCache::new(
            client,
            PulsarProducerConfig {
                close_timeout_ms: if hold_close { 50 } else { 2000 },
                ..PulsarProducerConfig::default()
            },
        )?;
        let topic = "persistent://public/default/close-ownership";
        let message = || OutboundMessage {
            payload: b"state".to_vec(),
            partition_key: Some("device".into()),
            properties: HashMap::new(),
            event_time: Some(123),
        };
        cache.send(topic.into(), message()).await?.await?;
        if matches!(scenario, CloseScenario::MissingAck | CloseScenario::WrongIdentity | CloseScenario::AuthenticationDenied) {
            let error = cache.close().await;
            if matches!(scenario, CloseScenario::WrongIdentity) {
                assert!(matches!(error, Err(ng_gateway_sdk::error::NorthwardError::ShutdownIncomplete { reason }) if reason.contains("changed the producer identity")));
            } else if matches!(scenario, CloseScenario::AuthenticationDenied) {
                assert!(matches!(error, Err(ng_gateway_sdk::error::NorthwardError::ShutdownIncomplete { reason }) if reason.contains("AuthenticationError")));
                let state = state.lock().map_err(|_| "peer state poisoned")?;
                assert_eq!(state.authentication_rejections, 1);
            } else {
                assert!(matches!(
                    error,
                    Err(ng_gateway_sdk::error::NorthwardError::ShutdownIncomplete { .. })
                ));
            }
            assert_eq!(cache.producers.len(), 1);
            assert!(matches!(
                cache.send(topic.into(), message()).await,
                Err(ng_gateway_sdk::delivery::DeliveryError::Permanent(_))
            ));
        } else {
            cache.close().await?;
            assert!(cache.producers.is_empty());
            let state = state.lock().map_err(|_| "peer state poisoned")?;
            assert_eq!(state.producer_names.len(), 2);
            assert_eq!(state.producer_names[0], state.producer_names[1]);
            assert_eq!(state.close_requests, 1);
            if matches!(scenario, CloseScenario::HandshakeInterrupted) {
                assert_eq!(state.interrupted_handshakes, 2);
            }
        }
        TestResult::Ok(())
    })
    .await;
    cancel.cancel();
    peer.await??;
    result??;
    Ok(())
}

#[tokio::test]
async fn transport_loss_reclaims_original_producer_before_confirmed_close() -> TestResult {
    verify_close_after_transport_loss(CloseScenario::TransportLost).await
}

#[tokio::test]
async fn absent_close_ack_retains_owner_and_rejects_new_delivery() -> TestResult {
    verify_close_after_transport_loss(CloseScenario::MissingAck).await
}

/// A broker may not silently substitute another producer during close recovery.
#[derive(Clone, Copy)]
enum CloseScenario {
    TransportLost,
    MissingAck,
    WrongIdentity,
    HandshakeInterrupted,
    AuthenticationDenied,
}

#[tokio::test]
async fn changed_reclaimed_identity_never_confirms_close() -> TestResult {
    verify_close_after_transport_loss(CloseScenario::WrongIdentity).await
}

#[tokio::test]
async fn close_recovery_retries_interrupted_handshake() -> TestResult {
    verify_close_after_transport_loss(CloseScenario::HandshakeInterrupted).await
}

#[tokio::test]
async fn close_recovery_keeps_authentication_failure_permanent() -> TestResult {
    verify_close_after_transport_loss(CloseScenario::AuthenticationDenied).await
}

async fn verify_metadata_race(topic: &str, expected_metadata_requests: usize) -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState::default()));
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
                    connections.spawn(serve_connection(stream, peer_address.clone(), Arc::clone(&peer_state)));
                }
                Some(result) = connections.join_next(), if !connections.is_empty() => { result??; }
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        TestResult::Ok(())
    });
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        let client = Pulsar::builder(address, TokioExecutor).build().await?;
        let mut cache = ProducerCache::new(
            client,
            PulsarProducerConfig {
                max_cached_topics: 1,
                max_physical_producers: 1,
                ..PulsarProducerConfig::default()
            },
        )?;
        for _ in 0..3 {
            let message = OutboundMessage {
                payload: b"state".to_vec(),
                partition_key: Some("fixed-device".into()),
                properties: HashMap::new(),
                event_time: None,
            };
            cache.send(topic.into(), message).await?.await?;
        }
        assert_eq!(cache.routes.get(topic), Some(&0));
        assert_eq!(cache.producers.len(), 1);
        assert!(cache
            .producers
            .values()
            .all(|producer| producer.partitions().is_none()));
        cache.close().await?;
        let state = state.lock().map_err(|_| "peer state poisoned")?;
        assert_eq!(
            state.metadata_requests, expected_metadata_requests,
            "single-topic construction must never relookup partition metadata"
        );
        assert_eq!(state.producers.len(), 1);
        assert!(state.producers.values().all(|created| created == topic));
        TestResult::Ok(())
    })
    .await;
    cancel.cancel();
    peer.await??;
    result??;
    Ok(())
}

#[tokio::test]
async fn metadata_race_cannot_expand_one_owned_producer() -> TestResult {
    verify_metadata_race("persistent://public/default/racing-metadata", 1).await
}

#[tokio::test]
async fn only_an_exact_numeric_physical_partition_suffix_skips_metadata() -> TestResult {
    for topic in [
        "persistent://public/default/racing-partition-metadata",
        "persistent://tenant-partition-12/default/racing-metadata",
        "persistent://public/default/racing-partition-4294967296",
    ] {
        verify_metadata_race(topic, 1).await?;
    }
    verify_metadata_race("persistent://public/default/racing-partition-3", 0).await
}
