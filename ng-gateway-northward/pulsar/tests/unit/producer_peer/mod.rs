//! A local protocol peer verifies construction against racing partition metadata.

use super::ProducerCache;
use crate::{
    attempt::PulsarAttempt,
    config::{PulsarCompression, PulsarPluginConfig, PulsarProducerConfig, SubscriptionLimits},
    executor::PulsarExecutor,
    handle::OutboundMessage,
    payload::EncodedPayload,
    producer::peer_tests::session_owner_tests as peer_tests_session_owner_tests,
    subscription::DownlinkSubscription,
};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use ng_gateway_northward_codec::downlink::{DownlinkKind, DownlinkRouteTable, EventDownlink};
use ng_gateway_plugin_runtime::budget;
use ng_gateway_runtime::{admission::ByteBudget, allocation::BackingOwner};
use ng_gateway_sdk::{
    admission::ByteBudget as AdmissionByteBudget, delivery::DeliveryError, error::NorthwardError,
    northward::event_ingress::NorthwardEventSender,
};
use prost::Message;
use pulsar::{
    compression::Compression,
    consumer::ExactConsumerBuild,
    error::{ConnectionError, ConsumerError, ProducerError, ServiceDiscoveryError},
    message::{self as pulsar_message, Message as MessageMessage},
    producer::Message as ProducerMessage,
    proto::{
        base_command::Type,
        command_lookup_topic_response::LookupType as CommandLookupTopicResponseLookupType,
        command_partitioned_topic_metadata_response::LookupType, BaseCommand, CommandAck,
        CommandAckResponse, CommandCloseConsumer, CommandCloseProducer, CommandConnected,
        CommandError, CommandLookupTopicResponse, CommandMessage,
        CommandPartitionedTopicMetadataResponse, CommandPong, CommandProducerSuccess,
        CommandReachedEndOfTopic, CommandRedeliverUnacknowledgedMessages, CommandSendError,
        CommandSendReceipt, CommandSuccess, CompressionType, MessageIdData, MessageMetadata,
        ServerError,
    },
    ConsumerMessageLimits, ConsumerOptions, Error as PulsarError, Payload, ProducerOptions, Pulsar,
    RequestLimits, TokioExecutor,
};
use std::{
    collections::{BTreeMap, HashMap},
    error::Error,
    io::{ErrorKind as StdErrorKind, Write},
    mem,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, Notify},
    task::{self as tokio_task, JoinHandle, JoinSet},
    time,
};
use tokio_util::{codec::Encoder, sync::CancellationToken};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Debug, Default)]
struct PeerState {
    /// Hold one fully received native command before releasing the peer's reply.
    hold_command: Option<(Type, Arc<Notify>, Arc<Notify>)>,
    connect_requests: usize,
    metadata_requests: usize,
    advertised_partitions: Option<u32>,
    partitions_after_first_lookup: Option<u32>,
    subscribed_topics: Vec<String>,
    consumer_payloads: Vec<Payload>,
    consumer_flows: Vec<u32>,
    consumer_acks: usize,
    acknowledgements: Vec<CommandAck>,
    redeliveries: Vec<CommandRedeliverUnacknowledgedMessages>,
    repeat_entry: Option<Payload>,
    consumer_subscriptions: usize,
    consumer_subscribe_ids: Vec<(String, u64)>,
    consumer_close_ids: Vec<u64>,
    hold_subscribe_topic: Option<String>,
    held_subscribe_requests: Vec<u64>,
    release_subscribe_replies_on_lookup: bool,
    late_subscribe_replies: usize,
    reject_subscribe_topic: Option<String>,
    consumer_close_release: Option<Arc<Notify>>,
    consumer_transport_loss_on_flow: bool,
    consumer_broker_close_on_flow: bool,
    consumer_end_on_flow: bool,
    reject_consumer_close: bool,
    producers: BTreeMap<u64, String>,
    producer_names: Vec<(u64, String)>,
    producer_schema_version: Option<Vec<u8>>,
    disconnect_after_receipt: bool,
    hold_close: bool,
    /// Only this fixture suppresses native send receipts.
    hold_receipt: bool,
    /// Declared body is withheld to exercise actual header admission.
    declared_connect_remaining: Option<u32>,
    /// Actual data frames observed before receipt waiters may be abandoned.
    send_requests: usize,
    original_sends: Vec<(u64, u64)>,
    close_requests: usize,
    wrong_reclaimed_name: bool,
    interrupt_handshakes_after_receipt: usize,
    pending_handshake_interruptions: usize,
    interrupted_handshakes: usize,
    deny_reclaimed_auth: bool,
    authentication_rejections: usize,
    redirect_after_producer: Option<String>,
    lookup_address_override: Option<String>,
    lookup_via_proxy: bool,
    last_proxy_target: Option<String>,
    hold_next_connect: bool,
    producer_associations: Vec<(usize, u64, String)>,
    close_associations: Vec<usize>,
    close_before_first_receipt: bool,
    persistence_error_before_receipt: bool,
    close_ack_then_fin: bool,
    explicit_broker_closures: Vec<(usize, u64)>,
}

