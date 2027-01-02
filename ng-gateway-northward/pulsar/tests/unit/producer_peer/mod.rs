//! An isolated binary-protocol peer exercises the real client and SDK supervisor.

use super::ProducerCache;
use crate::config::{PulsarCompression, PulsarProducerConfig};
use bytes::BytesMut;
use futures_util::StreamExt;
use ng_gateway_sdk::delivery::DeliveryError;
use prost::Message;
use pulsar::{
    error::ConnectionError,
    message::{Codec, Message as WireMessage},
    producer::Message as ProducerMessage,
    proto::{
        base_command::Type, command_lookup_topic_response::LookupType as BrokerLookup,
        command_partitioned_topic_metadata_response::LookupType, BaseCommand, CommandAck,
        CommandAckResponse, CommandCloseConsumer, CommandConnected, CommandError,
        CommandLookupTopicResponse, CommandMessage, CommandPartitionedTopicMetadataResponse,
        CommandPong, CommandProducerSuccess, CommandRedeliverUnacknowledgedMessages,
        CommandSendError, CommandSendReceipt, CommandSuccess, MessageIdData, ServerError,
    },
    Error as PulsarError, OperationRetryOptions, Payload, Pulsar, TokioExecutor,
};
use std::{
    error::Error,
    future::Future,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    mem,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinSet,
    time,
};
use tokio_util::{
    codec::{Decoder, Encoder},
    sync::CancellationToken,
};

#[path = "../session_owner.rs"]
mod session_owner_tests;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Default)]
struct PeerState {
    hold_command: Option<(Type, Arc<Notify>, Arc<Notify>)>,
    declared_connect_remaining: Option<u32>,
    proxy_target: Option<&'static str>,
    proxy_connects: Vec<String>,
    metadata_requests: usize,
    advertised_partitions: Option<u32>,
    partitions_after_first_lookup: Option<u32>,
    producers: Vec<String>,
    producer_ids: Vec<u64>,
    deny_rebuild: bool,
    send_error: Option<ServerError>,
    send_requests: usize,
    send_sequences: Vec<u64>,
    omit_receipt_id: bool,
    closed_producers: Vec<u64>,
    producer_closed: Arc<Notify>,
    denied_topic: Option<&'static str>,
    accepted_consumers: Vec<u64>,
    closed_consumers: Vec<u64>,
    interrupt_first_flow: bool,
    flow_requests: usize,
    lookup_unavailable: bool,
    lookup_refused: Arc<Notify>,
    subscribed_topics: Vec<String>,
    readback: Option<pulsar::proto::CommandSubscribe>,
    published: Option<Payload>,
    consumer_payloads: Vec<Payload>,
    repeat_entry: Option<Payload>,
    ack_received: Arc<Notify>,
    ack_error: Option<ServerError>,
    acknowledgements: Vec<CommandAck>,
    redeliveries: Vec<CommandRedeliverUnacknowledgedMessages>,
    nack_received: Arc<Notify>,
}

async fn with_peer<F>(
    fixture: PeerState,
    scenario: impl FnOnce(String, Arc<Mutex<PeerState>>) -> F,
) -> TestResult
where
    F: Future<Output = TestResult>,
{
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("pulsar://{}", listener.local_addr()?);
    let state = Arc::new(Mutex::new(fixture));
    let scenario = time::timeout(
        Duration::from_secs(10),
        scenario(address.clone(), Arc::clone(&state)),
    );
    tokio::pin!(scenario);
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            result = &mut scenario => return result?,
            accepted = listener.accept(), if connections.len() < 8 => {
                let (stream, _) = accepted?;
                stream.set_nodelay(true)?;
                connections.spawn(serve_connection(stream, address.clone(), Arc::clone(&state)));
            }
            Some(done) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = done? {
                    let retired = error.downcast_ref::<IoError>().is_some_and(|error| {
                        matches!(error.kind(), StdErrorKind::BrokenPipe | StdErrorKind::ConnectionReset)
                    });
                    if !retired {
                        return Err(error);
                    }
                }
            }
        }
    }
}

