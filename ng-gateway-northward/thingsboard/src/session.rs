//! ThingsBoard supervised session implementation.
//!
//! This module contains the per-attempt session lifecycle driven by the SDK supervisor:
//! - `init()`: define readiness (MQTT connack + subscriptions).
//! - `run()`: poll MQTT event loop and route incoming messages.

use super::{
    config::ThingsBoardPluginConfig,
    handle::{MqttPublish, OutboundDelivery, ThingsBoardHandle},
    topics::Topics,
};
use ng_gateway_sdk::{
    delivery::{DeliveryCompletion, DeliveryConfirmation, DeliveryError},
    error::{NorthwardError, NorthwardResult},
    mqtt::router::MessageRouter,
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use rumqttc::{ClientError, Event, EventLoop, Outgoing, Packet, Request, SubscribeFilter};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinSet};
use tracing::warn;
use uuid::Uuid;

/// ThingsBoard supervised session for a single attempt.
pub struct ThingsBoardSession {
    pub(crate) handle: Arc<ThingsBoardHandle>,
    pub(crate) config: Arc<ThingsBoardPluginConfig>,
    pub(crate) router: Arc<MessageRouter>,
    pub(crate) event_loop: Option<EventLoop>,
    pub(crate) app_id: i32,
    pub(crate) outbound: mpsc::Receiver<OutboundDelivery>,
}

#[async_trait::async_trait]
impl Session for ThingsBoardSession {
    type Handle = ThingsBoardHandle;
    type Error = NorthwardError;

    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }

    async fn init(&mut self, ctx: &SessionContext) -> Result<(), Self::Error> {
        // Wait until we observe ConnAck, then subscribe topics.
        let Some(mut ev) = self.event_loop.take() else {
            return Ok(());
        };

        loop {
            tokio::select! {
                _ = ctx.cancel.cancelled() => {
                    self.event_loop = Some(ev);
                    return Err(NorthwardError::NotConnected);
                }
                res = ev.poll() => {
                    let event = res.map_err(|e| NorthwardError::MqttError { reason: e.to_string() })?;
                    match event {
                        Event::Incoming(Packet::ConnAck(_)) => {
                            // Subscriptions define Ready.
                            subscribe_required_topics(&self.handle, &self.config).await?;
                            // Allow router to transition to "connected" state if it needs it.
                            let _ = self.router.handle_connected().await;
                            break;
                        }
                        _ => {
                            // Keep polling until ConnAck.
                        }
                    }
                }
            }
        }

        // Hand the event loop back to run().
        self.event_loop = Some(ev);
        Ok(())
    }

    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, Self::Error> {
        self.run_delivery_loop(ctx.cancel).await
    }
    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.event_loop = None;
        self.outbound.close();
        while let Ok(delivery) = self.outbound.try_recv() {
            delivery
                .completion
                .complete(Err(DeliveryError::Disconnected));
        }
        Ok(())
    }
}