async fn read_command(stream: &mut TcpStream) -> TestResult<Option<BaseCommand>> {
    let size = match stream.read_u32().await {
        Ok(size) => size as usize,
        Err(error)
            if matches!(
                error.kind(),
                StdErrorKind::UnexpectedEof | StdErrorKind::ConnectionReset
            ) =>
        {
            return Ok(None)
        }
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
    broker_tag: usize,
) -> TestResult {
    while let Some(command) = read_command(&mut stream).await? {
        let gate = {
            let mut state = state.lock().map_err(|_| "peer state poisoned")?;
            if state
                .hold_command
                .as_ref()
                .is_some_and(|(stage, ..)| *stage as i32 == command.r#type)
            {
                state.hold_command.take()
            } else {
                None
            }
        };
        if let Some((_, entered, release)) = gate {
            entered.notify_one();
            release.notified().await;
        }
        if Type::try_from(command.r#type)? == Type::Connect {
            let (declared, hold) = {
                let mut state = state.lock().map_err(|_| "peer poisoned")?;
                state.connect_requests += 1;
                state.last_proxy_target = command
                    .connect
                    .as_ref()
                    .and_then(|connect| connect.proxy_to_broker_url.clone());
                (
                    state.declared_connect_remaining,
                    mem::take(&mut state.hold_next_connect),
                )
            };
            if hold {
                continue;
            }
            if let Some(declared) = declared {
                stream.write_u32(declared).await?;
                stream.flush().await?;
                continue;
            }
        }
        let disconnect_after_response = if Type::try_from(command.r#type)? == Type::Send {
            let mut state = state.lock().map_err(|_| "peer state poisoned")?;
            let disconnect = mem::take(&mut state.disconnect_after_receipt);
            if disconnect {
                state.pending_handshake_interruptions = state.interrupt_handshakes_after_receipt;
            }
            disconnect
        } else if Type::try_from(command.r#type)? == Type::CloseProducer {
            state
                .lock()
                .map_err(|_| "peer state poisoned")?
                .close_ack_then_fin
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
                        error: Some(CommandError {
                            request_id: 0,
                            error: ServerError::AuthenticationError as i32,
                            message: "close recovery authentication denied".into(),
                        }),
                        ..Default::default()
                    }
                } else {
                    BaseCommand {
                        r#type: Type::Connected as i32,
                        connected: Some(CommandConnected {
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
                    if let Some(partitions) = state.advertised_partitions {
                        partitions
                    } else if state.metadata_requests == 1 {
                        0
                    } else {
                        state.partitions_after_first_lookup.unwrap_or(64)
                    }
                };
                BaseCommand {
                    r#type: Type::PartitionedMetadataResponse as i32,
                    partition_metadata_response: Some(CommandPartitionedTopicMetadataResponse {
                        request_id: request.request_id,
                        partitions: Some(partitions),
                        response: Some(LookupType::Success as i32),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            }
            Type::Lookup => {
                let request = command.lookup_topic.ok_or("missing lookup command")?;
                let (lookup_address, proxy, late) = {
                    let mut state = state.lock().map_err(|_| "peer state poisoned")?;
                    let address = state
                        .lookup_address_override
                        .as_ref()
                        .or_else(|| {
                            state
                                .redirect_after_producer
                                .as_ref()
                                .filter(|_| !state.producer_names.is_empty())
                        })
                        .cloned()
                        .unwrap_or_else(|| address.clone());
                    let late = if mem::take(&mut state.release_subscribe_replies_on_lookup) {
                        mem::take(&mut state.held_subscribe_requests)
                    } else {
                        Vec::new()
                    };
                    (address, state.lookup_via_proxy, late)
                };
                for (index, request_id) in late.into_iter().enumerate() {
                    let response = if index % 2 == 0 {
                        BaseCommand {
                            r#type: Type::Success as i32,
                            success: Some(CommandSuccess {
                                request_id,
                                ..Default::default()
                            }),
                            ..Default::default()
                        }
                    } else {
                        BaseCommand {
                            r#type: Type::Error as i32,
                            error: Some(CommandError {
                                request_id,
                                error: ServerError::MetadataError as i32,
                                message: "late retired subscription reply".repeat(16),
                            }),
                            ..Default::default()
                        }
                    };
                    write_command(&mut stream, response).await?;
                    state
                        .lock()
                        .map_err(|_| "peer poisoned")?
                        .late_subscribe_replies += 1;
                }
                BaseCommand {
                    r#type: Type::LookupResponse as i32,
                    lookup_topic_response: Some(CommandLookupTopicResponse {
                        request_id: request.request_id,
                        broker_service_url: Some(lookup_address),
                        response: Some(CommandLookupTopicResponseLookupType::Connect as i32),
                        authoritative: Some(true),
                        proxy_through_service_url: Some(proxy),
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
                let schema_version = {
                    let mut state = state.lock().map_err(|_| "peer state poisoned")?;
                    if state.wrong_reclaimed_name && !state.producer_names.is_empty() {
                        name = "different-owner".into();
                    }
                    state.producer_associations.push((
                        broker_tag,
                        request.producer_id,
                        name.clone(),
                    ));
                    state.producers.insert(request.producer_id, request.topic);
                    state
                        .producer_names
                        .push((request.producer_id, name.clone()));
                    state.producer_schema_version.clone()
                };
                BaseCommand {
                    r#type: Type::ProducerSuccess as i32,
                    producer_success: Some(CommandProducerSuccess {
                        request_id: request.request_id,
                        producer_name: name,
                        producer_ready: Some(true),
                        last_sequence_id: Some(-1),
                        schema_version,
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            }
            Type::Send => {
                let request = command.send.ok_or("missing send command")?;
                state
                    .lock()
                    .map_err(|_| "peer state poisoned")?
                    .original_sends
                    .push((request.producer_id, request.sequence_id));
                let persistence_error = {
                    let mut state = state.lock().map_err(|_| "peer state poisoned")?;
                    mem::take(&mut state.persistence_error_before_receipt)
                };
                if persistence_error {
                    write_command(
                        &mut stream,
                        BaseCommand {
                            r#type: Type::SendError as i32,
                            send_error: Some(CommandSendError {
                                producer_id: request.producer_id,
                                sequence_id: request.sequence_id,
                                error: ServerError::PersistenceError as i32,
                                message: "fixture persistence error requires recovery, not closure"
                                    .into(),
                            }),
                            ..Default::default()
                        },
                    )
                    .await?;
                    stream.shutdown().await?;
                    return Ok(());
                }
                let explicit_close = {
                    let mut state = state.lock().map_err(|_| "peer state poisoned")?;
                    let yes = mem::take(&mut state.close_before_first_receipt);
                    if yes {
                        state
                            .explicit_broker_closures
                            .push((broker_tag, request.producer_id));
                    }
                    yes
                };
                if explicit_close {
                    write_command(
                        &mut stream,
                        BaseCommand {
                            r#type: Type::CloseProducer as i32,
                            close_producer: Some(CommandCloseProducer {
                                producer_id: request.producer_id,
                                request_id: 99,
                            }),
                            ..Default::default()
                        },
                    )
                    .await?;
                    // This producer's original association is explicitly closed;
                    // the pending send may now use the normal re-creation path.
                    continue;
                }
                {
                    let mut state = state.lock().map_err(|_| "peer state poisoned")?;
                    state.send_requests += 1;
                    if state.hold_receipt {
                        continue;
                    }
                }
                BaseCommand {
                    r#type: Type::SendReceipt as i32,
                    send_receipt: Some(CommandSendReceipt {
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
                    state.close_associations.push(broker_tag);
                    if state.hold_close {
                        continue;
                    }
                }
                BaseCommand {
                    r#type: Type::Success as i32,
                    success: Some(CommandSuccess {
                        request_id: request.request_id,
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            }

            Type::Subscribe => {
                let request = command.subscribe.ok_or("missing subscribe")?;
                let (held, rejected) = {
                    let mut state = state.lock().map_err(|_| "peer poisoned")?;
                    state.consumer_subscriptions += 1;
                    state.subscribed_topics.push(request.topic.clone());
                    state
                        .consumer_subscribe_ids
                        .push((request.topic.clone(), request.consumer_id));
                    let held =
                        state.hold_subscribe_topic.as_deref() == Some(request.topic.as_str());
                    if held {
                        state.held_subscribe_requests.push(request.request_id);
                    }
                    (
                        held,
                        state.reject_subscribe_topic.as_deref() == Some(request.topic.as_str()),
                    )
                };
                if held {
                    continue;
                }
                if rejected {
                    write_command(
                        &mut stream,
                        BaseCommand {
                            r#type: Type::Error as i32,
                            error: Some(CommandError {
                                request_id: request.request_id,
                                error: ServerError::AuthorizationError as i32,
                                message: "fixture denies the second subscription".into(),
                            }),
                            ..Default::default()
                        },
                    )
                    .await?;
                    continue;
                }
                BaseCommand {
                    r#type: Type::Success as i32,
                    success: Some(CommandSuccess {
                        request_id: request.request_id,
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            }
            Type::Flow => {
                let flow = command.flow.ok_or("missing flow")?;
                let (transport_loss, broker_close, end_of_topic, payloads) = {
                    let mut state = state.lock().map_err(|_| "peer poisoned")?;
                    state.consumer_flows.push(flow.message_permits);
                    (
                        mem::take(&mut state.consumer_transport_loss_on_flow),
                        mem::take(&mut state.consumer_broker_close_on_flow),
                        mem::take(&mut state.consumer_end_on_flow),
                        mem::take(&mut state.consumer_payloads),
                    )
                };
                if transport_loss {
                    stream.shutdown().await?;
                    return Ok(());
                }
                if broker_close {
                    write_command(
                        &mut stream,
                        BaseCommand {
                            r#type: Type::CloseConsumer as i32,
                            close_consumer: Some(CommandCloseConsumer {
                                consumer_id: flow.consumer_id,
                                request_id: u64::MAX,
                            }),
                            ..Default::default()
                        },
                    )
                    .await?;
                }
                if end_of_topic {
                    write_command(
                        &mut stream,
                        BaseCommand {
                            r#type: Type::ReachedEndOfTopic as i32,
                            reached_end_of_topic: Some(CommandReachedEndOfTopic {
                                consumer_id: flow.consumer_id,
                            }),
                            ..Default::default()
                        },
                    )
                    .await?;
                }
                for (index, payload) in payloads.into_iter().enumerate() {
                    let message = MessageMessage {
                        command: BaseCommand {
                            r#type: Type::Message as i32,
                            message: Some(CommandMessage {
                                consumer_id: flow.consumer_id,
                                message_id: MessageIdData {
                                    ledger_id: 1,
                                    entry_id: index as u64,
                                    ..Default::default()
                                },
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        payload: Some(payload),
                    };
                    let mut wire = BytesMut::new();
                    Encoder::encode(&mut pulsar_message::Codec, message, &mut wire)?;
                    stream.write_all(&wire).await?;
                }
                continue;
            }
            Type::Ack => {
                let ack = command.ack.ok_or("missing ack")?;
                let consumer_id = ack.consumer_id;
                let request_id = ack.request_id;
                {
                    let mut state = state.lock().map_err(|_| "peer poisoned")?;
                    state.consumer_acks += 1;
                    state.acknowledgements.push(ack);
                }
                if request_id.is_none() {
                    continue;
                }
                BaseCommand {
                    r#type: Type::AckResponse as i32,
                    ack_response: Some(CommandAckResponse {
                        consumer_id,
                        request_id,
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            }
            Type::RedeliverUnacknowledgedMessages => {
                let nack = command
                    .redeliver_unacknowledged_messages
                    .ok_or("missing nack")?;
                let consumer_id = nack.consumer_id;
                let payload = {
                    let mut state = state.lock().map_err(|_| "peer poisoned")?;
                    state.redeliveries.push(nack);
                    state.repeat_entry.take()
                };
                if let Some(payload) = payload {
                    let mut wire = BytesMut::new();
                    let repeated = MessageMessage {
                        command: BaseCommand {
                            r#type: Type::Message as i32,
                            message: Some(CommandMessage {
                                consumer_id,
                                message_id: MessageIdData {
                                    ledger_id: 1,
                                    entry_id: 0,
                                    ..Default::default()
                                },
                                redelivery_count: Some(1),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        payload: Some(payload),
                    };
                    Encoder::encode(&mut pulsar_message::Codec, repeated, &mut wire)?;
                    stream.write_all(&wire).await?;
                }
                continue;
            }
            Type::CloseConsumer => {
                let request = command.close_consumer.ok_or("missing consumer close")?;
                let (reject, release) = {
                    let mut state = state.lock().map_err(|_| "peer poisoned")?;
                    state.consumer_close_ids.push(request.consumer_id);
                    (
                        state.reject_consumer_close,
                        state.consumer_close_release.clone(),
                    )
                };
                if let Some(release) = release {
                    release.notified().await;
                }
                if reject {
                    write_command(
                        &mut stream,
                        BaseCommand {
                            r#type: Type::Error as i32,
                            error: Some(CommandError {
                                request_id: request.request_id,
                                error: ServerError::MetadataError as i32,
                                message: "fixture refuses association retirement".into(),
                            }),
                            ..Default::default()
                        },
                    )
                    .await?;
                    continue;
                }
                BaseCommand {
                    r#type: Type::Success as i32,
                    success: Some(CommandSuccess {
                        request_id: request.request_id,
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            }
            Type::Ping => BaseCommand {
                r#type: Type::Pong as i32,
                pong: Some(CommandPong {}),
                ..Default::default()
            },
            kind => return Err(format!("unexpected peer command {kind:?}").into()),
        };
        write_command(&mut stream, response).await?;
        if disconnect_after_response {
            // Preserve the complete receipt before FIN. Dropping a socket with
            // unread peer commands can send RST and discard those written bytes.
            stream.shutdown().await?;
            let mut trailing = [0_u8; 1024];
            loop {
                match stream.read(&mut trailing).await {
                    Ok(0) => return Ok(()),
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            StdErrorKind::ConnectionReset
                                | StdErrorKind::BrokenPipe
                                | StdErrorKind::UnexpectedEof
                        ) =>
                    {
                        return Ok(())
                    }
                    Err(error) => return Err(error.into()),
                }
            }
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
                    connections.spawn(serve_connection(stream, peer_address.clone(), Arc::clone(&peer_state), 0));
                }
                Some(result) = connections.join_next(), if !connections.is_empty() => { result??; }
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        TestResult::Ok(())
    });
    let result = time::timeout(Duration::from_secs(10), async {
        let client = Pulsar::builder(address, TokioExecutor).build().await?;
        let mut cache = ProducerCache::new(
            client,
            PulsarProducerConfig {
                close_timeout_ms: if hold_close { 50 } else { 2000 },
                ..PulsarProducerConfig::default()
            },
        )?;
        let topic = "persistent://public/default/close-ownership";
        let message = || OutboundMessage { data_owner:None,
            payload: b"state".to_vec(),
            partition_key: Some("device".into()),
            properties: HashMap::new(),
            event_time: Some(123),
        };
        let receipt = cache.send(Instant::now()+Duration::from_secs(10),&CancellationToken::new(),topic.into(), message(), None).await
            .map_err(|error| format!("initial send admission failed: {error:?}"))?;
        receipt.await.map_err(|error| format!("initial send receipt failed: {error:?}"))?;
        if matches!(scenario, CloseScenario::MissingAck | CloseScenario::WrongIdentity | CloseScenario::AuthenticationDenied) {
            let error = cache.close().await;
            if matches!(scenario, CloseScenario::WrongIdentity) {
                assert!(matches!(error, Err(NorthwardError::ShutdownIncomplete { reason }) if reason.contains("changed the producer identity")));
            } else if matches!(scenario, CloseScenario::AuthenticationDenied) {
                assert!(matches!(error, Err(NorthwardError::ShutdownIncomplete { reason }) if reason.contains("AuthenticationError")));
                let state = state.lock().map_err(|_| "peer state poisoned")?;
                assert_eq!(state.authentication_rejections, 1);
            } else {
                assert!(matches!(
                    error,
                    Err(NorthwardError::ShutdownIncomplete { .. })
                ));
            }
            assert_eq!(cache.producers.len(), 1);
            assert!(matches!(
                cache.send(Instant::now()+Duration::from_secs(10),&CancellationToken::new(),topic.into(), message(), None).await,
                Err(DeliveryError::Disconnected)
            ));
        } else {
            let error=cache.close().await;
            assert!(matches!(error,Err(NorthwardError::ShutdownIncomplete {reason}) if reason.contains("association remains unconfirmed")));
            assert_eq!(cache.producers.len(),1);
            let repeated=cache.close().await;
            assert!(matches!(repeated,Err(NorthwardError::ShutdownIncomplete {..})));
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
    if !matches!(&result, Ok(Ok(()))) {
        eprintln!(
            "close recovery peer state: {:?}",
            state.lock().map_err(|_| "peer state poisoned")?
        );
    }
    cancel.cancel();
    peer.await??;
    result??;
    Ok(())
}

#[tokio::test]
async fn transport_loss_reclaims_identity_without_substituting_original_close() -> TestResult {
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
                    connections.spawn(serve_connection(stream, peer_address.clone(), Arc::clone(&peer_state), 0));
                }
                Some(result) = connections.join_next(), if !connections.is_empty() => { result??; }
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        TestResult::Ok(())
    });
    let result = time::timeout(Duration::from_secs(10), async {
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
                data_owner: None,
                payload: b"state".to_vec(),
                partition_key: Some("fixed-device".into()),
                properties: HashMap::new(),
                event_time: None,
            };
            cache
                .send(
                    Instant::now() + Duration::from_secs(10),
                    &CancellationToken::new(),
                    topic.into(),
                    message,
                    None,
                )
                .await?
                .await?;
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
            "unexpected partition metadata request count for {topic}"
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
        "persistent://public/default/racing-partition-00",
        "persistent://public/default/racing-partition-01",
        "persistent://public/default/racing-partition-2147483648",
        "persistent://public/default/racing-partition-4294967295",
        "persistent://public/default/racing-partition-4294967296",
    ] {
        verify_metadata_race(topic, 1).await?;
    }
    for topic in [
        "persistent://public/default/racing-partition-0",
        "persistent://public/default/racing-partition-3",
        "persistent://public/default/racing-partition-2147483647",
    ] {
        verify_metadata_race(topic, 0).await?;
    }
    Ok(())
}

/// A lookup redirect and a new endpoint's ACK cannot certify the original association.
#[tokio::test]
async fn new_broker_close_ack_never_retires_original_association() -> TestResult {
    let first = TcpListener::bind("127.0.0.1:0").await?;
    let second = TcpListener::bind("127.0.0.1:0").await?;
    let first_url = format!("pulsar://{}", first.local_addr()?);
    let second_url = format!("pulsar://{}", second.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        disconnect_after_receipt: true,
        redirect_after_producer: Some(second_url.clone()),
        ..PeerState::default()
    }));
    let cancel = CancellationToken::new();
    let mut peers = JoinSet::new();
    for (tag, listener, address) in [(0, first, first_url.clone()), (1, second, second_url)] {
        let cancel = cancel.clone();
        let state = Arc::clone(&state);
        peers.spawn(async move {
            let mut connections=JoinSet::new();
            loop {tokio::select! {
                _=cancel.cancelled()=>break,
                accepted=listener.accept(),if connections.len()<8=>{let (stream,_)=accepted?;connections.spawn(serve_connection(stream,address.clone(),Arc::clone(&state),tag));},
                Some(done)=connections.join_next(),if !connections.is_empty()=>{done??;}
            }}
            connections.abort_all();while connections.join_next().await.is_some() {}
            TestResult::Ok(())
        });
    }
    let result = time::timeout(Duration::from_secs(10), async {
        let client = Pulsar::builder(first_url, TokioExecutor).build().await?;
        let mut cache = ProducerCache::new(
            client,
            PulsarProducerConfig {
                close_timeout_ms: 2000,
                ..PulsarProducerConfig::default()
            },
        )?;
        let receipt = cache
            .send(
                Instant::now() + Duration::from_secs(10),
                &CancellationToken::new(),
                "persistent://public/default/original-association".into(),
                OutboundMessage {
                    data_owner: None,
                    payload: b"state".to_vec(),
                    partition_key: Some("device".into()),
                    properties: HashMap::new(),
                    event_time: None,
                },
                None,
            )
            .await
            .map_err(|e| format!("initial send failed: {e:?}"))?;
        receipt.await?;
        let closed = cache.close().await;
        let repeated = cache.close().await;
        let retained = cache.producers.len();
        TestResult::Ok((closed, repeated, retained))
    })
    .await;
    cancel.cancel();
    while let Some(done) = peers.join_next().await {
        done??;
    }
    let (closed, repeated, retained) = result??;
    let state = state.lock().map_err(|_| "peer state poisoned")?;
    assert_eq!(state.producer_associations.len(), 2);
    assert_eq!(state.producer_associations[0].0, 0);
    assert_eq!(state.producer_associations[1].0, 1);
    assert_eq!(
        (
            state.producer_associations[0].1,
            &state.producer_associations[0].2
        ),
        (
            state.producer_associations[1].1,
            &state.producer_associations[1].2
        )
    );
    assert_eq!(
        state.close_associations,
        vec![1],
        "only the replacement endpoint acknowledged close"
    );
    assert!(
        matches!(closed, Err(NorthwardError::ShutdownIncomplete { .. })),
        "replacement association ACK incorrectly completed the original close: {closed:?}"
    );
    assert!(
        matches!(repeated, Err(NorthwardError::ShutdownIncomplete { .. })),
        "a repeated close must not forget the unresolved original association"
    );
    assert_eq!(
        retained, 1,
        "necessary original owner was released without its closure proof"
    );
    Ok(())
}

async fn verify_explicit_closure_path(
    notify_before_receipt: bool,
    ack_then_fin: bool,
    retry_missing_ack: bool,
) -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        close_before_first_receipt: notify_before_receipt,
        close_ack_then_fin: ack_then_fin,
        hold_close: retry_missing_ack,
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
                _=peer_cancel.cancelled()=>break,
                accepted=listener.accept(),if connections.len()<8=>{let(stream,_)=accepted?;connections.spawn(serve_connection(stream,peer_address.clone(),Arc::clone(&peer_state),0));},
                Some(done)=connections.join_next(),if !connections.is_empty()=>{done??;}
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        TestResult::Ok(())
    });
    let result = time::timeout(Duration::from_secs(10), async {
        let client = Pulsar::builder(address, TokioExecutor).build().await?;
        let mut cache = ProducerCache::new(
            client.clone(),
            PulsarProducerConfig {
                close_timeout_ms: if retry_missing_ack { 50 } else { 2000 },
                ..PulsarProducerConfig::default()
            },
        )?;
        let receipt = cache
            .send(
                Instant::now() + Duration::from_secs(10),
                &CancellationToken::new(),
                "persistent://public/default/explicit-close-proof".into(),
                OutboundMessage {
                    data_owner: None,
                    payload: b"state".to_vec(),
                    partition_key: Some("device".into()),
                    properties: HashMap::new(),
                    event_time: None,
                },
                None,
            )
            .await
            .map_err(|e| format!("initial admission: {e:?}"))?;
        if notify_before_receipt {
            assert!(
                receipt.await.is_err(),
                "A producer close is not a SEND receipt"
            );
        } else {
            receipt.await?;
        }
        if retry_missing_ack {
            assert!(matches!(
                cache.close().await,
                Err(NorthwardError::ShutdownIncomplete { .. })
            ));
            assert_eq!(cache.producers.len(), 1);
            state.lock().map_err(|_| "peer state poisoned")?.hold_close = false;
        }
        cache.close().await?;
        assert!(cache.producers.is_empty());
        if notify_before_receipt {
            {
                let trace = state.lock().map_err(|_| "peer poisoned")?;
                assert_eq!(trace.original_sends.len(), 1);
                assert_eq!(trace.producer_names.len(), 1);
            }
            // Only a distinct application delivery after confirmed retirement
            // is allowed to create a new producer and physical send.
            let mut replacement = ProducerCache::new(client, PulsarProducerConfig::default())?;
            replacement
                .send(
                    Instant::now() + Duration::from_secs(4),
                    &CancellationToken::new(),
                    "persistent://public/default/explicit-close-proof".into(),
                    OutboundMessage {
                        data_owner: None,
                        payload: b"new-intent".to_vec(),
                        partition_key: Some("device".into()),
                        properties: HashMap::new(),
                        event_time: None,
                    },
                    None,
                )
                .await?
                .await?;
            replacement.close().await?;
        }
        TestResult::Ok(())
    })
    .await;
    cancel.cancel();
    peer.await??;
    result??;
    let state = state.lock().map_err(|_| "peer state poisoned")?;
    if notify_before_receipt {
        assert_eq!(state.explicit_broker_closures.len(), 1);
        assert_eq!(state.original_sends.len(), 2);
        assert_eq!(state.producer_names.len(), 2);
        assert_ne!(state.original_sends[0], state.original_sends[1]);
    } else {
        assert_eq!(state.producer_names.len(), 1);
    }
    assert!(state.close_requests >= 1);
    Ok(())
}

#[tokio::test]
async fn explicit_broker_close_allows_recreation_and_current_close() -> TestResult {
    verify_explicit_closure_path(true, false, false).await
}
#[tokio::test]
async fn original_close_ack_before_fin_is_confirmed() -> TestResult {
    verify_explicit_closure_path(false, true, false).await
}
#[tokio::test]
async fn missing_ack_can_recover_on_the_same_original_connection() -> TestResult {
    verify_explicit_closure_path(false, false, true).await
}

#[tokio::test]
async fn persistence_retry_signal_never_becomes_original_close_confirmation() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        persistence_error_before_receipt: true,
        ..PeerState::default()
    }));
    let cancel = CancellationToken::new();
    let pcancel = cancel.clone();
    let pstate = Arc::clone(&state);
    let paddress = address.clone();
    let peer = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                _=pcancel.cancelled()=>break,
                accepted=listener.accept(),if connections.len()<8=>{let(stream,_)=accepted?;connections.spawn(serve_connection(stream,paddress.clone(),Arc::clone(&pstate),0));},
                Some(done)=connections.join_next(),if !connections.is_empty()=>{done??;}
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        TestResult::Ok(())
    });
    let result = time::timeout(Duration::from_secs(10), async {
        let client = Pulsar::builder(address, TokioExecutor).build().await?;
        let mut cache = ProducerCache::new(
            client,
            PulsarProducerConfig {
                close_timeout_ms: 500,
                ..PulsarProducerConfig::default()
            },
        )?;
        let receipt = cache
            .send(
                Instant::now() + Duration::from_secs(10),
                &CancellationToken::new(),
                "persistent://public/default/persistence-is-not-close".into(),
                OutboundMessage {
                    data_owner: None,
                    payload: b"state".to_vec(),
                    partition_key: Some("device".into()),
                    properties: HashMap::new(),
                    event_time: None,
                },
                None,
            )
            .await
            .map_err(|e| format!("admission: {e:?}"))?;
        let delivery = receipt.await;
        let closed = cache.close().await;
        let retained = cache.producers.len();
        TestResult::Ok((delivery, closed, retained))
    })
    .await;
    cancel.cancel();
    peer.await??;
    let (delivery, closed, retained) = result??;
    assert!(
        matches!(
            delivery,
            Err(PulsarError::Producer(
                ProducerError::UnconfirmedAssociation(_)
            ))
        ),
        "persistence retry entered a fresh generation without original closure: {delivery:?}"
    );
    assert!(matches!(
        closed,
        Err(NorthwardError::ShutdownIncomplete { .. })
    ));
    assert_eq!(retained, 1);
    let state = state.lock().map_err(|_| "peer state poisoned")?;
    assert!(state.explicit_broker_closures.is_empty());
    assert_eq!(
        state.producer_names.len(),
        1,
        "retry notification cannot authorize another native generation"
    );
    Ok(())
}

/// Production executor joins native socket/housekeeping/DNS work in the original domain.
#[tokio::test]
async fn native_executor_closes_and_joins_real_peer_tasks_in_original_domain() -> TestResult {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let root = original.used_bytes();
    let work = PulsarExecutor::new(&original, 32, 2)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let peer_address = address.clone();
    let state = Arc::new(Mutex::new(PeerState::default()));
    let peer_state = Arc::clone(&state);
    let peer = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept(), if connections.len() < 8 => {
                    let (stream, _) = accepted?;
                    connections.spawn(serve_connection(stream, peer_address.clone(), Arc::clone(&peer_state), 0));
                }
                Some(result) = connections.join_next(), if !connections.is_empty() => {
                    result??;
                    if connections.is_empty() { break; }
                }
            }
        }
        TestResult::Ok(())
    });
    let result = time::timeout(Duration::from_secs(10), async {
        let client = Pulsar::builder(address, work.clone()).build().await?;
        work.check()?;
        let mut cache = ProducerCache::new(client, PulsarProducerConfig::default())?;
        let receipt = cache
            .send(
                Instant::now() + Duration::from_secs(10),
                &CancellationToken::new(),
                "persistent://public/default/join-owned-native".into(),
                OutboundMessage {
                    data_owner: None,
                    payload: b"state".to_vec(),
                    partition_key: Some("device".into()),
                    properties: HashMap::new(),
                    event_time: Some(123),
                },
                None,
            )
            .await?;
        receipt.await?;
        cache.close().await?;
        assert!(cache.producers.is_empty());
        drop(cache);
        work.shutdown().await?;
        peer.await??;
        assert_eq!(
            state
                .lock()
                .map_err(|_| "peer state poisoned")?
                .close_requests,
            1
        );
        TestResult::Ok(())
    })
    .await;
    // Scope drain is repeatable after cancellation of an external test waiter.
    work.shutdown().await?;
    drop(work);
    assert_eq!(original.used_bytes(), root);
    result??;
    Ok(())
}

#[path = "../session_owner.rs"]
mod session_owner_tests;

/// Pending sends retain the current backing with or without producer compression.
#[tokio::test]
async fn pending_native_data_retains_original_capacity_after_receipt_observer_drop() -> TestResult {
    struct Retired(Arc<AtomicBool>);
    impl Drop for Retired {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let cases = [
        (PulsarProducerConfig::default(), true),
        (
            PulsarProducerConfig {
                compression: PulsarCompression::None,
                ..PulsarProducerConfig::default()
            },
            false,
        ),
    ];
    for (config, compressed) in cases {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = format!("pulsar://{}", listener.local_addr()?);
        let state = Arc::new(Mutex::new(PeerState {
            hold_receipt: true,
            ..PeerState::default()
        }));
        let cancel = CancellationToken::new();
        let peer = peer_tests_session_owner_tests::spawn_pending_data_peer(
            listener,
            address.clone(),
            Arc::clone(&state),
            cancel.clone(),
        );
        let result = time::timeout(Duration::from_secs(10), async {
            let original = ByteBudget::try_new(2 * 1024 * 1024)?;
            let root = original.used_bytes();
            let work = PulsarExecutor::new(&original, 64, 2)?;
            let client = Pulsar::builder(address, work.clone()).build().await?;
            let mut cache = ProducerCache::new(client, config)?;
            let before = original.used_bytes();
            let connections = state.lock().map_err(|_| "peer poisoned")?.connect_requests;
            let mut encoded = EncodedPayload::new(&original, 8192)?;
            let peak_capacity = original.used_bytes() - before;
            assert_eq!(
                peak_capacity, 16384,
                "encoding must reserve the conservative doubling peak"
            );
            Write::write_all(&mut encoded, &[b's'; 4096])?;
            let (payload, source_owner): (Vec<u8>, Bytes) = encoded.into();
            let source_capacity = original.used_bytes() - before;
            assert_eq!(
                source_capacity,
                payload.capacity(),
                "handoff must shrink the reservation to exact physical backing capacity"
            );
            let retired = Arc::new(AtomicBool::new(false));
            let owner = Bytes::from_owner(BackingOwner::new(
                source_owner,
                Retired(Arc::clone(&retired)),
            ));
            let receipt = cache
                .send(
                    Instant::now() + Duration::from_secs(10),
                    &CancellationToken::new(),
                    "persistent://public/default/pending-owner-partition-3".into(),
                    OutboundMessage {
                        payload,
                        partition_key: Some("device".into()),
                        properties: HashMap::new(),
                        event_time: None,
                        data_owner: Some(owner),
                    },
                    None,
                )
                .await?;
            loop {
                if state.lock().map_err(|_| "peer poisoned")?.send_requests > 0 {
                    break;
                }
                tokio_task::yield_now().await;
            }
            drop(receipt);
            for _ in 0..8 {
                tokio_task::yield_now().await;
            }
            let source_retired = retired.load(Ordering::SeqCst);
            let pending_capacity = original
                .used_bytes()
                .checked_sub(before)
                .ok_or("pending capacity")?;
            let connection_reused =
                state.lock().map_err(|_| "peer poisoned")?.connect_requests == connections;
            cache.close().await?;
            work.shutdown().await?;
            drop(cache);
            drop(work);
            assert!(retired.load(Ordering::SeqCst));
            assert_eq!(original.used_bytes(), root);
            TestResult::Ok((
                source_retired,
                pending_capacity,
                source_capacity,
                peak_capacity,
                connection_reused,
            ))
        })
        .await;
        cancel.cancel();
        peer.await??;
        let (source_retired, pending_capacity, source_capacity, peak_capacity, connection_reused) =
            result??;
        assert!(
            connection_reused,
            "pending capacity must exclude a new wire connection"
        );
        assert_eq!(
            source_retired, compressed,
            "only compression replaces the input backing"
        );
        if compressed {
            assert!(
                (1..peak_capacity).contains(&pending_capacity),
                "default LZ4 must retain compressed output capacity while the receipt is pending"
            );
        } else {
            assert!(
                pending_capacity >= source_capacity,
                "uncompressed pending sends must retain the original input capacity"
            );
        }
    }
    Ok(())
}

/// An oversized frame is permanently refused before send; the same connection remains usable.
#[tokio::test]
async fn outgoing_frame_refusal_precedes_native_registration_and_preserves_connection() -> TestResult
{
    struct Retired(Arc<AtomicBool>);
    impl Drop for Retired {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState::default()));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone())
            .with_max_frame_bytes(1024)
            .build()
            .await?;
        let config = PulsarProducerConfig {
            compression: PulsarCompression::None,
            ..Default::default()
        };
        let mut cache = ProducerCache::new(client, config)?;
        let retired = Arc::new(AtomicBool::new(false));
        let mut encoded = EncodedPayload::new(&original, 2048)?;
        Write::write_all(&mut encoded, &[1u8; 2048])?;
        let (payload, owner): (Vec<u8>, Bytes) = encoded.into();
        let owner = Bytes::from_owner(BackingOwner::new(owner, Retired(Arc::clone(&retired))));
        let topic = "persistent://public/default/frame-refusal-partition-3";
        let rejected = cache
            .send(
                Instant::now() + Duration::from_secs(10),
                &CancellationToken::new(),
                topic.into(),
                OutboundMessage {
                    payload,
                    partition_key: Some("device".into()),
                    properties: HashMap::new(),
                    event_time: None,
                    data_owner: Some(owner),
                },
                None,
            )
            .await;
        assert!(matches!(rejected, Err(DeliveryError::PayloadRejected(_))));
        assert!(retired.load(Ordering::SeqCst));
        assert_eq!(state.lock().map_err(|_| "peer poisoned")?.send_requests, 0);
        let mut encoded = EncodedPayload::new(&original, 64)?;
        Write::write_all(&mut encoded, b"state")?;
        let (payload, owner): (Vec<u8>, Bytes) = encoded.into();
        cache
            .send(
                Instant::now() + Duration::from_secs(10),
                &CancellationToken::new(),
                topic.into(),
                OutboundMessage {
                    payload,
                    partition_key: Some("device".into()),
                    properties: HashMap::new(),
                    event_time: None,
                    data_owner: Some(owner),
                },
                None,
            )
            .await?
            .await?;
        {
            let state = state.lock().map_err(|_| "peer poisoned")?;
            assert_eq!(state.send_requests, 1);
            assert_eq!(state.producer_names.len(), 1);
        }
        cache.close().await?;
        work.shutdown().await?;
        drop(cache);
        drop(work);
        assert_eq!(original.used_bytes(), root);
        TestResult::Ok(())
    })
    .await;
    cancel.cancel();
    peer.await??;
    result??;
    Ok(())
}

/// Real native consumer rejects unsafe expansion and batch flow math, then consumes raw Snappy.
#[tokio::test]
async fn native_consumer_expansion_refuses_without_ack_and_recovers_same_subscription() -> TestResult
{
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        consumer_payloads: vec![
            Payload {
                metadata: MessageMetadata {
                    producer_name: "peer".into(),
                    sequence_id: 1,
                    publish_time: 0,
                    compression: Some(CompressionType::Zlib as i32),
                    uncompressed_size: Some(16384),
                    ..Default::default()
                },
                data: vec![
                    120, 156, 237, 193, 49, 1, 0, 0, 0, 194, 160, 218, 139, 111, 12, 31, 160, 0, 0,
                    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 183, 1, 132, 41, 1, 195,
                ],
                data_owner: None,
            },
            Payload {
                metadata: MessageMetadata {
                    producer_name: "peer".into(),
                    sequence_id: 2,
                    publish_time: 0,
                    num_messages_in_batch: Some(i32::MAX),
                    ..Default::default()
                },
                data: Vec::new(),
                data_owner: None,
            },
            Payload {
                metadata: MessageMetadata {
                    producer_name: "peer".into(),
                    sequence_id: 3,
                    publish_time: 0,
                    compression: Some(CompressionType::Snappy as i32),
                    uncompressed_size: Some(5),
                    ..Default::default()
                },
                data: b"\x05\x10state".to_vec(),
                data_owner: None,
            },
        ],
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(15), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone()).with_max_frame_bytes(65536).build().await?;
        let limits = ConsumerMessageLimits::new(1024, 2, 8 * 1024 * 1024)?;
        let mut consumer = client.consumer().with_topic("persistent://public/default/decode-limits-partition-3")
            .with_subscription("bounded-native-subscription")
            .with_batch_size(4)
            .with_options(ConsumerOptions::default().with_receiver_queue_size(4).with_message_limits(limits))
            .build::<Vec<u8>>().await?;
        for _ in 0..2 {
            let outcome = StreamExt::next(&mut consumer).await.ok_or("consumer ended before refusal")?;
            assert!(matches!(outcome, Err(PulsarError::Consumer(ConsumerError::Io(ref error))) if error.kind()==StdErrorKind::InvalidData));
        }
        assert_eq!(state.lock().map_err(|_| "peer poisoned")?.consumer_acks, 0);
        let good = StreamExt::next(&mut consumer).await.ok_or("consumer ended before recovery")??;
        assert_eq!(good.payload.data, b"state");
        consumer.ack(&good).await?;
        loop {
            if state.lock().map_err(|_| "peer poisoned")?.consumer_acks == 1 { break; }
            tokio_task::yield_now().await;
        }
        {
            let state = state.lock().map_err(|_| "peer poisoned")?;
            assert_eq!(state.consumer_subscriptions, 1);
            assert!(!state.consumer_flows.is_empty());
            assert!(state.consumer_flows.iter().all(|permits| *permits <= 4));
        }
        consumer.close().await?;
        drop(good); drop(consumer); drop(client);
        work.shutdown().await?; drop(work);
        assert_eq!(original.used_bytes(), root);
        TestResult::Ok(())
    }).await;
    cancel.cancel();
    peer.await??;
    result??;
    Ok(())
}

/// A dropped observer cannot free real pending request capacity; control close remains available.
#[tokio::test]
async fn pending_request_capacity_survives_observer_drop_and_control_close_recovers() -> TestResult
{
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        hold_receipt: true,
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(15), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
            "connection": {"serviceUrl": address, "maxDataRequests": 1, "maxControlRequests": 1, "maxControlMessages": 4},
            "downlink": {"enabled": false}
        }))?;
        let attempt = PulsarAttempt::new(&original, &config.connection, CancellationToken::new()).await?;
        let client = attempt.connect(&config.connection, &config.uplink.producer, Path::new(env!("CARGO_MANIFEST_DIR"))).await?;
        let mut owner = attempt.producer.lock().await;
        let cache = owner.as_mut().ok_or("missing actual cache")?;
        let message = || OutboundMessage { payload: b"state".to_vec(), partition_key: Some("device".into()),
            properties: HashMap::new(), event_time: None, data_owner: None };
        let topic = "persistent://public/default/request-capacity-partition-3";
        let receipt = cache.send(Instant::now()+Duration::from_secs(10),&CancellationToken::new(),topic.into(), message(), None).await?;
        loop {
            if state.lock().map_err(|_| "peer poisoned")?.send_requests == 1 { break; }
            tokio_task::yield_now().await;
        }
        drop(receipt);
        let second = cache.send(Instant::now()+Duration::from_secs(10),&CancellationToken::new(),topic.into(), message(), None).await;
        let refused = matches!(&second, Err(DeliveryError::Transient(reason)) if reason.contains("SlowDown"));
        drop(second);
        cache.close().await?;
        drop(owner);
        state.lock().map_err(|_| "peer poisoned")?.hold_receipt = false;
        let mut next = ProducerCache::new(client.clone(), PulsarProducerConfig::default())?;
        next.send(Instant::now()+Duration::from_secs(10),&CancellationToken::new(),"persistent://public/default/request-recovery-partition-3".into(), message(), None).await?.await?;
        next.close().await?;
        drop(next); drop(client);
        attempt.shutdown().await?; drop(attempt);
        assert_eq!(original.used_bytes(), root);
        TestResult::Ok(refused)
    }).await;
    cancel.cancel();
    peer.await??;
    assert!(
        result??,
        "dropped receipt observer must not free original connection pending request capacity"
    );
    Ok(())
}

/// Closing must remain live while the application has paused a full decoded receive queue.
#[tokio::test]
async fn consumer_close_progresses_under_receive_backpressure_without_ack() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        consumer_payloads: (0..3)
            .map(|sequence_id| Payload {
                metadata: MessageMetadata {
                    producer_name: "peer".into(),
                    sequence_id,
                    publish_time: 0,
                    ..Default::default()
                },
                data: b"state".to_vec(),
                data_owner: None,
            })
            .collect(),
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone())
            .with_max_frame_bytes(65536)
            .build()
            .await?;
        let mut consumer = client
            .consumer()
            .with_topic("persistent://public/default/paused-close-partition-3")
            .with_subscription("paused-close-fixture")
            .with_batch_size(3)
            .with_options(
                ConsumerOptions::default()
                    .with_receiver_queue_size(1)
                    .with_message_limits(ConsumerMessageLimits::new(1024, 8, 8 * 1024 * 1024)?),
            )
            .build::<Vec<u8>>()
            .await?;
        loop {
            if state
                .lock()
                .map_err(|_| "peer poisoned")?
                .consumer_payloads
                .is_empty()
            {
                break;
            }
            tokio_task::yield_now().await;
        }
        time::sleep(Duration::from_millis(20)).await;
        let closed = matches!(
            time::timeout(Duration::from_millis(100), consumer.close()).await,
            Ok(Ok(()))
        );
        if !closed {
            for _ in 0..3 {
                time::timeout(Duration::from_secs(1), StreamExt::next(&mut consumer))
                    .await?
                    .ok_or("missing paused data")??;
            }
            consumer.close().await?;
        }
        assert_eq!(state.lock().map_err(|_| "peer poisoned")?.consumer_acks, 0);
        drop(consumer);
        drop(client);
        work.shutdown().await?;
        drop(work);
        assert_eq!(original.used_bytes(), root);
        TestResult::Ok(closed)
    })
    .await;
    cancel.cancel();
    peer.await??;
    assert!(
        result??,
        "consumer close must progress while decoded receive capacity is full"
    );
    Ok(())
}