async fn read_frame(stream: &mut TcpStream) -> TestResult<Option<WireMessage>> {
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
    let mut frame = BytesMut::zeroed(size + 4);
    frame[..4].copy_from_slice(&(size as u32).to_be_bytes());
    stream.read_exact(&mut frame[4..]).await?;
    // Keep an independent protobuf check alongside frame and CRC validation.
    let command_len = u32::from_be_bytes(frame[4..8].try_into()?) as usize;
    let command = BaseCommand::decode(
        frame
            .get(8..8 + command_len)
            .ok_or("truncated peer command")?,
    )?;
    let decoded = Codec::default()
        .decode(&mut frame)?
        .ok_or("truncated peer frame")?;
    assert!(frame.is_empty());
    assert_eq!(decoded.command, command);
    Ok(Some(decoded))
}

fn success(request_id: u64) -> BaseCommand {
    BaseCommand {
        r#type: Type::Success as i32,
        success: Some(CommandSuccess {
            request_id,
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn denied(request_id: u64) -> BaseCommand {
    BaseCommand {
        r#type: Type::Error as i32,
        error: Some(CommandError {
            request_id,
            error: ServerError::AuthorizationError as i32,
            message: "fixture refused this operation".into(),
        }),
        ..Default::default()
    }
}

async fn deliver(
    stream: &mut TcpStream,
    consumer_id: u64,
    message_id: MessageIdData,
    payload: Payload,
    repeated: bool,
) -> TestResult {
    let message = WireMessage {
        command: BaseCommand {
            r#type: Type::Message as i32,
            message: Some(CommandMessage {
                consumer_id,
                message_id,
                redelivery_count: repeated.then_some(1),
                ..Default::default()
            }),
            ..Default::default()
        },
        payload: Some(payload),
    };
    let mut wire = BytesMut::new();
    Codec::default().encode(message, &mut wire)?;
    stream.write_all(&wire).await?;
    Ok(())
}

async fn serve_connection(
    mut stream: TcpStream,
    address: String,
    state: Arc<Mutex<PeerState>>,
) -> TestResult {
    while let Some(WireMessage { command, payload }) = read_frame(&mut stream).await? {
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
        let response = match Type::try_from(command.r#type)? {
            Type::Connect => {
                let declared = {
                    let mut state = state.lock().map_err(|_| "peer poisoned")?;
                    if let Some(target) = command
                        .connect
                        .ok_or("missing CONNECT")?
                        .proxy_to_broker_url
                    {
                        state.proxy_connects.push(target);
                    }
                    state.declared_connect_remaining
                };
                if let Some(declared) = declared {
                    stream.write_u32(declared).await?;
                    continue;
                }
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
                let state = state.lock().map_err(|_| "peer poisoned")?;
                let lookup = if state.lookup_unavailable {
                    state.lookup_refused.notify_one();
                    CommandLookupTopicResponse {
                        request_id: request.request_id,
                        response: Some(BrokerLookup::Failed as i32),
                        error: Some(ServerError::ServiceNotReady as i32),
                        ..Default::default()
                    }
                } else {
                    CommandLookupTopicResponse {
                        request_id: request.request_id,
                        broker_service_url: Some(state.proxy_target.map_or_else(
                            || address.clone(),
                            |target| format!("pulsar://{target}"),
                        )),
                        proxy_through_service_url: Some(state.proxy_target.is_some()),
                        response: Some(BrokerLookup::Connect as i32),
                        authoritative: Some(true),
                        ..Default::default()
                    }
                };
                BaseCommand {
                    r#type: Type::LookupResponse as i32,
                    lookup_topic_response: Some(lookup),
                    ..Default::default()
                }
            }
            Type::Producer => {
                let request = command.producer.ok_or("missing producer command")?;
                let mut state = state.lock().map_err(|_| "peer poisoned")?;
                state.producers.push(request.topic);
                state.producer_ids.push(request.producer_id);
                if state.deny_rebuild && state.producers.len() > 1 {
                    denied(request.request_id)
                } else {
                    BaseCommand {
                        r#type: Type::ProducerSuccess as i32,
                        producer_success: Some(CommandProducerSuccess {
                            request_id: request.request_id,
                            producer_name: format!("peer-{}", request.producer_id),
                            producer_ready: Some(true),
                            last_sequence_id: Some(-1),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }
                }
            }
            Type::Send => {
                let request = command.send.ok_or("missing send command")?;
                let mut state = state.lock().map_err(|_| "peer poisoned")?;
                state.published = payload;
                state.send_requests += 1;
                state.send_sequences.push(request.sequence_id);
                if let Some(error) = state.send_error.take() {
                    BaseCommand {
                        r#type: Type::SendError as i32,
                        send_error: Some(CommandSendError {
                            producer_id: request.producer_id,
                            sequence_id: request.sequence_id,
                            error: error as i32,
                            message: "fixture refused SEND".into(),
                        }),
                        ..Default::default()
                    }
                } else {
                    BaseCommand {
                        r#type: Type::SendReceipt as i32,
                        send_receipt: Some(CommandSendReceipt {
                            producer_id: request.producer_id,
                            sequence_id: request.sequence_id,
                            message_id: (!state.omit_receipt_id).then_some(MessageIdData {
                                ledger_id: 17,
                                entry_id: 39,
                                partition: Some(3),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }
                }
            }
            Type::CloseProducer => {
                let request = command.close_producer.ok_or("missing close command")?;
                let mut state = state.lock().map_err(|_| "peer poisoned")?;
                state.closed_producers.push(request.producer_id);
                state.producer_closed.notify_one();
                success(request.request_id)
            }
            Type::Subscribe => {
                let request = command.subscribe.ok_or("missing subscribe")?;
                let mut state = state.lock().map_err(|_| "peer poisoned")?;
                let refused = state.denied_topic == Some(request.topic.as_str());
                if request.durable == Some(false) {
                    state.readback = Some(request.clone());
                }
                state.subscribed_topics.push(request.topic);
                if refused {
                    denied(request.request_id)
                } else {
                    state.accepted_consumers.push(request.consumer_id);
                    success(request.request_id)
                }
            }
            Type::Flow => {
                let flow = command.flow.ok_or("missing flow")?;
                let burst = {
                    let mut state = state.lock().map_err(|_| "peer poisoned")?;
                    state.flow_requests += 1;
                    if state.interrupt_first_flow && state.flow_requests == 1 {
                        state.lookup_unavailable = true;
                        None
                    } else {
                        Some(mem::take(&mut state.consumer_payloads))
                    }
                };
                if let Some(payloads) = burst {
                    for (entry, payload) in payloads.into_iter().enumerate() {
                        let id = MessageIdData {
                            ledger_id: 1,
                            entry_id: entry as u64,
                            ..Default::default()
                        };
                        deliver(&mut stream, flow.consumer_id, id, payload, false).await?;
                    }
                    let stored = {
                        let mut state = state.lock().map_err(|_| "peer poisoned")?;
                        if state.readback.is_some() {
                            state.published.take()
                        } else {
                            None
                        }
                    };
                    if let Some(payload) = stored {
                        let id = MessageIdData {
                            ledger_id: 17,
                            entry_id: 39,
                            partition: Some(3),
                            ..Default::default()
                        };
                        deliver(&mut stream, flow.consumer_id, id, payload, false).await?;
                    }
                    continue;
                }
                BaseCommand {
                    r#type: Type::CloseConsumer as i32,
                    close_consumer: Some(CommandCloseConsumer {
                        consumer_id: flow.consumer_id,
                        request_id: u64::MAX,
                    }),
                    ..Default::default()
                }
            }
            Type::Ack => {
                let ack = command.ack.ok_or("missing ack")?;
                let consumer_id = ack.consumer_id;
                let request_id = ack.request_id;
                let mut state = state.lock().map_err(|_| "peer poisoned")?;
                state.acknowledgements.push(ack);
                state.ack_received.notify_one();
                if request_id.is_none() {
                    continue;
                }
                BaseCommand {
                    r#type: Type::AckResponse as i32,
                    ack_response: Some(CommandAckResponse {
                        consumer_id,
                        request_id,
                        error: state.ack_error.map(|e| e as i32),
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
                    state.nack_received.notify_one();
                    state.repeat_entry.take()
                };
                if let Some(payload) = payload {
                    deliver(
                        &mut stream,
                        consumer_id,
                        MessageIdData {
                            ledger_id: 1,
                            entry_id: 0,
                            ..Default::default()
                        },
                        payload,
                        true,
                    )
                    .await?;
                }
                continue;
            }
            Type::CloseConsumer => {
                let request = command.close_consumer.ok_or("missing consumer close")?;
                state
                    .lock()
                    .map_err(|_| "peer poisoned")?
                    .closed_consumers
                    .push(request.consumer_id);
                success(request.request_id)
            }
            Type::Ping => BaseCommand {
                r#type: Type::Pong as i32,
                pong: Some(CommandPong {}),
                ..Default::default()
            },
            kind => return Err(format!("unexpected peer command {kind:?}").into()),
        };
        let mut wire = BytesMut::new();
        Codec::default().encode(
            WireMessage {
                command: response,
                payload: None,
            },
            &mut wire,
        )?;
        stream.write_all(&wire).await?;
    }
    Ok(())
}

fn message(payload: Vec<u8>) -> ProducerMessage {
    ProducerMessage {
        payload,
        partition_key: Some("fixed-device".into()),
        ..Default::default()
    }
}

async fn verify_metadata_race(topic: &str, expected_metadata_requests: usize) -> TestResult {
    with_peer(PeerState::default(), |address, state| async move {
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
            cache
                .send(
                    Instant::now() + Duration::from_secs(5),
                    &CancellationToken::new(),
                    topic.into(),
                    message(b"state".to_vec()),
                    None,
                )
                .await?
                .await?;
        }
        cache.close().await?;
        let state = state.lock().map_err(|_| "peer state poisoned")?;
        assert_eq!(
            state.metadata_requests, expected_metadata_requests,
            "unexpected partition metadata request count for {topic}"
        );
        assert_eq!(state.producers, [topic]);
        assert_eq!(state.send_requests, 3);
        Ok(())
    })
    .await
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
        "persistent://public/default-partition-0/racing-metadata",
        "persistent://public/default/racing-partition-+1",
        "persistent://public/default/racing-partition-1a",
        "persistent://public/default/racing-partition--0",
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

#[tokio::test]
async fn outgoing_frame_refusal_precedes_send_and_preserves_connection() -> TestResult {
    with_peer(PeerState::default(), |address, state| async move {
        let client = Pulsar::builder(address, TokioExecutor)
            .with_max_frame_bytes(1024)
            .build()
            .await?;
        let mut cache = ProducerCache::new(
            client,
            PulsarProducerConfig {
                compression: PulsarCompression::None,
                ..Default::default()
            },
        )?;
        let topic = "persistent://public/default/frame-refusal-partition-3";
        let cancel = CancellationToken::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let rejected = cache
            .send(
                deadline,
                &cancel,
                topic.into(),
                message(vec![1; 2048]),
                None,
            )
            .await;
        assert!(matches!(rejected, Err(DeliveryError::PayloadRejected(_))));
        assert_eq!(state.lock().map_err(|_| "peer poisoned")?.send_requests, 0);
        cache
            .send(
                deadline,
                &cancel,
                topic.into(),
                message(b"state".to_vec()),
                None,
            )
            .await?
            .await?;
        cache.close().await?;
        let state = state.lock().map_err(|_| "peer poisoned")?;
        assert_eq!(state.send_requests, 1);
        assert_eq!(state.producers, [topic]);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn original_deadline_and_cancellation_span_cold_topic_and_physical_producer() -> TestResult {
    for stage in [Type::PartitionedMetadata, Type::Producer] {
        for expiry in [true, false] {
            with_peer(PeerState::default(), |address, state| async move {
                let client = Pulsar::builder(address, TokioExecutor).build().await?;
                let mut cache = ProducerCache::new(client, PulsarProducerConfig::default())?;
                let entered = Arc::new(Notify::new());
                let release = Arc::new(Notify::new());
                state.lock().map_err(|_| "peer poisoned")?.hold_command =
                    Some((stage, Arc::clone(&entered), Arc::clone(&release)));
                let call = CancellationToken::new();
                let input = || message(b"state".to_vec());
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
                    matches!(result, Err(DeliveryError::TimedOut) if expiry)
                        || matches!(result, Err(DeliveryError::Cancelled) if !expiry)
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
                cache.close().await?;
                let state = state.lock().map_err(|_| "peer poisoned")?;
                assert_eq!(state.send_requests, 1);
                assert_eq!(state.producers.len(), 1, "a late success must be reused");
                if stage == Type::Producer {
                    assert_eq!(state.producers, [topic]);
                }
                assert_eq!(state.closed_producers, state.producer_ids);
                Ok(())
            })
            .await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn rejected_ack_response_is_not_a_successful_local_enqueue() -> TestResult {
    let fixture = PeerState {
        ack_error: Some(ServerError::AuthorizationError),
        consumer_payloads: vec![Payload {
            metadata: Default::default(),
            data: vec![1],
        }],
        ..Default::default()
    };
    with_peer(fixture, |address, state| async move {
        let client = Pulsar::builder(address, TokioExecutor).build().await?;
        let mut consumer = client
            .consumer()
            .with_topic("persistent://public/default/ack-rejection")
            .with_subscription("ack-rejection")
            .build_exact::<Vec<u8>>()
            .await?;
        let msg = consumer.next().await.ok_or("no delivery")??;
        let result = consumer.ack_with_response(&msg).await;
        assert!(
            matches!(
                result,
                Err(PulsarError::Connection(ConnectionError::PulsarError(
                    Some(ServerError::AuthorizationError),
                    _
                )))
            ),
            "unexpected ACK result: {result:?}"
        );
        consumer.close().await?;
        let state = state.lock().map_err(|_| "peer poisoned")?;
        assert_eq!(state.acknowledgements.len(), 1);
        assert!(state.acknowledgements[0].request_id.is_some());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn ack_and_close_progress_while_the_decoded_queue_is_full() -> TestResult {
    let fixture = PeerState {
        consumer_payloads: (0..6)
            .map(|index| Payload {
                metadata: Default::default(),
                data: vec![index],
            })
            .collect(),
        ..Default::default()
    };
    with_peer(fixture, |address, state| async move {
        let client = Pulsar::builder(address, TokioExecutor).build().await?;
        let mut consumer = client
            .consumer()
            .with_topic("persistent://public/default/full-queue")
            .with_subscription("full-queue")
            .with_options(pulsar::ConsumerOptions::default().with_receiver_queue_size(1))
            .with_batch_size(6)
            .build_exact::<Vec<u8>>()
            .await?;
        let first = consumer.next().await.ok_or("no delivery")??;
        assert_eq!(first.payload.data, [0]);
        // Let the engine fill the queue and block on the remainder of the granted burst.
        time::sleep(Duration::from_millis(30)).await;
        time::timeout(Duration::from_secs(1), consumer.ack_with_response(&first)).await??;
        let second = consumer.next().await.ok_or("no second entry")??;
        let nack = Arc::clone(&state.lock().map_err(|_| "peer poisoned")?.nack_received);
        consumer
            .nack_with_id(&second.topic, second.message_id().clone())
            .await?;
        time::timeout(Duration::from_secs(1), nack.notified()).await?;
        time::timeout(Duration::from_secs(1), consumer.close()).await??;
        let state = state.lock().map_err(|_| "peer poisoned")?;
        assert_eq!(state.redeliveries.len(), 1);
        assert_eq!(
            state.redeliveries[0].message_ids,
            [second.message_id().clone()]
        );
        assert_eq!(state.acknowledgements.len(), 1);
        assert_eq!(
            state.acknowledgements[0].message_id,
            [first.message_id().clone()]
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn invalid_batch_counts_do_not_expand_or_acknowledge_and_next_entry_survives() -> TestResult {
    let mut fixture = PeerState::default();
    for count in [Some(-1), Some(0), Some(4097), None] {
        fixture.consumer_payloads.push(Payload {
            metadata: pulsar::proto::MessageMetadata {
                num_messages_in_batch: count,
                ..Default::default()
            },
            data: vec![42],
        });
    }
    with_peer(fixture, |address, state| async move {
        let client = Pulsar::builder(address, TokioExecutor).build().await?;
        let mut consumer = client
            .consumer()
            .with_topic("persistent://public/default/batch-limits")
            .with_subscription("batch-limits")
            .build_exact::<Vec<u8>>()
            .await?;
        for _ in 0..3 {
            assert!(matches!(
                consumer.next().await,
                Some(Err(PulsarError::Connection(ConnectionError::Decoding(_))))
            ));
        }
        let next = consumer.next().await.ok_or("lost following entry")??;
        assert_eq!(next.message_id().entry_id, 3);
        assert_eq!(next.payload.data, [42]);
        consumer.close().await?;
        assert!(state
            .lock()
            .map_err(|_| "peer poisoned")?
            .acknowledgements
            .is_empty());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn cancelled_proxy_dial_completes_once_and_allows_same_route_retry() -> TestResult {
    let target = "broker.fixture.invalid:6650";
    let fixture = PeerState {
        proxy_target: Some(target),
        ..Default::default()
    };
    with_peer(fixture, |address, state| async move {
        let client = Pulsar::builder(address.clone(), TokioExecutor).build().await?;
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        state.lock().map_err(|_| "peer poisoned")?.hold_command =
            Some((Type::Connect, Arc::clone(&entered), Arc::clone(&release)));
        let topic = "persistent://public/default/redirect";
        tokio::select! {
            _ = entered.notified() => {},
            _ = client.lookup_topic(topic) => return Err("lookup completed before handshake".into()),
        }
        // Drop the first caller while its broker CONNECT is still unanswered.
        release.notify_one();
        let route = time::timeout(Duration::from_secs(2), client.lookup_topic(topic)).await??;
        assert!(route.proxy);
        assert_eq!(route.broker_url, target);
        assert_eq!(route.url.as_str(), address);
        assert_eq!(state.lock().map_err(|_| "peer poisoned")?.proxy_connects, [target]);
        Ok(())
    }).await
}

#[tokio::test]
async fn close_waits_for_late_producer_and_closes_it_once() -> TestResult {
    for expire in [false, true] {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let fixture = PeerState {
            hold_command: Some((Type::Producer, Arc::clone(&entered), Arc::clone(&release))),
            ..Default::default()
        };
        with_peer(fixture, |address, state| async move {
            let client = Pulsar::builder(address, TokioExecutor).build().await?;
            let mut cache = ProducerCache::new(
                client.clone(),
                PulsarProducerConfig {
                    close_timeout_ms: if expire { 50 } else { 2000 },
                    ..Default::default()
                },
            )?;
            let closed = Arc::clone(&state.lock().map_err(|_| "peer poisoned")?.producer_closed);
            let topic = "persistent://public/default/late-producer";
            let cancel = CancellationToken::new();
            let (result, ()) = tokio::join!(
                cache.send(
                    Instant::now() + Duration::from_secs(3),
                    &cancel,
                    topic.into(),
                    message(vec![1]),
                    None
                ),
                async {
                    entered.notified().await;
                    cancel.cancel();
                }
            );
            assert!(matches!(result, Err(DeliveryError::Cancelled)));
            let close = cache.close();
            tokio::pin!(close);
            assert!(futures_util::poll!(close.as_mut()).is_pending());
            if expire {
                assert!(matches!(
                    close.await,
                    Err(ng_gateway_sdk::error::NorthwardError::ShutdownIncomplete { .. })
                ));
                release.notify_one();
            } else {
                release.notify_one();
                close.await?;
            }
            time::timeout(Duration::from_secs(2), closed.notified()).await?;
            // Keep the connection alive across drop and synchronize on another round trip.
            tokio::task::yield_now().await;
            client.lookup_topic(topic).await?;
            let state = state.lock().map_err(|_| "peer poisoned")?;
            assert_eq!(state.send_requests, 0);
            assert_eq!(state.producers, [topic]);
            assert_eq!(state.closed_producers, state.producer_ids);
            Ok(())
        })
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn cancelled_or_expired_cached_send_before_rebuild_is_retryable() -> TestResult {
    let fixture = PeerState {
        send_error: Some(ServerError::PersistenceError),
        ..Default::default()
    };
    with_peer(fixture, |address, state| async move {
        let client = Pulsar::builder(address, TokioExecutor).build().await?;
        let mut cache = ProducerCache::new(client, PulsarProducerConfig::default())?;
        let topic = "persistent://public/default/rebuild";
        let later = || Instant::now() + Duration::from_secs(3);
        let receipt = cache
            .send(
                later(),
                &CancellationToken::new(),
                topic.into(),
                message(vec![0]),
                None,
            )
            .await?;
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        state.lock().map_err(|_| "peer poisoned")?.hold_command =
            Some((Type::Producer, Arc::clone(&entered), Arc::clone(&release)));
        entered.notified().await;
        // The first message owns the native reconnect lock until ProducerSuccess.
        let cancel = CancellationToken::new();
        {
            let second = cache.send(later(), &cancel, topic.into(), message(vec![1]), None);
            tokio::pin!(second);
            assert!(futures_util::poll!(second.as_mut()).is_pending());
            cancel.cancel();
            assert!(matches!(second.await, Err(DeliveryError::Cancelled)));
        }
        let third = cache
            .send(
                Instant::now() + Duration::from_millis(40),
                &CancellationToken::new(),
                topic.into(),
                message(vec![2]),
                None,
            )
            .await;
        assert!(matches!(third, Err(DeliveryError::TimedOut)));
        release.notify_one();
        receipt.await?;
        cache.close().await?;
        let state = state.lock().map_err(|_| "peer poisoned")?;
        assert_eq!(state.producers, [topic, topic]);
        assert_eq!(state.send_sequences.len(), 2);
        assert_eq!(
            state.send_sequences[0], state.send_sequences[1],
            "only the original SEND may be replayed"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn partial_exact_subscription_rolls_back_before_reporting_failure() -> TestResult {
    let topics = [
        "persistent://public/default/denied",
        "persistent://public/default/later",
    ];
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let fixture = PeerState {
        denied_topic: Some(topics[0]),
        hold_command: Some((
            Type::CloseConsumer,
            Arc::clone(&entered),
            Arc::clone(&release),
        )),
        ..Default::default()
    };
    with_peer(fixture, |address, state| async move {
        let client = Pulsar::builder(address, TokioExecutor).build().await?;
        let build = || {
            client
                .consumer()
                .with_topics(topics)
                .with_subscription("partial")
                .build_exact::<Vec<u8>>()
        };
        let pending = build();
        tokio::pin!(pending);
        tokio::select! {
            _ = entered.notified() => {},
            _ = &mut pending => return Err("build returned before rolling back its sibling".into()),
        }
        assert!(futures_util::poll!(pending.as_mut()).is_pending());
        release.notify_one();
        assert!(matches!(
            pending.await,
            Err(PulsarError::Connection(ConnectionError::PulsarError(
                Some(ServerError::AuthorizationError),
                _
            )))
        ));
        {
            let mut state = state.lock().map_err(|_| "peer poisoned")?;
            assert_eq!(state.accepted_consumers.len(), 1);
            assert_eq!(state.closed_consumers, state.accepted_consumers);
            state.denied_topic = None;
        }
        let mut consumer = build().await?;
        consumer.close().await?;
        let mut state = state.lock().map_err(|_| "peer poisoned")?;
        state.accepted_consumers.sort_unstable();
        state.closed_consumers.sort_unstable();
        assert_eq!(state.accepted_consumers.len(), 3);
        assert_eq!(state.closed_consumers, state.accepted_consumers);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn exact_multi_consumer_does_not_expand_across_refresh_ticks() -> TestResult {
    let fixture = PeerState {
        advertised_partitions: Some(2),
        ..Default::default()
    };
    with_peer(fixture, |address, state| async move {
        let client = Pulsar::builder(address, TokioExecutor).build().await?;
        let topics = [
            "persistent://public/default/frozen-a",
            "persistent://public/default/frozen-b",
        ];
        let mut consumer = client
            .consumer()
            .with_topics(topics)
            .with_subscription("frozen")
            .with_topic_refresh(Duration::from_millis(10))
            .build_exact::<Vec<u8>>()
            .await?;
        assert!(time::timeout(Duration::from_millis(80), consumer.next())
            .await
            .is_err());
        consumer.close().await?;
        let mut state = state.lock().map_err(|_| "peer poisoned")?;
        state.subscribed_topics.sort();
        assert_eq!(state.metadata_requests, 0);
        assert_eq!(state.subscribed_topics, topics);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn closing_during_service_not_ready_never_resubscribes_or_grants_flow() -> TestResult {
    let fixture = PeerState {
        interrupt_first_flow: true,
        ..Default::default()
    };
    with_peer(fixture, |address, state| async move {
        let client = Pulsar::builder(address, TokioExecutor)
            .with_operation_retry_options(OperationRetryOptions {
                max_retries: Some(3),
                retry_delay: Duration::from_millis(50),
                ..Default::default()
            })
            .build()
            .await?;
        let refused = Arc::clone(&state.lock().map_err(|_| "peer poisoned")?.lookup_refused);
        let topic = "persistent://public/default/retiring";
        let mut consumer = client
            .consumer()
            .with_topic(topic)
            .with_subscription("retire")
            .build_exact::<Vec<u8>>()
            .await?;
        refused.notified().await;
        consumer.close().await?;
        drop(consumer);
        state
            .lock()
            .map_err(|_| "peer poisoned")?
            .lookup_unavailable = false;
        time::sleep(Duration::from_millis(180)).await;
        client.lookup_topic(topic).await?;
        let state = state.lock().map_err(|_| "peer poisoned")?;
        assert_eq!(state.subscribed_topics, [topic]);
        assert_eq!(state.flow_requests, 1);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn topic_names_must_fit_before_opening_the_physical_producer() -> TestResult {
    with_peer(PeerState::default(), |address, state| async move {
        let client = Pulsar::builder(address, TokioExecutor).build().await?;
        let topic = "persistent://public/default/bounded-partition-3";
        // One logical route, one cache key and the two native producer topic strings.
        let limit = 4 * topic.len();
        for max_cached_topic_bytes in [limit - 1, limit] {
            let mut cache = ProducerCache::new(
                client.clone(),
                PulsarProducerConfig {
                    max_cached_topic_bytes,
                    ..Default::default()
                },
            )?;
            let result = cache
                .send(
                    Instant::now() + Duration::from_secs(2),
                    &CancellationToken::new(),
                    topic.into(),
                    message(vec![42]),
                    None,
                )
                .await;
            if max_cached_topic_bytes < limit {
                assert!(matches!(
                    result,
                    Err(DeliveryError::ConfigurationRejected(_))
                ));
                assert!(state
                    .lock()
                    .map_err(|_| "peer poisoned")?
                    .producers
                    .is_empty());
            } else {
                result?.await?;
            }
            cache.close().await?;
        }
        let state = state.lock().map_err(|_| "peer poisoned")?;
        assert_eq!(state.producers, [topic]);
        assert_eq!(state.send_requests, 1);
        Ok(())
    })
    .await
}