impl ThingsBoardSession {
    async fn run_delivery_loop(
        &mut self,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> NorthwardResult<RunOutcome> {
        let mut events = self.event_loop.take().ok_or(NorthwardError::NotConnected)?;
        let mut queued: VecDeque<(Uuid, MqttPublish)> = VecDeque::new();
        let mut awaiting_packet_ids = VecDeque::new();
        let mut packet_ids: HashMap<u16, Uuid> = HashMap::new();
        let mut pending: HashMap<Uuid, PendingDelivery> = HashMap::new();
        let mut routes = JoinSet::new();
        let mut expiry = tokio::time::interval(Duration::from_millis(100));
        let capacity = self.config.communication.outbound_queue_capacity.max(10);
        let qos = self.config.communication.qos();
        let outcome = 'session: loop {
            // Keep one poll future alive across admission, expiry and router events:
            // rumqttc may otherwise lose a partially connected or flushed transport.
            let poll = events.poll();
            tokio::pin!(poll);
            loop {
                if let Some((id, message)) = queued.pop_front() {
                    if pending.contains_key(&id) {
                        match self.handle.client().try_publish(
                            message.topic,
                            qos,
                            message.retain,
                            message.payload,
                        ) {
                            Ok(()) => awaiting_packet_ids.push_back(id),
                            Err(ClientError::TryRequest(Request::Publish(message))) => {
                                queued.push_front((
                                    id,
                                    MqttPublish {
                                        topic: message.topic,
                                        payload: message.payload,
                                        retain: message.retain,
                                    },
                                ));
                            }
                            Err(error) => {
                                break 'session Err(NorthwardError::MqttError {
                                    reason: error.to_string(),
                                })
                            }
                        }
                    }
                }
                tokio::select! {
                    _ = cancellation.cancelled() => break 'session Ok(RunOutcome::Disconnected),
                    _ = expiry.tick() => {
                        let expired: Vec<_> = pending.iter().filter_map(|(id, delivery)| (Instant::now() >= delivery.deadline).then_some(*id)).collect();
                        let timed_out = !expired.is_empty();
                        for id in expired {
                            if let Some(delivery) = pending.remove(&id) { delivery.completion.complete(Err(DeliveryError::TimedOut)); }
                        }
                        if timed_out {
                            // A delivery future is not a native queue cancellation. End this
                            // attempt so its event loop and socket cannot later replay old data.
                            break 'session Ok(RunOutcome::ReconnectRequested(Arc::from("MQTT delivery deadline elapsed")));
                        }
                    }
                    Some(result) = routes.join_next(), if !routes.is_empty() => {
                        match result {
                            Ok(Ok(())) => {},
                            Ok(Err(error)) => warn!(app_id=self.app_id, %error, "ThingsBoard incoming message rejected"),
                            Err(error) => warn!(app_id=self.app_id, %error, "ThingsBoard incoming handler failed"),
                        }
                    }
                    delivery = self.outbound.recv(), if pending.len() < capacity => {
                        let Some(delivery) = delivery else { break 'session Ok(RunOutcome::Disconnected); };
                        if Instant::now() >= delivery.deadline { delivery.completion.complete(Err(DeliveryError::TimedOut)); continue; }
                        let id = delivery.delivery_id;
                        if pending.contains_key(&id) {
                            delivery.completion.complete(Err(DeliveryError::Permanent("duplicate delivery id".into())));
                            continue;
                        }
                        pending.insert(id, PendingDelivery { remaining: delivery.messages.len(), deadline: delivery.deadline, completion: delivery.completion });
                        queued.extend(delivery.messages.into_iter().map(|message| (id, message)));
                    }
                    event = &mut poll => {
                        let event = match event { Ok(event) => event, Err(error) => break 'session Err(NorthwardError::MqttError { reason: error.to_string() }) };
                        match event {
                            Event::Outgoing(Outgoing::Publish(packet_id)) => {
                                if let std::collections::hash_map::Entry::Vacant(entry) = packet_ids.entry(packet_id) {
                                    let Some(id) = awaiting_packet_ids.pop_front() else { break 'session Err(NorthwardError::RuntimeError { reason: "unowned MQTT publish packet".into() }); };
                                    entry.insert(id);
                                }
                            }
                            Event::Incoming(Packet::PubAck(ack)) if qos == rumqttc::QoS::AtLeastOnce => finish_packet(ack.pkid, &mut packet_ids, &mut pending),
                            Event::Incoming(Packet::PubComp(ack)) if qos == rumqttc::QoS::ExactlyOnce => finish_packet(ack.pkid, &mut packet_ids, &mut pending),
                            Event::Incoming(Packet::Publish(message)) => {
                                if routes.len() >= capacity {
                                    break 'session Err(NorthwardError::QueueFull);
                                }
                                let router = Arc::clone(&self.router);
                                routes.spawn(async move { router.route_message(&message.topic, &message.payload).await });
                            }
                            _ => {}
                        }
                        break;
                    }
                }
            }
        };
        routes.abort_all();
        while routes.join_next().await.is_some() {}
        for (_, delivery) in pending {
            delivery
                .completion
                .complete(Err(DeliveryError::Disconnected));
        }
        outcome
    }
}

struct PendingDelivery {
    remaining: usize,
    deadline: Instant,
    completion: DeliveryCompletion,
}

fn finish_packet(
    packet_id: u16,
    packet_ids: &mut HashMap<u16, Uuid>,
    pending: &mut HashMap<Uuid, PendingDelivery>,
) {
    let Some(id) = packet_ids.remove(&packet_id) else {
        return;
    };
    let Some(delivery) = pending.get_mut(&id) else {
        return;
    };
    delivery.remaining = delivery.remaining.saturating_sub(1);
    if delivery.remaining == 0 {
        if let Some(delivery) = pending.remove(&id) {
            delivery
                .completion
                .complete(Ok(DeliveryConfirmation::BrokerAcknowledged));
        }
    }
}

async fn subscribe_required_topics(
    handle: &ThingsBoardHandle,
    config: &ThingsBoardPluginConfig,
) -> NorthwardResult<()> {
    let qos = config.communication.qos();
    let topics = vec![
        // Sub-device shared attributes changed (Gateway API)
        Topics::gateway_attributes(),
        // Gateway device attributes changed (Device API) - observability only
        Topics::device_attributes(),
        Topics::device_rpc_request_sub(),
        Topics::gateway_rpc(),
    ];

    handle
        .client()
        .subscribe_many(topics.into_iter().map(|t| SubscribeFilter::new(t, qos)))
        .await
        .map_err(|e| NorthwardError::MqttError {
            reason: e.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::ThingsBoardSession;
    use crate::{
        config::{CommunicationConfig, ConnectionConfig, ThingsBoardPluginConfig},
        handle::ThingsBoardHandle,
    };
    use chrono::Utc;
    use ng_gateway_sdk::{
        delivery::{DeliveryConfirmation, DeliveryError, DeliveryRequest},
        mqtt::router::MessageRouter,
        northward::{model::TelemetryData, supervised::NorthwardHandle, NorthwardData},
        sample::PointSample,
        supervision::protocol::RunOutcome,
        value::NGValue,
    };
    use rumqttc::{AsyncClient, MqttOptions};
    use std::{
        error::Error,
        sync::Arc,
        time::{Duration, Instant},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::{mpsc, oneshot, Notify},
        time::timeout,
    };
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

    async fn read_packet(stream: &mut TcpStream) -> TestResult<(u8, Vec<u8>)> {
        let kind = stream.read_u8().await?;
        let mut length = 0usize;
        let mut multiplier = 1usize;
        for _ in 0..4 {
            let byte = stream.read_u8().await?;
            length += usize::from(byte & 0x7f) * multiplier;
            if byte & 0x80 == 0 {
                if length > 16384 {
                    return Err("test packet exceeds bound".into());
                }
                let mut payload = vec![0; length];
                stream.read_exact(&mut payload).await?;
                return Ok((kind, payload));
            }
            multiplier *= 128;
        }
        Err("invalid MQTT remaining length".into())
    }

    #[tokio::test]
    async fn mqtt_waits_for_every_puback_while_incoming_handler_is_blocked() -> TestResult {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (connect_seen_tx, connect_seen_rx) = oneshot::channel();
            let (release_connack_tx, release_connack_rx) = oneshot::channel();
            let (seen_tx, seen_rx) = oneshot::channel();
            let (first_ack_tx, first_ack_rx) = oneshot::channel();
            let (second_ack_tx, second_ack_rx) = oneshot::channel();
            let (finished_tx, finished_rx) = oneshot::channel();
            let broker = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await?;
                let (kind, _) = read_packet(&mut stream).await?;
                assert_eq!(kind >> 4, 1);
                let _ = connect_seen_tx.send(());
                release_connack_rx.await?;
                stream.write_all(&[0x20, 2, 0, 0]).await?;
                let mut ids = Vec::new();
                for _ in 0..2 {
                    let (kind, body) = read_packet(&mut stream).await?;
                    assert_eq!(kind >> 4, 3);
                    assert_eq!((kind >> 1) & 3, 1);
                    let topic_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
                    let offset = 2 + topic_len;
                    ids.push(u16::from_be_bytes([body[offset], body[offset + 1]]));
                }
                // This native inbound packet enters a deliberately blocked router task.
                stream
                    .write_all(&[
                        0x30, 10, 0, 7, b'b', b'l', b'o', b'c', b'k', b'e', b'd', b'x',
                    ])
                    .await?;
                let _ = seen_tx.send(());
                first_ack_rx.await?;
                stream
                    .write_all(&[0x40, 2, (ids[0] >> 8) as u8, ids[0] as u8])
                    .await?;
                second_ack_rx.await?;
                stream
                    .write_all(&[0x40, 2, (ids[1] >> 8) as u8, ids[1] as u8])
                    .await?;
                let _ = finished_rx.await;
                TestResult::Ok(())
            });
            let router = Arc::new(MessageRouter::new());
            let entered = Arc::new(Notify::new());
            let blocked = CancellationToken::new();
            let route_entered = Arc::clone(&entered);
            let route_blocked = blocked.clone();
            router
                .register(
                    "blocked",
                    Arc::new(move |_, _| {
                        let entered = Arc::clone(&route_entered);
                        let blocked = route_blocked.clone();
                        Box::pin(async move {
                            entered.notify_one();
                            blocked.cancelled().await;
                            Ok(())
                        })
                    }),
                )
                .await;
            let first =
                PointSample::observed(1, Arc::from("first"), NGValue::Boolean(true), Utc::now());
            let second =
                PointSample::observed(2, Arc::from("second"), NGValue::Boolean(false), Utc::now());
            let max_chunk = serde_json::to_vec(&first)?.len() + 100;
            let config = Arc::new(ThingsBoardPluginConfig {
                connection: ConnectionConfig::None {
                    host: "127.0.0.1".into(),
                    port: address.port(),
                    client_id: Some("receipt-test".into()),
                },
                communication: CommunicationConfig {
                    qos: 1,
                    max_payload_bytes: max_chunk,
                    outbound_queue_capacity: 10,
                    ..CommunicationConfig::default()
                },
            });
            let (client, events) = AsyncClient::new(
                MqttOptions::new("receipt-test", "127.0.0.1", address.port()),
                10,
            );
            let (outbound_tx, outbound) = mpsc::channel(10);
            let submission_probe = outbound_tx.clone();
            let handle = Arc::new(ThingsBoardHandle::new(
                Arc::clone(&config),
                client,
                outbound_tx,
            ));
            let cancel = CancellationToken::new();
            let mut session = ThingsBoardSession {
                handle: Arc::clone(&handle),
                config,
                router,
                event_loop: Some(events),
                app_id: 1,
                outbound,
            };
            let runner = tokio::spawn({ let cancel = cancel.clone(); async move { session.run_delivery_loop(cancel).await } });
            connect_seen_rx.await?;
            let ticket = handle
                .submit_delivery(DeliveryRequest {
                    delivery_id: Uuid::new_v4(),
                    data: Arc::new(NorthwardData::Telemetry(TelemetryData::new(
                        1,
                        "device",
                        vec![first, second],
                    ))),
                    deadline: Instant::now() + Duration::from_secs(4),
                    max_payload_bytes: 8192,
                })
                .await?;
            let mut completion = Box::pin(ticket.wait());
            // Force admission to interrupt a pending transport handshake. The
            // poll future must remain pinned rather than being cancelled.
            while submission_probe.capacity() != 10 { tokio::task::yield_now().await; }
            let _ = release_connack_tx.send(());
            if let Err(error) = seen_rx.await {
                cancel.cancel();
                let session_result = runner.await;
                let peer_result = broker.await;
                return Err(format!("peer did not receive complete batch: {error}; session={session_result:?}; peer={peer_result:?}").into());
            }
            entered.notified().await;
            assert!(timeout(Duration::from_millis(20), &mut completion)
                .await
                .is_err());
            let _ = first_ack_tx.send(());
            assert!(timeout(Duration::from_millis(20), &mut completion)
                .await
                .is_err());
            let _ = second_ack_tx.send(());
            let receipt = completion.await?;
            assert_eq!(
                receipt.confirmation,
                DeliveryConfirmation::BrokerAcknowledged
            );
            assert!(!blocked.is_cancelled());
            cancel.cancel();
            blocked.cancel();
            runner.await??;
            let _ = finished_tx.send(());
            broker.await??;
            TestResult::Ok(())
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn mqtt_deadline_destroys_the_attempt_socket_and_pending_native_queue() -> TestResult {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let broker = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await?;
                assert_eq!(read_packet(&mut stream).await?.0 >> 4, 1);
                stream.write_all(&[0x20, 2, 0, 0]).await?;
                assert_eq!(read_packet(&mut stream).await?.0 >> 4, 3);
                // Deliberately withhold PUBACK. The attempt must close the TCP
                // stream instead of retaining this packet for a later reconnect.
                assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                TestResult::Ok(())
            });
            let config = Arc::new(ThingsBoardPluginConfig {
                connection: ConnectionConfig::None {
                    host: "127.0.0.1".into(),
                    port: address.port(),
                    client_id: Some("deadline-test".into()),
                },
                communication: CommunicationConfig {
                    qos: 1,
                    outbound_queue_capacity: 10,
                    ..CommunicationConfig::default()
                },
            });
            let (client, events) = AsyncClient::new(
                MqttOptions::new("deadline-test", "127.0.0.1", address.port()),
                10,
            );
            let (outbound_tx, outbound) = mpsc::channel(10);
            let handle = Arc::new(ThingsBoardHandle::new(
                Arc::clone(&config),
                client,
                outbound_tx,
            ));
            let mut session = ThingsBoardSession {
                handle: Arc::clone(&handle),
                config,
                router: Arc::new(MessageRouter::new()),
                event_loop: Some(events),
                app_id: 1,
                outbound,
            };
            let runner =
                tokio::spawn(
                    async move { session.run_delivery_loop(CancellationToken::new()).await },
                );
            let ticket = handle
                .submit_delivery(DeliveryRequest {
                    delivery_id: Uuid::new_v4(),
                    data: Arc::new(NorthwardData::Telemetry(TelemetryData::new(
                        1,
                        "device",
                        vec![PointSample::observed(
                            1,
                            Arc::from("value"),
                            NGValue::Boolean(true),
                            Utc::now(),
                        )],
                    ))),
                    deadline: Instant::now() + Duration::from_millis(300),
                    max_payload_bytes: 8192,
                })
                .await?;
            assert!(matches!(ticket.wait().await, Err(DeliveryError::TimedOut)));
            assert!(matches!(runner.await??, RunOutcome::ReconnectRequested(_)));
            broker.await??;
            assert!(handle
                .client()
                .try_publish(
                    "old-attempt",
                    rumqttc::QoS::AtLeastOnce,
                    false,
                    b"old".as_slice()
                )
                .is_err());
            TestResult::Ok(())
        })
        .await??;
        Ok(())
    }
}