/// Native work is already admitted; subscription-name data must still use that same init domain.
#[tokio::test]
async fn subscription_name_capacity_refuses_in_original_domain_before_subscribe() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        advertised_partitions: Some(0),
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(15), async {
        let sdk_budget = AdmissionByteBudget::try_new(8 * 1024 * 1024)?;
        let original = budget::native_budget(&sdk_budget)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone()).with_max_frame_bytes(65536).build().await?;
        let topic = format!("persistent://public/default/{}", "n".repeat(40000));
        let route = EventDownlink {
            enabled: true, topic, ..Default::default()
        };
        let routes = DownlinkRouteTable::compile(
            true,
            &[(DownlinkKind::RpcResponseReceived, &route)],
            &sdk_budget,
        )?.ok_or("missing prepared downlink route")?;
        let config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
            "connection": {"serviceUrl": "pulsar://127.0.0.1:6650"}, "downlink": {"receiverQueueSize": 4}
        }))?;
        let keep_free = 128 * 1024;
        let pressure = original.reserve(original.limit().checked_sub(original.used_bytes() + keep_free).ok_or("pressure range")?)
            .ok_or("pressure admission")?;
        let (events_tx, _events) = mpsc::channel(1);
        let events_tx = NorthwardEventSender::from(events_tx);
        let mut subscription = DownlinkSubscription::new(202, client.clone(), Arc::clone(&routes), events_tx.clone(),
            ConsumerMessageLimits::try_from(&config.downlink)?,
            SubscriptionLimits::try_from(&config.downlink)?, original.clone());
        let response = subscription.initialize().await;
        let refused = matches!(&response, Err(NorthwardError::MemoryAdmission { .. }));
        let subscriptions = state.lock().map_err(|_| "peer poisoned")?.consumer_subscriptions;
        subscription.shutdown().await?;
        drop(subscription);
        drop(pressure);
        let mut recovered = DownlinkSubscription::new(202, client.clone(), routes, events_tx,
            ConsumerMessageLimits::try_from(&config.downlink)?,
            SubscriptionLimits::try_from(&config.downlink)?, original.clone());
        recovered.initialize().await?;
        recovered.shutdown().await?;
        drop(recovered); drop(client); work.shutdown().await?; drop(work);
        assert_eq!(original.used_bytes(), root);
        TestResult::Ok((refused, subscriptions))
    }).await;
    cancel.cancel();
    peer.await??;
    let (refused, subscriptions) = result??;
    assert!(refused, "subscription name backing must reserve the actual original init domain before native Subscribe");
    assert_eq!(subscriptions, 0);
    Ok(())
}

/// Actual native messages keep the original token after consumer/client/work retirement.
#[tokio::test]
async fn native_message_retains_original_capacity_until_final_owner_alias() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let metadata = MessageMetadata {
        producer_name: "peer".into(),
        sequence_id: 1,
        publish_time: 0,
        ..Default::default()
    };
    // No repeated fields in this fixture, so only the scalar wire bound applies.
    let metadata_capacity = 8 * metadata.encoded_len();
    let state = Arc::new(Mutex::new(PeerState {
        consumer_payloads: vec![Payload {
            metadata,
            data: b"state".to_vec(),
            data_owner: None,
        }],
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        state,
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let other = ByteBudget::try_new(2 * 1024 * 1024)?;
        let other_root = other.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone()).build().await?;
        let credit = original.reserve(4096).ok_or("data capacity")?;
        let owner = Bytes::from_owner(BackingOwner::new([0u8], credit));
        let mut consumer = client
            .consumer()
            .with_topic("persistent://public/default/name-owner-partition-3")
            .with_subscription("name-owner-fixture")
            .with_batch_size(4)
            .with_options(
                ConsumerOptions::default()
                    .with_receiver_queue_size(4)
                    .with_data_owner(owner.clone()),
            )
            .build::<Vec<u8>>()
            .await?;
        drop(owner);
        let message = StreamExt::next(&mut consumer)
            .await
            .ok_or("consumer ended")??;
        assert_eq!(message.payload.data, b"state");
        let last = message
            .data_owner
            .clone()
            .ok_or("native message lost original owner")?;
        consumer.close().await?;
        drop(consumer);
        drop(client);
        work.shutdown().await?;
        drop(work);
        assert!(message.payload.data_owner.is_some());
        assert_eq!(
            original.used_bytes(),
            root + 4096 + b"state".len() + metadata_capacity
        );
        assert_eq!(other.used_bytes(), other_root);
        drop(message);
        assert_eq!(original.used_bytes(), root + 4096);
        drop(last);
        assert_eq!(original.used_bytes(), root);
        TestResult::Ok(())
    })
    .await;
    cancel.cancel();
    peer.await??;
    result??;
    Ok(())
}

/// Decode output must fit the same domain after native work and wire input are admitted.
#[tokio::test]
async fn compressed_receive_refuses_original_budget_before_output_and_recovers() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let compressed = || Payload {
        metadata: MessageMetadata {
            producer_name: "peer".into(),
            sequence_id: 1,
            publish_time: 0,
            compression: Some(CompressionType::Zlib as i32),
            uncompressed_size: Some(16384),
            ..Default::default()
        },
        data: vec![
            120, 156, 237, 193, 49, 1, 0, 0, 0, 194, 160, 218, 139, 111, 12, 31, 160, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 183, 1, 132, 41, 1, 195,
        ],
        data_owner: None,
    };
    let metadata_capacity = 8 * compressed().metadata.encoded_len();
    let state = Arc::new(Mutex::new(PeerState::default()));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone()).build().await?;
        let options = ConsumerOptions::default().with_receiver_queue_size(4)
            .with_message_limits(ConsumerMessageLimits::new(16384, 2, 8 * 1024 * 1024)?);
        let mut refusals = [false; 2];
        for (refused, keep_free) in refusals.iter_mut().zip([8192, 24 * 1024]) {
            let pressure = original
                .reserve(original.limit().checked_sub(original.used_bytes() + keep_free).ok_or("pressure range")?)
                .ok_or("pressure admission")?;
            state.lock().map_err(|_| "peer poisoned")?.consumer_payloads.push(compressed());
            let mut consumer = client.consumer().with_topic("persistent://public/default/receive-budget-partition-3")
                .with_subscription("receive-budget-fixture").with_batch_size(4).with_options(options.clone())
                .build::<Vec<u8>>().await?;
            let response = StreamExt::next(&mut consumer).await.ok_or("consumer ended")?;
            *refused = matches!(response, Err(PulsarError::Consumer(ConsumerError::Io(ref error))) if error.kind()==StdErrorKind::OutOfMemory);
            drop(response);
            consumer.close().await?;
            drop(consumer);
            drop(pressure);
        }
        state.lock().map_err(|_| "peer poisoned")?.consumer_payloads.push(compressed());
        let mut recovered = client.consumer().with_topic("persistent://public/default/receive-budget-partition-3")
            .with_subscription("receive-budget-fixture").with_batch_size(4).with_options(options)
            .build::<Vec<u8>>().await?;
        let message = StreamExt::next(&mut recovered).await.ok_or("consumer ended")??;
        assert_eq!(message.payload.data.len(), 16384);
        recovered.close().await?;
        drop(recovered); drop(client); work.shutdown().await?; drop(work);
        let held = original.used_bytes();
        drop(message);
        assert_eq!(original.used_bytes(), root);
        TestResult::Ok((refusals, held - root))
    }).await;
    cancel.cancel();
    peer.await??;
    let ([output_refused, workspace_refused], held) = result??;
    assert!(
        output_refused,
        "decoded payload must refuse when the actual original domain lacks output capacity"
    );
    assert!(
        workspace_refused,
        "zlib must refuse when the original domain can hold output but lacks history capacity"
    );
    assert_eq!(
        held, 16384 + metadata_capacity,
        "the final payload keeps both the decoded body and original metadata after native work joins"
    );
    Ok(())
}

/// The actual TCP CONNECT cannot precede admission of the two native wire buffers.
#[tokio::test]
async fn wire_buffer_capacity_refuses_before_connect_and_recovers() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState::default()));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let pressure = original.reserve(original.limit() - original.used_bytes() - 12 * 1024).ok_or("pressure")?;
        let first = Pulsar::builder(address.clone(), work.clone()).with_max_frame_bytes(65536).build().await;
        let refused = matches!(&first, Err(PulsarError::Connection(ConnectionError::Io(error))) if error.kind() == StdErrorKind::OutOfMemory);
        let requests = state.lock().map_err(|_| "peer poisoned")?.connect_requests;
        drop(first);
        drop(pressure);
        let client = Pulsar::builder(address, work.clone()).with_max_frame_bytes(65536).build().await?;
        let recovered_requests = state.lock().map_err(|_| "peer poisoned")?.connect_requests;
        assert!(recovered_requests > requests);
        drop(client);
        work.shutdown().await?;
        drop(work);
        assert_eq!(original.used_bytes(), root);
        TestResult::Ok((refused, requests))
    }).await;
    cancel.cancel();
    peer.await??;
    let (refused, requests) = result??;
    assert!(
        refused,
        "wire read/write buffers must be admitted before CONNECT"
    );
    assert_eq!(requests, 0);
    Ok(())
}

/// The original domain must admit compressed output before an actual SEND can reach the peer.
#[tokio::test]
async fn producer_compression_refuses_before_send_and_holds_output_until_retirement() -> TestResult
{
    struct Retired(Arc<AtomicBool>);
    impl Drop for Retired {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        hold_receipt: true,
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone()).with_max_frame_bytes(65536).build().await?;
        let mut producer = client
            .producer()
            .with_topic("persistent://public/default/compression-budget-fixture")
            .with_options(ProducerOptions {
                compression: Some(Compression::Snappy(Default::default())),
                ..Default::default()
            })
            .build_single_topic()
            .await?;

        let source = || -> TestResult<_> {
            let credit = original.reserve(1024).ok_or("source capacity")?;
            let retired = Arc::new(AtomicBool::new(false));
            let owner = Bytes::from_owner(BackingOwner::new(
                [0u8],
                (credit, Retired(Arc::clone(&retired))),
            ));
            Ok((ProducerMessage {
                payload: vec![b'x'; 1024],
                data_owner: Some(owner),
                ..Default::default()
            }, retired))
        };

        let (input, refused_input) = source()?;
        // This 1 KiB Snappy fixture uses its 2 KiB inline table. Leave
        // enough for that workspace and too little for the output bound.
        let keep_free = 2 * 1024 + 512;
        let pressure = original
            .reserve(original.limit().checked_sub(original.used_bytes() + keep_free).ok_or("pressure range")?)
            .ok_or("pressure")?;
        let response = producer.send_non_blocking(input).await;
        let refused = matches!(&response, Err(PulsarError::Producer(ProducerError::Io(error))) if error.kind() == StdErrorKind::OutOfMemory);
        drop(response);
        let sent_before_recovery = state.lock().map_err(|_| "peer poisoned")?.send_requests;
        let refused_input_retired = refused_input.load(Ordering::SeqCst);
        drop(pressure);

        let before = original.used_bytes();
        let (input, recovered_input) = source()?;
        let receipt = producer.send_non_blocking(input).await?;
        loop {
            if state.lock().map_err(|_| "peer poisoned")?.send_requests > sent_before_recovery {
                break;
            }
            tokio_task::yield_now().await;
        }
        drop(receipt);
        let input_retired_after_send = recovered_input.load(Ordering::SeqCst);
        let output_still_held = original.used_bytes() > before;

        producer.close().await?;
        drop(producer);
        drop(client);
        work.shutdown().await?;
        drop(work);
        let root_restored = original.used_bytes() == root;
        TestResult::Ok((refused, sent_before_recovery, refused_input_retired, input_retired_after_send, output_still_held, root_restored))
    }).await;
    cancel.cancel();
    peer.await??;
    let (refused, sent, refused_source, recovered_source, pending_output, restored) = result??;
    assert!(
        refused,
        "compressed output must be admitted before native SEND"
    );
    assert_eq!(sent, 0);
    assert!(
        refused_source && recovered_source,
        "the encoded input owner must retire on refusal or replacement"
    );
    assert!(
        pending_output && restored,
        "compressed backing must outlive the observer and retire with native work"
    );
    Ok(())
}

/// A real producer retains the broker's schema backing after creation returns.
#[tokio::test]
async fn producer_identity_keeps_the_broker_schema_credit_until_retirement() -> TestResult {
    let schema_bytes = 4096;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        producer_schema_version: Some(vec![0x23; schema_bytes]),
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone()).build().await?;
        let before = original.used_bytes();
        let connections = state.lock().map_err(|_| "peer poisoned")?.connect_requests;
        let mut producer = client
            .producer()
            .with_topic("persistent://public/default/schema-owner-fixture")
            .build_single_topic()
            .await?;
        let held = original
            .used_bytes()
            .checked_sub(before)
            .ok_or("producer identity capacity")?;
        let same_connection =
            state.lock().map_err(|_| "peer poisoned")?.connect_requests == connections;
        producer.close().await?;
        drop(producer);
        drop(client);
        work.shutdown().await?;
        drop(work);
        TestResult::Ok((held, same_connection, original.used_bytes() == root))
    })
    .await;
    cancel.cancel();
    peer.await??;
    let (held, same_connection, restored) = result??;
    assert!(
        same_connection,
        "fixture must exclude new wire buffer capacity"
    );
    assert!(
        held >= schema_bytes,
        "producer identity must retain the broker schema credit after extraction"
    );
    assert!(
        restored,
        "producer and native retirement must release the credit"
    );
    Ok(())
}

/// Both per-send schema copies must be admitted before native SEND is accepted.
#[tokio::test]
async fn producer_schema_copies_require_independent_capacity_before_send() -> TestResult {
    let schema_bytes = 4096;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        producer_schema_version: Some(vec![0x23; schema_bytes]),
        hold_receipt: true,
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone())
            .with_max_frame_bytes(65536)
            .build()
            .await?;
        let mut producer = client
            .producer()
            .with_topic("persistent://public/default/send-schema-budget-fixture")
            .with_options(ProducerOptions {
                compression: Some(Compression::None),
                ..Default::default()
            })
            .build_single_topic()
            .await?;
        let input = || ProducerMessage {
            payload: b"state".to_vec(),
            ..Default::default()
        };
        let mut refusals = [false; 2];
        for (refused, keep_free) in refusals.iter_mut().zip([512, schema_bytes + 512]) {
            let before = original.used_bytes();
            let pressure = original
                .reserve(
                    original
                        .limit()
                        .checked_sub(before + keep_free)
                        .ok_or("pressure range")?,
                )
                .ok_or("pressure")?;
            let response = producer.send_non_blocking(input()).await;
            *refused = matches!(
                response,
                Err(PulsarError::Producer(ProducerError::Connection(
                    ConnectionError::Io(error)
                ))) if error.kind() == StdErrorKind::OutOfMemory
            );
            drop(pressure);
            *refused &= original.used_bytes() == before;
        }

        let before = original.used_bytes();
        let sent_before = state.lock().map_err(|_| "peer poisoned")?.send_requests;
        let receipt = producer.send_non_blocking(input()).await?;
        loop {
            if state.lock().map_err(|_| "peer poisoned")?.send_requests > sent_before {
                break;
            }
            tokio_task::yield_now().await;
        }
        drop(receipt);
        let pending_schema_held = original.used_bytes() >= before + schema_bytes;
        producer.close().await?;
        drop(producer);
        drop(client);
        work.shutdown().await?;
        drop(work);
        let sends = state.lock().map_err(|_| "peer poisoned")?.send_requests;
        TestResult::Ok((
            refusals,
            sends,
            pending_schema_held,
            original.used_bytes() == root,
        ))
    })
    .await;
    cancel.cancel();
    peer.await??;
    let (refusals, sends, pending_schema_held, restored) = result??;
    assert_eq!(refusals, [true, true], "both refusals must release credit");
    assert_eq!(sends, 1, "only the unpressured message can reach the peer");
    assert!(
        pending_schema_held,
        "dropping the observer keeps the pending schema"
    );
    assert!(restored, "native retirement releases the pending schema");
    Ok(())
}

/// The decoded lookup command and the retained dial route need overlapping credit.
#[tokio::test]
async fn broker_lookup_admits_cached_address_before_connecting() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let route = format!("{address}/{}", "p".repeat(5120));
    let state = Arc::new(Mutex::new(PeerState {
        lookup_address_override: Some(route.clone()),
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone())
            .with_max_frame_bytes(65536)
            .build()
            .await?;
        let keep_free = route.len() * 4 + 512;
        let pressure = original
            .reserve(
                original
                    .limit()
                    .checked_sub(original.used_bytes() + keep_free)
                    .ok_or("pressure range")?,
            )
            .ok_or("pressure")?;
        let topic = "persistent://public/default/broker-route-budget-fixture";
        let refusal = client.lookup_topic(topic).await;
        let refused = matches!(
            refusal,
            Err(PulsarError::ServiceDiscovery(ServiceDiscoveryError::Connection(
                ConnectionError::Io(error)
            ))) if error.kind() == StdErrorKind::OutOfMemory
        );
        drop(pressure);
        let connects_under_pressure = state.lock().map_err(|_| "peer poisoned")?.connect_requests;
        let before = original.used_bytes();
        let resolved = client.lookup_topic(topic).await?;
        let resolved_correctly = resolved.url.as_str() == route && !resolved.proxy;
        drop(resolved);
        let cached_before = original.used_bytes();
        let first = state.lock().map_err(|_| "peer poisoned")?.connect_requests;
        drop(client.lookup_topic(topic).await?);
        let second = state.lock().map_err(|_| "peer poisoned")?.connect_requests;
        let reused = first == 2 && second == first && original.used_bytes() == cached_before;
        let retained = cached_before >= before + 2 * 8192 + route.len();
        drop(client);
        work.shutdown().await?;
        drop(work);
        TestResult::Ok((
            refused,
            connects_under_pressure,
            resolved_correctly,
            reused,
            retained,
            original.used_bytes() == root,
        ))
    })
    .await;
    cancel.cancel();
    peer.await??;
    let (refused, connects_under_pressure, resolved, reused, retained, restored) = result??;
    assert!(
        refused,
        "the route copy must refuse while the raw result remains owned"
    );
    assert_eq!(connects_under_pressure, 1, "refusal precedes a new CONNECT");
    assert!(
        resolved && reused && retained,
        "the recovered lookup must retain and reuse its route"
    );
    assert!(restored, "native retirement releases the cached route");
    Ok(())
}

/// Cancel the actual connect leader after CONNECT and retry the same route.
#[tokio::test]
async fn canceled_broker_dial_retires_the_route_and_allows_retry() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let proxy_target = "broker.fixture.invalid:6650";
    let state = Arc::new(Mutex::new(PeerState {
        lookup_address_override: Some(format!("pulsar://{proxy_target}/cancel-dial")),
        lookup_via_proxy: true,
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address.clone(), work.clone()).build().await?;
        let before = original.used_bytes();
        state.lock().map_err(|_| "peer poisoned")?.hold_next_connect = true;
        let topic = "persistent://public/default/canceled-broker-dial-fixture";
        {
            let lookup = client.lookup_topic(topic);
            tokio::pin!(lookup);
            tokio::select! {
                outcome = &mut lookup => {
                    return Err(format!("CONNECT completed before cancellation: {outcome:?}").into());
                }
                reached = async {
                    loop {
                        if state.lock().map_err(|_| "peer poisoned")?.connect_requests == 2 {
                            return TestResult::Ok(());
                        }
                        tokio_task::yield_now().await;
                    }
                } => reached?,
            }
        }
        let retired = original.used_bytes() == before;
        let retried = time::timeout(Duration::from_secs(2), client.lookup_topic(topic)).await;
        let recovered = matches!(retried, Ok(Ok(route)) if route.url.as_str() == address
            && route.proxy && route.broker_url == proxy_target);
        let (connects, forwarded) = {
            let state = state.lock().map_err(|_| "peer poisoned")?;
            (state.connect_requests, state.last_proxy_target.as_deref() == Some(proxy_target))
        };
        drop(client);
        work.shutdown().await?;
        drop(work);
        TestResult::Ok((retired, recovered, connects, forwarded, original.used_bytes() == root))
    })
    .await;
    cancel.cancel();
    peer.await??;
    let (retired, recovered, connects, forwarded, restored) = result??;
    assert!(
        retired,
        "canceling the dial must retire its address and wire owners"
    );
    assert!(recovered, "the same route must admit a fresh dial");
    assert_eq!(connects, 3);
    assert!(
        forwarded,
        "retry must send the same target through the service URL"
    );
    assert!(restored, "native retirement releases the replacement route");
    Ok(())
}

/// An actual multi-topic refresh must keep the exact list even if metadata advertises partitions.
#[tokio::test]
async fn native_exact_refresh_keeps_the_subscribed_topic_set() -> TestResult {
    let topics = [
        "persistent://public/default/exact-refresh-a",
        "persistent://public/default/exact-refresh-b",
    ];
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        advertised_partitions: Some(2),
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone()).build().await?;
        let mut consumer = client
            .consumer()
            .with_topics(topics)
            .with_topic_refresh(Duration::from_millis(20))
            .with_subscription("exact-refresh-fixture")
            .build_exact_topics::<Vec<u8>>()
            .await?;
        let idle = time::timeout(Duration::from_millis(160), StreamExt::next(&mut consumer))
            .await
            .is_err();
        consumer.close().await?;
        drop(consumer);
        drop(client);
        work.shutdown().await?;
        drop(work);
        let (metadata_requests, mut subscribed) = {
            let state = state.lock().map_err(|_| "peer poisoned")?;
            (state.metadata_requests, state.subscribed_topics.clone())
        };
        subscribed.sort();
        TestResult::Ok((
            idle,
            metadata_requests,
            subscribed,
            original.used_bytes() == root,
        ))
    })
    .await;
    cancel.cancel();
    peer.await??;
    let (idle, metadata_requests, subscribed, restored) = result??;
    let subscribed: Vec<_> = subscribed.iter().map(String::as_str).collect();
    assert!(idle, "the peer did not send application data");
    assert_eq!(metadata_requests, 0);
    assert_eq!(subscribed.as_slice(), topics.as_slice());
    assert!(restored, "closing the consumer retires native work");
    Ok(())
}

#[tokio::test]
async fn exact_consumer_transport_loss_requires_original_retirement() -> TestResult {
    verify_consumer_retirement(false).await
}

#[tokio::test]
async fn exact_consumer_rejoins_after_original_broker_close() -> TestResult {
    verify_consumer_retirement(true).await
}

/// Use actual Subscribe/Flow/Close frames for both positive proof and uncertainty.
async fn verify_consumer_retirement(broker_proof: bool) -> TestResult {
    let topic = "persistent://public/default/original-consumer-association";
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        consumer_transport_loss_on_flow: !broker_proof,
        consumer_broker_close_on_flow: broker_proof,
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone()).build().await?;
        let mut consumer = client
            .consumer()
            .with_topic(topic)
            .with_subscription("consumer-retirement-fixture")
            .build_exact_topics::<Vec<u8>>()
            .await?;
        let ready = if broker_proof {
            time::timeout(Duration::from_secs(2), async {
                loop {
                    if state.lock().map_err(|_| "peer poisoned")?.consumer_flows.len() >= 2 {
                        return TestResult::Ok(());
                    }
                    tokio_task::yield_now().await;
                }
            }).await.is_ok_and(|result| result.is_ok())
        } else {
            matches!(
                time::timeout(
                    Duration::from_secs(2),
                    StreamExt::next(&mut consumer),
                ).await,
                Ok(None)
            )
        };
        let close = consumer.close().await;
        let retired = if broker_proof {
            close.is_ok()
        } else {
            matches!(close, Err(error) if error.to_string().contains("consumer association remains unconfirmed"))
        };
        drop(consumer);
        drop(client);
        work.shutdown().await?;
        drop(work);
        let (names, metadata_requests) = {
            let state = state.lock().map_err(|_| "peer poisoned")?;
            (state.subscribed_topics.clone(), state.metadata_requests)
        };
        TestResult::Ok((ready, retired, names, metadata_requests, original.used_bytes() == root))
    }).await;
    cancel.cancel();
    peer.await??;
    let (ready, retired, names, metadata_requests, restored) = result??;
    assert!(
        ready && retired,
        "retirement must reflect the original wire proof"
    );
    let count = if broker_proof { 2 } else { 1 };
    assert_eq!(names.len(), count);
    assert!(names.iter().all(|name| name == topic));
    assert_eq!(metadata_requests, 0);
    assert!(restored);
    Ok(())
}

/// An ended topic is still owned until the original broker acknowledges closure.
#[tokio::test]
async fn exact_multi_refresh_keeps_the_unconfirmed_child() -> TestResult {
    let topics = [
        "persistent://public/default/owned-refresh-a",
        "persistent://public/default/owned-refresh-b",
    ];
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        consumer_end_on_flow: true,
        reject_consumer_close: true,
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone()).build().await?;
        let mut consumer = client
            .consumer()
            .with_topics(topics)
            .with_subscription("owned-refresh-fixture")
            .with_topic_refresh(Duration::from_millis(20))
            .build_exact_topics::<Vec<u8>>()
            .await?;
        let reported = matches!(
            time::timeout(Duration::from_millis(250), StreamExt::next(&mut consumer)).await,
            Ok(Some(Err(_)))
        );
        let retained = matches!(consumer.close().await, Err(error)
            if error.to_string().contains("consumer association remains unconfirmed"));
        drop(consumer);
        drop(client);
        work.shutdown().await?;
        drop(work);
        let subscriptions = state
            .lock()
            .map_err(|_| "peer poisoned")?
            .consumer_subscriptions;
        TestResult::Ok((
            reported,
            retained,
            subscriptions,
            original.used_bytes() == root,
        ))
    })
    .await;
    cancel.cancel();
    peer.await??;
    let (reported, retained, subscriptions, restored) = result??;
    assert!(
        reported && retained,
        "the child must remain available to the original close path"
    );
    assert_eq!(
        subscriptions, 2,
        "refresh cannot replace the unresolved original child"
    );
    assert!(restored);
    Ok(())
}

/// Stop the fixture after its required replies while the client transport is still live.
/// Keeping the handle in the slot until join also makes timeout cleanup safe.
async fn stop_correlation_peer(
    cancel: &CancellationToken,
    peer: &mut Option<JoinHandle<TestResult>>,
) -> TestResult {
    cancel.cancel();
    let Some(task) = peer.as_mut() else {
        return Ok(());
    };
    let outcome = task.await;
    *peer = None;
    outcome?
}

/// A caller can abandon a build after the original writer has submitted Subscribe.
#[tokio::test]
async fn abandoned_exact_build_closes_the_submitted_consumer() -> TestResult {
    let topic = "persistent://public/default/abandoned-subscribe";
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        hold_subscribe_topic: Some(topic.into()),
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let mut peer = Some(session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    ));
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone()).build().await?;
        {
            let building = client
                .consumer()
                .with_topic(topic)
                .with_subscription("abandoned-subscribe-fixture")
                .build_exact_topics::<Vec<u8>>();
            tokio::pin!(building);
            tokio::select! {
                outcome = &mut building => {
                    drop(outcome);
                    return Err("build completed before its withheld response".into());
                }
                observed = async {
                    loop {
                        if state.lock().map_err(|_| "peer poisoned")?.consumer_subscriptions == 1 {
                            return TestResult::Ok(());
                        }
                        tokio_task::yield_now().await;
                    }
                } => observed?,
            }
        }
        let original_closed = time::timeout(Duration::from_secs(2), async {
            loop {
                {
                    let state = state.lock().map_err(|_| "peer poisoned")?;
                    if let Some(id) = state.consumer_close_ids.first() {
                        return TestResult::Ok(
                            state.consumer_subscribe_ids.as_slice() == [(topic.to_owned(), *id)],
                        );
                    }
                }
                tokio_task::yield_now().await;
            }
        })
        .await
        .is_ok_and(|result| result.is_ok_and(|matched| matched));
        let close_roundtrip = if original_closed {
            // The same peer must finish writing CloseConsumer success before
            // replying to the following lookup on that socket.
            drop(client.lookup_topic(topic).await?);
            state.lock().map_err(|_| "peer poisoned")?.connect_requests == 1
        } else {
            false
        };
        stop_correlation_peer(&cancel, &mut peer).await?;
        drop(client);
        work.shutdown().await?;
        drop(work);
        TestResult::Ok((
            original_closed,
            close_roundtrip,
            original.used_bytes() == root,
        ))
    })
    .await;
    let peer_result = stop_correlation_peer(&cancel, &mut peer).await;
    let (original_closed, close_roundtrip, restored) = result??;
    peer_result?;
    assert!(original_closed && close_roundtrip && restored);
    Ok(())
}

/// A multi-topic build waits for original rollback even when a sibling is rejected.
#[tokio::test]
async fn exact_partial_build_waits_for_the_original_close_receipt() -> TestResult {
    let good = "persistent://public/default/build-a-accepted";
    let denied = "persistent://public/default/build-z-denied";
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let release = Arc::new(Notify::new());
    let state = Arc::new(Mutex::new(PeerState {
        reject_subscribe_topic: Some(denied.into()),
        consumer_close_release: Some(Arc::clone(&release)),
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let peer = session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    );
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone()).build().await?;
        let building = client
            .consumer()
            .with_topics([good, denied])
            .with_subscription("partial-subscribe-fixture")
            .build_exact_topics::<Vec<u8>>();
        let (waited, outcome) = {
            tokio::pin!(building);
            tokio::select! {
                outcome = &mut building => {
                    release.notify_one();
                    (false, outcome)
                }
                observed = async {
                    loop {
                        {
                            let state = state.lock().map_err(|_| "peer poisoned")?;
                            if let Some(id) = state.consumer_close_ids.first() {
                                let original = state.consumer_subscribe_ids.iter()
                                    .any(|(topic, original)| topic == good && original == id);
                                return TestResult::Ok(original);
                            }
                        }
                        tokio_task::yield_now().await;
                    }
                } => {
                    let original = observed?;
                    let premature = time::timeout(Duration::from_millis(40), &mut building).await;
                    release.notify_one();
                    match premature {
                        Ok(outcome) => (false, outcome),
                        Err(_) => (original, building.await),
                    }
                }
            }
        };
        let original_rejection = matches!(outcome, Err(error)
            if error.to_string().contains("fixture denies the second subscription"));
        drop(client);
        work.shutdown().await?;
        drop(work);
        TestResult::Ok((waited, original_rejection, original.used_bytes() == root))
    })
    .await;
    cancel.cancel();
    peer.await??;
    let (waited, original_rejection, restored) = result??;
    assert!(waited && original_rejection && restored);
    Ok(())
}

/// Reuse two control slots, consume late replies, and retire the receiver at its cache limit.
#[tokio::test]
async fn confirmed_subscribe_rollback_releases_request_and_consumes_late_replies() -> TestResult {
    for attempt in 0..16 {
        verify_subscribe_correlation_rounds()
            .await
            .map_err(|error| format!("TCP repetition {attempt}: {error}"))?;
    }
    Ok(())
}

async fn verify_subscribe_correlation_rounds() -> TestResult {
    let topic = "persistent://public/default/late-subscribe-correlation";
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(PeerState {
        hold_subscribe_topic: Some(topic.into()),
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let mut peer = Some(session_owner_tests::spawn_pending_data_peer(
        listener,
        address.clone(),
        Arc::clone(&state),
        cancel.clone(),
    ));
    let result = time::timeout(Duration::from_secs(10), async {
        let original = ByteBudget::try_new(2 * 1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder(address, work.clone())
            .with_request_limits(RequestLimits::new(1, 2, 2)?)
            .build().await?;
        let mut build = ExactConsumerBuild::default();

        let mut first_four_on_origin = false;
        for round in 0..6 {
            if round == 4 {
                drop(client.lookup_topic(topic).await?);
                first_four_on_origin = state.lock().map_err(|_| "peer poisoned")?.connect_requests == 1;
            }
            if round == 2 {
                state.lock().map_err(|_| "peer poisoned")?.release_subscribe_replies_on_lookup = true;
                // The peer writes both late responses before this unrelated lookup reply.
                drop(client.lookup_topic(topic).await?);
            }
            {
                let pending = build.build::<Vec<u8>, _>(
                    client.consumer().with_topic(topic).with_subscription("late-subscribe-fixture"),
                );
                tokio::pin!(pending);
                tokio::select! {
                    outcome = &mut pending => {
                        drop(outcome);
                        return Err("withheld Subscribe completed before rollback".into());
                    }
                    observed = async {
                        loop {
                            if state.lock().map_err(|_| "peer poisoned")?.consumer_subscriptions > round {
                                return TestResult::Ok(());
                            }
                            tokio_task::yield_now().await;
                        }
                    } => observed?,
                }
            }
            if let Err(error) = build.retire().await {
                let (connections, subscribes, closes, late) = {
                    let state = state.lock().map_err(|_| "peer poisoned")?;
                    (state.connect_requests, state.consumer_subscribe_ids.clone(),
                     state.consumer_close_ids.clone(), state.late_subscribe_replies)
                };
                drop(client);
                work.shutdown().await?;
                return Err(format!("round {round}, {connections} connections, Subscribe {subscribes:?}, CloseConsumer {closes:?}, late replies {late}: {error:?}").into());
            }
        }
        drop(client.lookup_topic(topic).await?);
        let (replaced_at_limit, exact_closes, late) = {
            let state = state.lock().map_err(|_| "peer poisoned")?;
            let ids: Vec<_> = state.consumer_subscribe_ids.iter().map(|(_, id)| *id).collect();
            (state.connect_requests == 2, ids == state.consumer_close_ids && ids.len() == 6,
             state.late_subscribe_replies)
        };
        stop_correlation_peer(&cancel, &mut peer).await?;
        drop(build);
        drop(client);
        work.shutdown().await?;
        drop(work);
        TestResult::Ok((first_four_on_origin, replaced_at_limit, exact_closes, late, original.used_bytes() == root))
    }).await;
    let peer_result = stop_correlation_peer(&cancel, &mut peer).await;
    let (first_four_on_origin, replaced_at_limit, exact_closes, late, restored) = result??;
    peer_result?;
    assert!(first_four_on_origin && replaced_at_limit && exact_closes && restored);
    assert_eq!(late, 2);
    Ok(())
}

#[tokio::test]
async fn original_deadline_and_cancellation_span_cold_topic_and_physical_producer() -> TestResult {
    for stage in [Type::PartitionedMetadata, Type::Producer] {
        for expiry in [true, false] {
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
                            connections.spawn(serve_connection(stream, peer_address.clone(), Arc::clone(&peer_state), 0));
                        }
                        Some(result) = connections.join_next(), if !connections.is_empty() => { result??; }
                    }
                }
                connections.abort_all();
                while connections.join_next().await.is_some() {}
                TestResult::Ok(())
            });

            let result = time::timeout(Duration::from_secs(10), async {
                let client = Pulsar::builder(address, TokioExecutor).build().await?;
                let mut cache = ProducerCache::new(client, PulsarProducerConfig::default())?;
                let entered = Arc::new(Notify::new());
                let release = Arc::new(Notify::new());
                state.lock().map_err(|_| "peer poisoned")?.hold_command =
                    Some((stage, Arc::clone(&entered), Arc::clone(&release)));
                let call = CancellationToken::new();
                let input = || OutboundMessage {
                    data_owner: None,
                    payload: b"state".to_vec(),
                    partition_key: Some("frozen".into()),
                    properties: HashMap::new(),
                    event_time: None,
                };
                let topic = "persistent://public/default/deadline";
                let deadline =
                    Instant::now() + Duration::from_millis(if expiry { 350 } else { 5000 });
                let delayed = async {
                    entered.notified().await;
                    if expiry {
                        time::sleep_until(deadline.into()).await;
                    } else {
                        call.cancel();
                    }
                    release.notify_one();
                };
                let (result, ()) = tokio::join!(
                    cache.send(deadline, &call, topic.into(), input(), None),
                    delayed
                );
                assert!(
                    matches!(result,Err(DeliveryError::TimedOut) if expiry)
                        || matches!(result,Err(DeliveryError::Cancelled) if !expiry)
                );
                assert_eq!(state.lock().map_err(|_| "peer poisoned")?.send_requests, 0);
                cache
                    .send(
                        Instant::now() + Duration::from_secs(4),
                        &CancellationToken::new(),
                        topic.into(),
                        input(),
                        None,
                    )
                    .await?
                    .await?;
                assert_eq!(state.lock().map_err(|_| "peer poisoned")?.send_requests, 1);
                cache.close().await?;
                TestResult::Ok(())
            })
            .await;
            cancel.cancel();
            peer.await??;
            result??;
        }
    }
    Ok(())
}
