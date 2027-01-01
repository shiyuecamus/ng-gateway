//! ThingsBoard attempt ownership and native tracked MQTT confirmation.

use super::{
    config::{PublishLimits, ThingsBoardPluginConfig},
    handle::{DeliveryLane, MqttPublish, OutboundDelivery, ThingsBoardHandle},
    identity::ActiveIdentity,
    inbox::Inbox,
    io_capacity::IoCapacity,
    mqtt::{poll_error, MAX_READY_PUBLISHES},
    protocol_store::live::{checkpoint_error, LiveStore},
    topics::Topics,
};
use bytes::Bytes;
use futures::{stream::FuturesUnordered, FutureExt, StreamExt};
use mpsc::Receiver;
use ng_gateway_sdk::{
    allocation::BackingOwner,
    delivery::{output::Output, DeliveryCompletion, DeliveryConfirmation, DeliveryError},
    error::{NorthwardError, NorthwardResult},
    mqtt::router::{MessageContext, MessageRouter},
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use tokio_util::sync::CancellationToken;

use rumqttc::{
    AckMode, AsyncClient, ClientError, Event, EventLoop, Outgoing, Packet, Publish, PublishOptions,
    PublishResult, QoS, Request, SubscribeFilter, SubscribeReasonCode,
};
use std::{
    collections::{HashMap, VecDeque},
    fmt::Display,
    future,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, OwnedSemaphorePermit},
    time::{self, MissedTickBehavior},
};
use tracing::warn;
use uuid::Uuid;

/// Sole native client and event-loop owner for one supervised attempt.
pub struct ThingsBoardSession {
    pub(crate) handle: Arc<ThingsBoardHandle>,
    pub(crate) config: Arc<ThingsBoardPluginConfig>,
    pub(crate) router: Arc<MessageRouter>,
    pub(crate) client: Option<AsyncClient>,
    pub(crate) event_loop: Option<EventLoop>,
    pub(crate) app_id: i32,
    pub(crate) outbound: Receiver<OutboundDelivery>,
    /// Already admitted ingress received before tracked subscriptions report Ready.
    pub(crate) pre_ready: VecDeque<BackingOwner<Publish, MessageContext>>,
    /// Keep source/copy capacity and exclusive native identity through root retirement.
    pub(crate) identity: Option<ActiveIdentity>,
    /// Last field: native roots and queued payloads retire before framed work capacity.
    pub(crate) io_capacity: Option<IoCapacity>,
}

#[async_trait::async_trait]
impl Session for ThingsBoardSession {
    type Handle = ThingsBoardHandle;
    type Error = NorthwardError;

    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }

    async fn init(&mut self, ctx: &SessionContext) -> NorthwardResult<()> {
        self.initialize(&ctx.cancel).await
    }

    async fn run(&mut self, ctx: SessionContext) -> NorthwardResult<RunOutcome> {
        self.run_delivery_loop(ctx.cancel).await
    }

    async fn shutdown(&mut self) -> NorthwardResult<()> {
        self.handle.close_admission();
        self.outbound.close();
        self.client = None;
        self.event_loop = None;
        if let Some(identity) = &self.identity {
            identity
                .preparation
                .drain()
                .await
                .map_err(checkpoint_error)?;
            identity.protocol.retire().map_err(checkpoint_error)?;
        }
        self.identity = None;
        self.pre_ready.clear();
        while let Ok(delivery) = self.outbound.try_recv() {
            delivery
                .completion
                .complete(Err(DeliveryError::Disconnected));
        }
        self.io_capacity = None;
        Ok(())
    }
}

impl ThingsBoardSession {
    /// Establish the native connection and tracked subscriptions before reporting Ready.
    async fn initialize(&mut self, cancellation: &CancellationToken) -> NorthwardResult<()> {
        self.admit_io()?;
        let persistent = !self.config.communication.clean_session;
        let protocol = self
            .identity
            .as_ref()
            .map(|identity| Arc::clone(&identity.protocol));
        let client = self.client.as_ref().ok_or(NorthwardError::NotConnected)?;
        let events = self
            .event_loop
            .as_mut()
            .ok_or(NorthwardError::NotConnected)?;
        let pre_ready = &mut self.pre_ready;
        let io_capacity = self
            .io_capacity
            .as_ref()
            .ok_or(NorthwardError::NotConnected)?;
        let capacity = self.config.communication.outbound_queue_capacity;
        loop {
            tokio::select! {
                _ = cancellation.cancelled() => return Err(NorthwardError::NotConnected),
                _ = async {match &protocol {Some(store) if persistent=>store.expired().await,_=>future::pending().await}} => return Err(NorthwardError::ConfigurationError {message:"original MQTT checkpoint deadline elapsed; explicit clean-session reset required".into()}),
                event = events.poll() => {
                    match event.map_err(poll_error)? {
                        Event::Incoming(Packet::ConnAck(ack)) => {
                            if ack.session_present {
                                if let Some(store)=&protocol {
                                    if !store.can_resume().map_err(checkpoint_error)? {
                                        return Err(NorthwardError::ConfigurationError {message:"broker resumed MQTT state without a valid local checkpoint; explicit clean-session reset required".into()});
                                    }
                                }
                            }
                            break;
                        },
                        Event::Incoming(Packet::Publish(message)) => {
                            if pre_ready.len() >= capacity { return Err(NorthwardError::QueueFull); }
                            pre_ready.push_back(io_capacity.receive(&self.handle.allocation_budget, message)?);
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some(store) = &protocol {
            while store.subscription_pending().map_err(checkpoint_error)? {
                tokio::select! {
                    _=cancellation.cancelled()=>return Err(NorthwardError::NotConnected),
                    _=store.expired()=>return Err(NorthwardError::ConfigurationError {message:"original MQTT checkpoint deadline elapsed; explicit clean-session reset required".into()}),
                    event=events.poll()=>{
                        if let Event::Incoming(Packet::Publish(message))=event.map_err(poll_error)? {
                            if pre_ready.len()>=capacity {return Err(NorthwardError::QueueFull);}
                            pre_ready.push_back(io_capacity.receive(&self.handle.allocation_budget,message)?);
                        }
                    }
                }
            }
        }
        let qos = self.config.communication.qos();
        let mut filters = vec![
            SubscribeFilter::new(Topics::gateway_attributes(), qos),
            SubscribeFilter::new(Topics::device_attributes(), qos),
            SubscribeFilter::new(Topics::device_rpc_request_sub(), qos),
        ];
        if persistent {
            filters.push(SubscribeFilter::new(
                Topics::GATEWAY_RPC.to_owned(),
                QoS::AtLeastOnce,
            ));
        }
        let expected = filters.len();
        let notice = client
            .try_subscribe_many_tracked(filters)
            .map_err(mqtt_error)?;
        let subscribed = notice.wait_async();
        tokio::pin!(subscribed);
        loop {
            let poll = events.poll();
            tokio::pin!(poll);
            tokio::select! {
                _ = cancellation.cancelled() => return Err(NorthwardError::NotConnected),
                _ = async {match &protocol {Some(store) if persistent=>store.expired().await,_=>future::pending().await}} => return Err(NorthwardError::ConfigurationError {message:"original MQTT checkpoint deadline elapsed; explicit clean-session reset required".into()}),
                result = &mut subscribed => {
                    let grants=result.map_err(mqtt_error)?.return_codes;
                    if grants.len()!=expected || grants.iter().any(|grant| !matches!(grant,SubscribeReasonCode::Success(_))) ||
                        (persistent && !matches!(grants.last(),Some(SubscribeReasonCode::Success(QoS::AtLeastOnce)))) {
                        return Err(NorthwardError::ConfigurationError{message:"broker did not grant all subscriptions and reliable control QoS 1".into()});
                    }
                    break;
                },
                event = &mut poll => {
                    if let Event::Incoming(Packet::Publish(message)) = event.map_err(poll_error)? {
                        if pre_ready.len() >= capacity { return Err(NorthwardError::QueueFull); }
                        pre_ready.push_back(io_capacity.receive(&self.handle.allocation_budget, message)?);
                    }
                }
            }
        }
        self.router.handle_connected().await
    }

    /// Reserve the actual native framed work before the first poll can create a socket.
    fn admit_io(&mut self) -> NorthwardResult<()> {
        if self.io_capacity.is_none() {
            let events = self
                .event_loop
                .as_mut()
                .ok_or(NorthwardError::NotConnected)?;
            if events.mqtt_options.ack_mode() != AckMode::Manual {
                return Err(NorthwardError::ConfigurationError {
                    message: "ThingsBoard requires manual incoming acknowledgements".into(),
                });
            }
            self.io_capacity = Some(IoCapacity::admit(
                &self.handle.allocation_budget,
                &self.config.communication,
                &mut events.mqtt_options,
            )?);
        }
        Ok(())
    }

    async fn run_delivery_loop(
        &mut self,
        cancellation: CancellationToken,
    ) -> NorthwardResult<RunOutcome> {
        self.admit_io()?;
        let protocol = self
            .identity
            .as_ref()
            .map(|identity| Arc::clone(&identity.protocol));
        let preparation = self
            .identity
            .as_ref()
            .map(|identity| Arc::clone(&identity.preparation));
        let client = self.client.take().ok_or(NorthwardError::NotConnected)?;
        let mut events = self.event_loop.take().ok_or(NorthwardError::NotConnected)?;
        let limits = PublishLimits::try_from(&self.config.communication)?;
        let mut lanes = [
            PublishLane::new(limits.data_inflight),
            PublishLane::new(limits.reply_inflight),
        ];
        let mut pending: HashMap<Uuid, PendingDelivery> = HashMap::new();
        // Native notices borrow no work outside this attempt's already admitted lanes.
        let mut receipts = FuturesUnordered::new();
        let mut inbox = Inbox::new(&events.mqtt_options, &self.config.communication);
        let mut startup_error = None;
        while let Some(message) = self.pre_ready.pop_front() {
            if let Err(error) = inbox.receive(&client, &self.router, message) {
                startup_error = Some(error);
                break;
            }
        }
        let mut expiry = time::interval(Duration::from_millis(100));
        expiry.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let qos = self.config.communication.qos();
        let outcome = 'session: loop {
            if let Some(error) = startup_error.take() {
                break 'session Err(error);
            }
            // Preserve a partly connected/flushed poll across admission and notice events.
            let poll = events.poll();
            tokio::pin!(poll);
            loop {
                if let Err(error) = inbox.flush(&client) {
                    break 'session Err(error);
                }
                // Replies have their own native notice reserve and precede ordinary packets.
                for lane in [DeliveryLane::Reply, DeliveryLane::Data] {
                    let publishing = &mut lanes[lane.index()];
                    let restored = match &protocol {
                        Some(store) => match store.restored_count(lane == DeliveryLane::Reply) {
                            Ok(count) => count,
                            Err(error) => break 'session Err(checkpoint_error(error)),
                        },
                        None => 0,
                    };
                    for _ in 0..MAX_READY_PUBLISHES {
                        if publishing.inflight.saturating_add(restored) >= publishing.limit {
                            break;
                        }
                        let Some((id, index, message)) = publishing.queued.pop_front() else {
                            break;
                        };
                        // The application deadline gates the handoff, never a confirmed result.
                        let Some(owner) = pending.get_mut(&id) else {
                            break 'session Err(NorthwardError::RuntimeError {
                                reason: "orphan MQTT publish".into(),
                            });
                        };
                        if cancellation.is_cancelled() {
                            break 'session Ok(RunOutcome::Disconnected);
                        }
                        if Instant::now() >= owner.deadline {
                            break 'session Ok(RunOutcome::ReconnectRequested(Arc::from(
                                "MQTT send deadline elapsed",
                            )));
                        }
                        let MqttPublish {
                            topic,
                            payload,
                            retain,
                        } = message;
                        match client.try_publish_tracked(
                            topic.as_str(),
                            payload,
                            PublishOptions::new(qos).retain(retain),
                        ) {
                            Ok(notice) => {
                                owner.handed_off = true;
                                publishing.inflight += 1;
                                receipts.push(async move {
                                    (id, index, lane, notice.wait_async().await)
                                });
                            }
                            Err(ClientError::RequestChannelFull(request)) => {
                                let Request::Publish(message) = *request else {
                                    break 'session Err(NorthwardError::RuntimeError {
                                        reason: "unexpected MQTT queue refusal".into(),
                                    });
                                };
                                publishing.queued.push_front((
                                    id,
                                    index,
                                    MqttPublish {
                                        topic,
                                        payload: message.payload,
                                        retain: message.retain,
                                    },
                                ));
                                // Let the original event loop drain capacity before retrying this packet.
                                break;
                            }
                            Err(error) => break 'session Err(mqtt_error(error)),
                        }
                    }
                }
                tokio::select! {
                    _ = cancellation.cancelled() => break 'session Ok(RunOutcome::Disconnected),
                    _ = async {match &protocol {Some(store)=>store.expired().await,None=>future::pending().await}} => break 'session Ok(RunOutcome::ReconnectRequested(Arc::from("MQTT delivery deadline elapsed"))),
                    _ = expiry.tick() => {
                        if pending.values().any(|delivery| Instant::now() >= delivery.deadline) {
                            break 'session Ok(RunOutcome::ReconnectRequested(Arc::from("MQTT delivery deadline elapsed")));
                        }
                    }
                    result=inbox.completed()=>{
                        if let Err(error)=result {
                            warn!(app_id=self.app_id,%error,"MQTT ingress not confirmed. Retiring this connection without an ACK");
                            break 'session Err(error);
                        }
                    }
                    Some(first) = receipts.next(), if !receipts.is_empty() => {
                        let mut notice = first;
                        loop {
                            let (id,index,lane,result) = notice;
                            lanes[lane.index()].inflight -= 1;
                            let result = match result {
                                Ok(result) => result,
                                Err(error) => break 'session Err(mqtt_error(error)),
                            };
                            if let Err(error)=PendingDelivery::accept(&mut pending,id,index,result,qos,protocol.as_deref()){
                                break 'session Err(error);
                            }
                            // Drain all observations already reported by this native poll.
                            let Some(ready) = receipts.next().now_or_never().flatten() else {
                                break;
                            };
                            notice = ready;
                        }
                    }
                    delivery = self.outbound.recv() => {
                        let Some(delivery) = delivery else { break 'session Ok(RunOutcome::Disconnected); };
                        if Instant::now() >= delivery.deadline { delivery.completion.complete(Err(DeliveryError::TimedOut)); continue; }
                        let id = delivery.delivery_id;
                        if pending.contains_key(&id) { delivery.completion.complete(Err(DeliveryError::ConfigurationRejected("duplicate delivery id".into()))); continue; }
                        if let Some(store)=&protocol {if let Err(error)=store.accepted(id,delivery.deadline) {delivery.completion.complete(Err(DeliveryError::Disconnected));break 'session Err(checkpoint_error(error));}}
                        let lane = delivery.lane;
                        let slot = delivery.slot;
                        pending.insert(id, PendingDelivery { handed_off:false, remaining: delivery.messages.len(), deadline: delivery.deadline, completion: delivery.completion, _slot: Arc::clone(&slot) });
                        lanes[lane.index()].queued.extend(delivery.messages.into_iter().enumerate().map(|(index,mut message)| {
                            message.payload = Bytes::from_owner(BackingOwner::new(message.payload, Arc::clone(&slot)));
                            (id,index as u32,message)
                        }));
                    }
                    event = &mut poll => {
                        match event.map_err(poll_error) {
                            Err(error) => break 'session Err(error),
                            Ok(Event::Incoming(Packet::Publish(message))) => {
                                if message.payload.len().checked_add(message.topic.len()).is_none_or(|length| length > self.config.communication.max_incoming_packet_bytes) {
                                    break 'session Err(NorthwardError::InvalidMessageFormat {reason:"incoming MQTT publish exceeds configured Remaining Length limit".into()});
                                }
                                let Some(io_capacity) = self.io_capacity.as_ref() else { break 'session Err(NorthwardError::NotConnected); };
                                let message = match io_capacity.receive(&self.handle.allocation_budget, message) {Ok(message)=>message, Err(error)=>break 'session Err(error)};
                                if let Err(error)=inbox.receive(&client,&self.router,message){ break 'session Err(error); }
                            }
                            Ok(Event::Outgoing(Outgoing::PubAck(pkid)|Outgoing::PubRec(pkid)))=>inbox.acknowledged(pkid),
                            _ => {}
                        }
                        break;
                    }
                }
            }
        };
        // A dropped waiter never cancels native work. Retire both roots and
        // unsent host packets before publishing any failed completion.
        self.handle.close_admission();
        self.outbound.close();
        drop(lanes);
        drop(client);
        drop(events);
        // The native sender is now retired. A concurrent cancellation or timeout
        // must not discard notices which already reached a terminal boundary.
        let mut final_error = None;
        while let Some(Some((id, index, _, notice))) = receipts.next().now_or_never() {
            if let Ok(result) = notice {
                if let Err(error) = PendingDelivery::accept(
                    &mut pending,
                    id,
                    index,
                    result,
                    qos,
                    protocol.as_deref(),
                ) {
                    final_error.get_or_insert(error);
                }
            }
        }
        drop(receipts);
        // Only waiters retire here. Any accepted host operation keeps its
        // original journal owner and the broker retains unconfirmed packets.
        drop(inbox);
        self.pre_ready.clear();
        let prepared_retired = match &preparation {
            Some(preparation) => preparation.drain().await,
            None => Ok(()),
        };
        let retired = protocol.as_ref().map(|store| store.retire()).transpose();
        self.identity = None;
        self.io_capacity = None;
        for (_, delivery) in pending {
            let error = if delivery.handed_off {
                // A single accepted packet is enough to make a whole-batch retry unsafe.
                DeliveryError::OutcomeUnknown
            } else if Instant::now() >= delivery.deadline {
                DeliveryError::TimedOut
            } else {
                DeliveryError::Disconnected
            };
            delivery.completion.complete(Err(error));
        }
        while let Ok(delivery) = self.outbound.try_recv() {
            delivery
                .completion
                .complete(Err(DeliveryError::Disconnected));
        }
        prepared_retired.map_err(checkpoint_error)?;
        retired.map_err(checkpoint_error)?;
        if let Some(error) = final_error {
            return Err(error);
        }
        outcome
    }
}

/// One host attempt stays pending until every native notice reaches its terminal boundary.
struct PendingDelivery {
    handed_off: bool,
    remaining: usize,
    deadline: Instant,
    completion: DeliveryCompletion,
    /// Logical slot remains held through confirmation as well as all native payload aliases.
    _slot: Arc<OwnedSemaphorePermit>,
}

impl PendingDelivery {
    /// The actual tracked result has priority over the local observation time.
    fn accept(
        pending: &mut HashMap<Uuid, Self>,
        id: Uuid,
        index: u32,
        result: PublishResult,
        qos: QoS,
        store: Option<&LiveStore>,
    ) -> NorthwardResult<()> {
        let invalid = || NorthwardError::RuntimeError {
            reason: "uncorrelated MQTT completion".into(),
        };
        let delivery = pending.get_mut(&id).ok_or_else(invalid)?;
        if !delivery.handed_off || result.qos() != qos {
            return Err(invalid());
        }
        let (confirmation, level, packet_id) = match result {
            PublishResult::Qos0Flushed => (DeliveryConfirmation::TransportFlushed, 0, None),
            PublishResult::Qos1(packet) => (
                DeliveryConfirmation::BrokerAcknowledged,
                1,
                Some(packet.pkid),
            ),
            PublishResult::Qos2Completed(packet) => (
                DeliveryConfirmation::BrokerAcknowledged,
                2,
                Some(packet.pkid),
            ),
        };
        if let Some(log) = &delivery.completion.observer {
            log.retain(Output::Mqtt {
                index,
                packet_id,
                qos: level,
            });
        }
        delivery.remaining = delivery.remaining.checked_sub(1).ok_or_else(invalid)?;
        if delivery.remaining == 0 {
            let delivery = pending.remove(&id).ok_or_else(invalid)?;
            let persisted = store.map(|store| store.confirmed(id)).transpose();
            delivery.completion.complete(Ok(confirmation));
            persisted.map_err(checkpoint_error)?;
        }
        Ok(())
    }
}

/// One attempt-local native queue and its explicit outstanding notice count.
struct PublishLane {
    /// Only admitted host deliveries can enqueue packets here.
    queued: VecDeque<(Uuid, u32, MqttPublish)>,
    /// Number of actually accepted native notices not yet joined.
    inflight: usize,
    /// Hard native lane bound, independent of host admission backlog.
    limit: usize,
}

impl PublishLane {
    /// Create an empty lane bound to its validated native window.
    fn new(limit: usize) -> Self {
        Self {
            queued: VecDeque::new(),
            inflight: 0,
            limit,
        }
    }
}

/// Preserve the native error family at the plugin boundary.
fn mqtt_error(error: impl Display) -> NorthwardError {
    NorthwardError::MqttError {
        reason: error.to_string(),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ingress_receipt.rs"]
mod ingress_receipt;

#[cfg(test)]
mod tests {
    use super::{PendingDelivery, ThingsBoardSession};
    use crate::{
        config::{CommunicationConfig, ConnectionConfig, PublishLimits, ThingsBoardPluginConfig},
        handle::{DeliveryLane, MqttPublish, OutboundDelivery, ThingsBoardHandle},
        identity::{tests::MemoryStore, ClientIdentities},
        mqtt,
        provision::ProvisionCredentials,
    };
    use bytes::Bytes;
    use chrono::{DateTime, Utc};
    use ng_gateway_models::{sample::PointSample, value::NGValue};
    use ng_gateway_sdk::{
        admission::ByteBudget,
        delivery::{
            DeliveryConfirmation, DeliveryError, DeliveryFencing, DeliveryRequest, DeliveryTicket,
        },
        error::NorthwardError,
        mqtt::router::MessageRouter,
        northward::{
            extension::ExtensionStore,
            model::{ClientRpcResponse, TelemetryData},
            supervised::NorthwardHandle,
            types::TargetType,
            NorthwardData,
        },
        supervision::protocol::{RunOutcome, Session},
    };
    use rumqttc::{AckMode, AsyncClient, Event, MqttOptions, Packet, PublishOptions, QoS};
    use serde_json::Value;
    use std::{
        collections::{HashMap, VecDeque},
        error::Error,
        str,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        },
        time::{Duration, Instant},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::{mpsc, oneshot, Notify, Semaphore},
        task,
        time::{self as tokio_time, timeout},
    };
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    pub(super) type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

    pub(super) fn manual_options(client: &str, address: (&str, u16)) -> MqttOptions {
        let mut options = MqttOptions::new(client, address);
        options.set_ack_mode(AckMode::Manual);
        options
    }

    pub(super) async fn read_packet(stream: &mut TcpStream) -> TestResult<(u8, Vec<u8>)> {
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
            let ts = 1_700_000_000_000;
            let time = DateTime::from_timestamp_millis(ts).ok_or("test clock")?;
            let first =
                PointSample::observed(1, Arc::from("first"), NGValue::Boolean(false), time);
            let second =
                PointSample::observed(2, Arc::from("other"), NGValue::Boolean(true), time);
            let expected = [
                serde_json::json!({"device": [{"ts": ts, "values": {"first": &first}}]}),
                serde_json::json!({"device": [{"ts": ts, "values": {"other": &second}}]}),
            ];
            let max_chunk = serde_json::to_vec(&expected[0])?.len();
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
                for (index, expected) in expected.into_iter().enumerate() {
                    let (kind, body) = read_packet(&mut stream).await?;
                    assert_eq!(kind >> 4, 3);
                    assert_eq!((kind >> 1) & 3, 1);
                    let topic_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
                    let offset = 2 + topic_len;
                    assert_eq!(&body[2..offset], b"v1/gateway/telemetry");
                    let payload = &body[offset + 2..];
                    assert_eq!(payload.len(), max_chunk - index);
                    assert_eq!(serde_json::from_slice::<Value>(payload)?, expected);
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
            let router = Arc::new(MessageRouter::default());
            let entered = Arc::new(Notify::new());
            let blocked = CancellationToken::new();
            let route_entered = Arc::clone(&entered);
            let route_blocked = blocked.clone();
            router
                .register(
                    "blocked",
                    Arc::new(move |_, _, _| {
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
            let (client, events) = AsyncClient::builder(manual_options("receipt-test", ("127.0.0.1", address.port()))).capacity(10).try_build()?;
            let (outbound_tx, outbound) = mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
            let submission_probe = outbound_tx.clone();
            let handle = Arc::new(ThingsBoardHandle::new(
                Arc::clone(&config),
                ByteBudget::try_new(64 * 1024 * 1024)?,
                outbound_tx,
            )?);
            let cancel = CancellationToken::new();
            let mut session = ThingsBoardSession {
                handle: Arc::clone(&handle),
                config,
                router,
                client: Some(client),
                event_loop: Some(events),
                app_id: 1,
                pre_ready: Default::default(),
                identity: None,
                io_capacity: None,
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
                    ))).into(),
                    deadline: Instant::now() + Duration::from_secs(4),
                    max_payload_bytes: 8192,
                    fencing: DeliveryFencing::initial(0),
                })
                .await?;
            let mut completion = Box::pin(ticket.wait());
            // Force admission to interrupt a pending transport handshake. The
            // poll future must remain pinned rather than being cancelled.
            while submission_probe.capacity() != submission_probe.max_capacity() { task::yield_now().await; }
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
    async fn mqtt_ack_observed_before_a_deferred_handler_cannot_be_downgraded_after_deadline(
    ) -> TestResult {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let (client, mut events) = AsyncClient::builder(manual_options(
                "late-handler",
                ("127.0.0.1", listener.local_addr()?.port()),
            ))
            .capacity(4)
            .try_build()?;
            let peer = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await?;
                assert_eq!(read_packet(&mut socket).await?.0 >> 4, 1);
                socket.write_all(&[0x20, 2, 0, 0]).await?;
                let (kind, wire) = read_packet(&mut socket).await?;
                assert_eq!(kind, 0x32);
                assert_eq!(wire[..3], [0, 1, b't']);
                socket.write_all(&[0x40, 2, wire[3], wire[4]]).await?;
                assert_eq!(socket.read(&mut [0; 1]).await?, 0);
                TestResult::Ok(())
            });
            let id = Uuid::new_v4();
            let (ticket, completion) = DeliveryTicket::pair(id, None);
            let capacity = Arc::new(Semaphore::new(1));
            let deadline = Instant::now() + Duration::from_millis(300);
            let mut pending = HashMap::from([(
                id,
                PendingDelivery {
                    remaining: 1,
                    handed_off: true,
                    deadline,
                    completion,
                    _slot: Arc::new(Arc::clone(&capacity).try_acquire_owned()?),
                },
            )]);
            let notice = client.try_publish_tracked(
                "t",
                Bytes::from_static(b"abc"),
                PublishOptions::new(QoS::AtLeastOnce),
            )?;
            loop {
                if matches!(events.poll().await?, Event::Incoming(Packet::PubAck(_))) {
                    break;
                }
            }
            let observed = notice.wait_async().await?;
            assert!(Instant::now() < deadline);
            tokio_time::sleep_until(deadline.into()).await;
            PendingDelivery::accept(&mut pending, id, 0, observed, QoS::AtLeastOnce, None)?;
            assert_eq!(
                ticket.wait().await?.confirmation,
                DeliveryConfirmation::BrokerAcknowledged
            );
            assert_eq!(capacity.available_permits(), 1);
            assert!(pending.is_empty());
            drop(events);
            drop(client);
            peer.await??;
            Ok::<(), Box<dyn Error + Send + Sync>>(())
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
            let (client, events) = AsyncClient::builder(manual_options(
                "deadline-test",
                ("127.0.0.1", address.port()),
            ))
            .capacity(10)
            .try_build()?;
            let (outbound_tx, outbound) =
                mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
            let handle = Arc::new(ThingsBoardHandle::new(
                Arc::clone(&config),
                ByteBudget::try_new(64 * 1024 * 1024)?,
                outbound_tx,
            )?);
            let mut session = ThingsBoardSession {
                handle: Arc::clone(&handle),
                config,
                router: Arc::new(MessageRouter::default()),
                client: Some(client),
                event_loop: Some(events),
                app_id: 1,
                pre_ready: Default::default(),
                identity: None,
                io_capacity: None,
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
                    )))
                    .into(),
                    deadline: Instant::now() + Duration::from_millis(300),
                    max_payload_bytes: 8192,
                    fencing: DeliveryFencing::initial(0),
                })
                .await?;
            assert!(matches!(
                ticket.wait().await,
                Err(DeliveryError::OutcomeUnknown)
            ));
            assert!(matches!(runner.await??, RunOutcome::ReconnectRequested(_)));
            broker.await??;
            assert!(matches!(
                handle
                    .submit_delivery(DeliveryRequest {
                        delivery_id: Uuid::new_v4(),
                        data: Arc::new(NorthwardData::Telemetry(TelemetryData::new(
                            1,
                            "device",
                            vec![PointSample::observed(
                                1,
                                Arc::from("old"),
                                NGValue::Boolean(true),
                                Utc::now()
                            )]
                        )))
                        .into(),
                        deadline: Instant::now() + Duration::from_secs(1),
                        max_payload_bytes: 8192,
                        fencing: DeliveryFencing::initial(0),
                    })
                    .await,
                Err(NorthwardError::NotConnected)
            ));
            TestResult::Ok(())
        })
        .await??;
        Ok(())
    }

    /// Native notices preserve distinct QoS0 flush and QoS2 PUBCOMP boundaries.
    #[tokio::test]
    async fn mqtt_qos0_flush_and_qos2_pubcomp_complete_actual_deliveries() -> TestResult {
        timeout(Duration::from_secs(8), async {
            for qos in [0, 2] {
                let listener = TcpListener::bind("127.0.0.1:0").await?;
                let address = listener.local_addr()?;
                let (seen_tx, seen_rx) = oneshot::channel();
                let (release_tx, release_rx) = oneshot::channel();
                let peer = tokio::spawn(async move {
                    let (mut stream, _) = listener.accept().await?;
                    assert_eq!(read_packet(&mut stream).await?.0 >> 4, 1);
                    stream.write_all(&[0x20, 2, 0, 0]).await?;
                    let (kind, body) = read_packet(&mut stream).await?;
                    assert_eq!(kind >> 4, 3);
                    assert_eq!((kind >> 1) & 3, qos);
                    let topic_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
                    let offset = 2 + topic_len;
                    assert_eq!(&body[2..offset], b"v1/gateway/telemetry");
                    let payload_offset = offset + if qos == 0 { 0 } else { 2 };
                    let payload: Value = serde_json::from_slice(&body[payload_offset..])?;
                    assert!(payload["native-device"].is_array());
                    if qos == 2 {
                        let id = [body[offset], body[offset + 1]];
                        stream.write_all(&[0x50, 2, id[0], id[1]]).await?;
                        let (kind, body) = read_packet(&mut stream).await?;
                        assert_eq!(kind, 0x62);
                        assert_eq!(body, id);
                        let _ = seen_tx.send(());
                        release_rx.await?;
                        stream.write_all(&[0x70, 2, id[0], id[1]]).await?;
                    } else {
                        let _ = seen_tx.send(());
                    }
                    assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                    TestResult::Ok(())
                });
                let config = Arc::new(ThingsBoardPluginConfig {
                    connection: ConnectionConfig::None {
                        host: "127.0.0.1".into(),
                        port: address.port(),
                        client_id: Some("native-boundary".into()),
                    },
                    communication: CommunicationConfig {
                        qos,
                        outbound_queue_capacity: 1,
                        ..CommunicationConfig::default()
                    },
                });
                let (client, events) = AsyncClient::builder(manual_options(
                    "native-boundary",
                    ("127.0.0.1", address.port()),
                ))
                .capacity(1)
                .try_build()?;
                let (outbound_tx, outbound) =
                    mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
                let handle = Arc::new(ThingsBoardHandle::new(
                    Arc::clone(&config),
                    ByteBudget::try_new(64 * 1024 * 1024)?,
                    outbound_tx,
                )?);
                let mut session = ThingsBoardSession {
                    handle: Arc::clone(&handle),
                    config,
                    router: Arc::new(MessageRouter::default()),
                    client: Some(client),
                    event_loop: Some(events),
                    app_id: 1,
                    pre_ready: Default::default(),
                    identity: None,
                    io_capacity: None,
                    outbound,
                };
                let cancel = CancellationToken::new();
                let runner = tokio::spawn({
                    let cancel = cancel.clone();
                    async move { session.run_delivery_loop(cancel).await }
                });
                let ticket = handle
                    .submit_delivery(DeliveryRequest {
                        delivery_id: Uuid::new_v4(),
                        data: Arc::new(NorthwardData::Telemetry(TelemetryData::new(
                            1,
                            "native-device",
                            vec![PointSample::observed(
                                1,
                                Arc::from("value"),
                                NGValue::Boolean(true),
                                Utc::now(),
                            )],
                        )))
                        .into(),
                        deadline: Instant::now() + Duration::from_secs(3),
                        max_payload_bytes: 8192,
                        fencing: DeliveryFencing::initial(0),
                    })
                    .await?;
                seen_rx.await?;
                let mut completion = Box::pin(ticket.wait());
                if qos == 2 {
                    assert!(matches!(
                        handle.reserve_slot(DeliveryLane::Data),
                        Err(NorthwardError::QueueFull)
                    ));
                    assert!(timeout(Duration::from_millis(20), &mut completion)
                        .await
                        .is_err());
                    let _ = release_tx.send(());
                }
                let receipt = completion.await?;
                assert_eq!(
                    receipt.confirmation,
                    if qos == 0 {
                        DeliveryConfirmation::TransportFlushed
                    } else {
                        DeliveryConfirmation::BrokerAcknowledged
                    }
                );
                cancel.cancel();
                runner.await??;
                peer.await??;
            }
            TestResult::Ok(())
        })
        .await??;
        Ok(())
    }

    /// Keep a payload witness in the real native publish, independently of its waiter.
    struct NativePayloadWitness {
        bytes: Vec<u8>,
        released: Arc<AtomicBool>,
    }

    impl AsRef<[u8]> for NativePayloadWitness {
        fn as_ref(&self) -> &[u8] {
            &self.bytes
        }
    }

    impl Drop for NativePayloadWitness {
        fn drop(&mut self) {
            self.released.store(true, Ordering::Release);
        }
    }

    /// A live host handle and dropped waiter cannot retain or prematurely retire native work.
    #[tokio::test]
    async fn mqtt_stop_and_deadline_retire_payload_before_completion_with_live_handle() -> TestResult
    {
        timeout(Duration::from_secs(8), async {
            for drop_waiter in [false, true] {
                let listener = TcpListener::bind("127.0.0.1:0").await?;
                let address = listener.local_addr()?;
                let (seen_tx, seen_rx) = oneshot::channel();
                let peer = tokio::spawn(async move {
                    let (mut stream, _) = listener.accept().await?;
                    assert_eq!(read_packet(&mut stream).await?.0 >> 4, 1);
                    stream.write_all(&[0x20, 2, 0, 0]).await?;
                    assert_eq!(read_packet(&mut stream).await?.0 >> 4, 3);
                    let _ = seen_tx.send(());
                    assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                    TestResult::Ok(())
                });
                let config = Arc::new(ThingsBoardPluginConfig {
                    connection: ConnectionConfig::None {
                        host: "127.0.0.1".into(),
                        port: address.port(),
                        client_id: Some("native-owner".into()),
                    },
                    communication: CommunicationConfig {
                        qos: 1,
                        outbound_queue_capacity: 1,
                        ..CommunicationConfig::default()
                    },
                });
                let (client, events) = AsyncClient::builder(manual_options(
                    "native-owner",
                    ("127.0.0.1", address.port()),
                ))
                .capacity(1)
                .try_build()?;
                let (outbound_tx, outbound) =
                    mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
                let handle = Arc::new(ThingsBoardHandle::new(
                    Arc::clone(&config),
                    ByteBudget::try_new(64 * 1024 * 1024)?,
                    outbound_tx.clone(),
                )?);
                let mut session = ThingsBoardSession {
                    handle: Arc::clone(&handle),
                    config,
                    router: Arc::new(MessageRouter::default()),
                    client: Some(client),
                    event_loop: Some(events),
                    app_id: 1,
                    pre_ready: Default::default(),
                    identity: None,
                    io_capacity: None,
                    outbound,
                };
                let cancel = CancellationToken::new();
                let runner = tokio::spawn({
                    let cancel = cancel.clone();
                    async move { session.run_delivery_loop(cancel).await }
                });
                let released = Arc::new(AtomicBool::new(false));
                let id = Uuid::new_v4();
                let (ticket, completion) = DeliveryTicket::pair(id, None);
                outbound_tx
                    .send(OutboundDelivery {
                        delivery_id: id,
                        lane: DeliveryLane::Data,
                        slot: handle.reserve_slot(DeliveryLane::Data)?,
                        messages: VecDeque::from([MqttPublish {
                            topic: "owned-payload".into(),
                            payload: Bytes::from_owner(NativePayloadWitness {
                                bytes: b"retained".to_vec(),
                                released: Arc::clone(&released),
                            }),
                            retain: false,
                        }]),
                        deadline: Instant::now()
                            + if drop_waiter {
                                Duration::from_secs(3)
                            } else {
                                Duration::from_millis(300)
                            },
                        completion,
                    })
                    .await?;
                seen_rx.await?;
                assert!(!released.load(Ordering::Acquire));
                if drop_waiter {
                    drop(ticket);
                    task::yield_now().await;
                    assert!(!released.load(Ordering::Acquire));
                    cancel.cancel();
                } else {
                    assert_eq!(ticket.wait().await, Err(DeliveryError::OutcomeUnknown));
                    assert!(released.load(Ordering::Acquire));
                }
                let outcome = runner.await??;
                assert!(matches!(
                    (drop_waiter, outcome),
                    (true, RunOutcome::Disconnected) | (false, RunOutcome::ReconnectRequested(_))
                ));
                assert!(released.load(Ordering::Acquire));
                assert!(outbound_tx.is_closed());
                drop(handle);
                peer.await??;
            }
            TestResult::Ok(())
        })
        .await??;
        Ok(())
    }

    /// Observe the actual encoder's original budget through real PUBACK, timeout and waiter loss.
    #[tokio::test]
    async fn mqtt_encoder_original_charge_follows_native_work_after_waiter_drop() -> TestResult {
        timeout(Duration::from_secs(10), async {
            for (acknowledge, drop_waiter) in [(true, false), (false, false), (false, true)] {
                let listener = TcpListener::bind("127.0.0.1:0").await?;
                let address = listener.local_addr()?;
                let (seen_tx, seen_rx) = oneshot::channel();
                let (ack_tx, ack_rx) = oneshot::channel();
                let peer = tokio::spawn(async move {
                    let (mut stream, _) = listener.accept().await?;
                    assert_eq!(read_packet(&mut stream).await?.0 >> 4, 1);
                    stream.write_all(&[0x20, 2, 0, 0]).await?;
                    let (kind, body) = read_packet(&mut stream).await?;
                    assert_eq!(kind >> 4, 3);
                    assert_eq!((kind >> 1) & 3, 1);
                    let topic_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
                    let offset = 2 + topic_len;
                    let packet_id = [body[offset], body[offset + 1]];
                    let _ = seen_tx.send(());
                    if acknowledge {
                        ack_rx.await?;
                        stream
                            .write_all(&[0x40, 2, packet_id[0], packet_id[1]])
                            .await?;
                    }
                    assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                    TestResult::Ok(())
                });
                let config = Arc::new(ThingsBoardPluginConfig {
                    connection: ConnectionConfig::None {
                        host: "127.0.0.1".into(),
                        port: address.port(),
                        client_id: Some("original-budget".into()),
                    },
                    communication: CommunicationConfig {
                        qos: 1,
                        outbound_queue_capacity: 1,
                        ..CommunicationConfig::default()
                    },
                });
                let original = ByteBudget::try_new(64 * 1024 * 1024)?;
                let baseline = original.used_bytes();
                let (client, events) = AsyncClient::builder(manual_options(
                    "original-budget",
                    ("127.0.0.1", address.port()),
                ))
                .capacity(1)
                .try_build()?;
                let (outbound_tx, outbound) =
                    mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
                let handle = Arc::new(ThingsBoardHandle::new(
                    Arc::clone(&config),
                    original.clone(),
                    outbound_tx,
                )?);
                let mut session = ThingsBoardSession {
                    handle: Arc::clone(&handle),
                    config,
                    router: Arc::new(MessageRouter::default()),
                    client: Some(client),
                    event_loop: Some(events),
                    app_id: 1,
                    pre_ready: Default::default(),
                    identity: None,
                    io_capacity: None,
                    outbound,
                };
                let cancel = CancellationToken::new();
                let runner = tokio::spawn({
                    let cancel = cancel.clone();
                    async move { session.run_delivery_loop(cancel).await }
                });
                let ticket = handle
                    .submit_delivery(DeliveryRequest {
                        delivery_id: Uuid::new_v4(),
                        data: Arc::new(NorthwardData::Telemetry(TelemetryData::new(
                            1,
                            "meter",
                            vec![PointSample::observed(
                                1,
                                Arc::from("actual-budget"),
                                NGValue::Boolean(true),
                                Utc::now(),
                            )],
                        )))
                        .into(),
                        deadline: Instant::now()
                            + if !acknowledge && !drop_waiter {
                                Duration::from_millis(300)
                            } else {
                                Duration::from_secs(3)
                            },
                        max_payload_bytes: 8192,
                        fencing: DeliveryFencing::initial(0),
                    })
                    .await?;
                seen_rx.await?;
                let held = original.used_bytes();
                assert!(
                    held > baseline,
                    "real native payload must retain the exact original budget"
                );
                if drop_waiter {
                    drop(ticket);
                    task::yield_now().await;
                    assert_eq!(original.used_bytes(), held);
                } else if acknowledge {
                    let mut completion = Box::pin(ticket.wait());
                    assert!(timeout(Duration::from_millis(20), &mut completion)
                        .await
                        .is_err());
                    assert_eq!(original.used_bytes(), held);
                    let _ = ack_tx.send(());
                    assert_eq!(
                        completion.await?.confirmation,
                        DeliveryConfirmation::BrokerAcknowledged
                    );
                } else {
                    assert_eq!(ticket.wait().await, Err(DeliveryError::OutcomeUnknown));
                    assert_eq!(
                        original.used_bytes(),
                        baseline,
                        "deadline receipt follows native data retirement"
                    );
                }
                cancel.cancel();
                runner.await??;
                peer.await??;
                assert_eq!(
                    original.used_bytes(),
                    baseline,
                    "all native aliases must retire after joined stop"
                );
                drop(handle);
            }
            TestResult::Ok(())
        })
        .await??;
        Ok(())
    }

    /// A full ordinary native window cannot block a real RPC response or release dropped-waiter work.
    #[tokio::test]
    async fn mqtt_reply_capacity_progresses_while_telemetry_ack_and_waiter_are_absent() -> TestResult
    {
        timeout(Duration::from_secs(8), async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (data_seen_tx, data_seen_rx) = oneshot::channel();
            let (reply_seen_tx, reply_seen_rx) = oneshot::channel();
            let (reply_ack_tx, reply_ack_rx) = oneshot::channel();
            let (second_seen_tx, second_seen_rx) = oneshot::channel();
            let (second_ack_tx, second_ack_rx) = oneshot::channel();
            let (data_ack_tx, data_ack_rx) = oneshot::channel();
            let peer = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await?;
                assert_eq!(read_packet(&mut stream).await?.0 >> 4, 1);
                stream.write_all(&[0x20, 2, 0, 0]).await?;
                let (kind, data) = read_packet(&mut stream).await?;
                assert_eq!((kind >> 1) & 3, 1);
                let end = 2 + usize::from(u16::from_be_bytes([data[0], data[1]]));
                assert_eq!(&data[2..end], b"v1/gateway/telemetry");
                let data_id = [data[end], data[end + 1]];
                let _ = data_seen_tx.send(());
                for (seen, release) in [
                    (reply_seen_tx, reply_ack_rx),
                    (second_seen_tx, second_ack_rx),
                ] {
                    let (kind, reply) = read_packet(&mut stream).await?;
                    assert_eq!(kind >> 4, 3);
                    let end = 2 + usize::from(u16::from_be_bytes([reply[0], reply[1]]));
                    assert_eq!(&reply[2..end], b"v1/devices/me/rpc/response/77");
                    let body: Value = serde_json::from_slice(&reply[end + 2..])?;
                    assert_eq!(
                        body,
                        serde_json::json!({"operationId":"synthetic-reply","state":"unknown"})
                    );
                    let _ = seen.send(());
                    release.await?;
                    stream
                        .write_all(&[0x40, 2, reply[end], reply[end + 1]])
                        .await?;
                }
                data_ack_rx.await?;
                stream.write_all(&[0x40, 2, data_id[0], data_id[1]]).await?;
                assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                TestResult::Ok(())
            });
            let config = Arc::new(ThingsBoardPluginConfig {
                connection: ConnectionConfig::None {
                    host: "127.0.0.1".into(),
                    port: address.port(),
                    client_id: Some("independent-reply".into()),
                },
                communication: CommunicationConfig {
                    qos: 1,
                    outbound_queue_capacity: 1,
                    reply_queue_capacity: 1,
                    publish_inflight_capacity: 1,
                    ..CommunicationConfig::default()
                },
            });
            let original = ByteBudget::try_new(64 * 1024 * 1024)?;
            let baseline = original.used_bytes();
            let identity = ClientIdentities::default()
                .resolve(
                    &original,
                    &config.connection,
                    &ProvisionCredentials::None,
                    &MemoryStore::shared(),
                )
                .await?;
            let (client, events) = mqtt::connect_mqtt_client(
                &config,
                &ProvisionCredentials::None,
                &identity,
                &identity
                    .preparation
                    .prepare(config.transport_input(true)?)
                    .await?,
            )?;
            let (outbound_tx, outbound) =
                mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
            let handle = Arc::new(ThingsBoardHandle::new(
                Arc::clone(&config),
                original.clone(),
                outbound_tx,
            )?);
            let mut session = ThingsBoardSession {
                handle: Arc::clone(&handle),
                config,
                router: Arc::new(MessageRouter::default()),
                client: Some(client),
                event_loop: Some(events),
                app_id: 1,
                pre_ready: Default::default(),
                identity: Some(identity),
                io_capacity: None,
                outbound,
            };
            let cancel = CancellationToken::new();
            let runner = tokio::spawn({
                let cancel = cancel.clone();
                async move { session.run_delivery_loop(cancel).await }
            });
            let data = Arc::new(NorthwardData::Telemetry(TelemetryData::new(
                1,
                "meter",
                vec![PointSample::observed(
                    1,
                    Arc::from("held"),
                    NGValue::Boolean(true),
                    Utc::now(),
                )],
            )));
            let request = |data: Arc<NorthwardData>| DeliveryRequest {
                delivery_id: Uuid::new_v4(),
                data: data.into(),
                deadline: Instant::now() + Duration::from_secs(4),
                max_payload_bytes: 8192,
                fencing: DeliveryFencing::initial(0),
            };
            let ticket = handle.submit_delivery(request(Arc::clone(&data))).await?;
            data_seen_rx.await?;
            drop(ticket);
            let held = original.used_bytes();
            assert!(held > baseline);
            assert!(matches!(
                handle.submit_delivery(request(Arc::clone(&data))).await,
                Err(NorthwardError::QueueFull)
            ));
            assert_eq!(
                original.used_bytes(),
                held,
                "ordinary refusal must precede encoding"
            );
            let response = Arc::new(NorthwardData::RpcResponse(ClientRpcResponse::success(
                "77".into(),
                TargetType::Gateway,
                0,
                None,
                serde_json::json!({"operationId":"synthetic-reply","state":"unknown"}),
            )));
            let first = handle
                .submit_delivery(request(Arc::clone(&response)))
                .await?;
            reply_seen_rx.await?;
            assert!(matches!(
                handle.submit_delivery(request(Arc::clone(&response))).await,
                Err(NorthwardError::QueueFull)
            ));
            let _ = reply_ack_tx.send(());
            assert_eq!(
                first.wait().await?.confirmation,
                DeliveryConfirmation::BrokerAcknowledged
            );
            let second = handle.submit_delivery(request(response)).await?;
            second_seen_rx.await?;
            assert!(matches!(
                handle.reserve_slot(DeliveryLane::Data),
                Err(NorthwardError::QueueFull)
            ));
            let _ = second_ack_tx.send(());
            second.wait().await?;
            let _ = data_ack_tx.send(());
            timeout(Duration::from_secs(1), async {
                loop {
                    match handle.reserve_slot(DeliveryLane::Data) {
                        Ok(slot) => {
                            drop(slot);
                            break TestResult::Ok(());
                        }
                        Err(NorthwardError::QueueFull) => task::yield_now().await,
                        Err(error) => break Err(error.into()),
                    }
                }
            })
            .await??;
            cancel.cancel();
            runner.await??;
            peer.await??;
            assert_eq!(original.used_bytes(), baseline);
            assert!(matches!(
                handle.reserve_slot(DeliveryLane::Reply),
                Err(NorthwardError::NotConnected)
            ));
            TestResult::Ok(())
        })
        .await??;
        Ok(())
    }

    /// The actual native decoder rejects an oversized header before waiting for or copying its body.
    #[tokio::test]
    async fn mqtt_native_remaining_length_limit_rejects_partial_oversized_frame_after_positive_control(
    ) -> TestResult {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let accepted = Arc::new(Notify::new());
            let peer_accepted = Arc::clone(&accepted);
            let peer = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await?;
                assert_eq!(read_packet(&mut stream).await?.0 >> 4, 1);
                stream.write_all(&[0x20, 2, 0, 0]).await?;
                // Positive control: one valid QoS0 message reaches the actual router.
                stream.write_all(&[0x30, 5, 0, 2, b'o', b'k', b'x']).await?;
                peer_accepted.notified().await;
                // Remaining Length 65 exceeds the configured native limit64.
                // No body bytes are sent; rejection cannot rely on receiving a full body.
                stream.write_all(&[0x30, 65]).await?;
                assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                TestResult::Ok(())
            });
            let config = Arc::new(ThingsBoardPluginConfig {
                connection: ConnectionConfig::None {
                    host: "127.0.0.1".into(),
                    port: address.port(),
                    client_id: Some("wire-ceiling".into()),
                },
                communication: CommunicationConfig {
                    max_incoming_packet_bytes: 64,
                    ..CommunicationConfig::default()
                },
            });
            let original = ByteBudget::try_new(64 * 1024 * 1024)?;
            let baseline = original.used_bytes();
            let identity = ClientIdentities::default()
                .resolve(
                    &original,
                    &config.connection,
                    &ProvisionCredentials::None,
                    &MemoryStore::shared(),
                )
                .await?;
            let (client, events) = mqtt::connect_mqtt_client(
                &config,
                &ProvisionCredentials::None,
                &identity,
                &identity
                    .preparation
                    .prepare(config.transport_input(true)?)
                    .await?,
            )?;
            let router = Arc::new(MessageRouter::default());
            let called = Arc::new(AtomicUsize::new(0));
            let handler_called = Arc::clone(&called);
            router
                .register(
                    "ok",
                    Arc::new(move |_, topic, payload| {
                        assert_eq!(topic, "ok");
                        assert_eq!(payload, b"x");
                        handler_called.fetch_add(1, Ordering::AcqRel);
                        accepted.notify_one();
                        Box::pin(async { Ok(()) })
                    }),
                )
                .await;
            let (tx, outbound) =
                mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
            let handle = Arc::new(ThingsBoardHandle::new(
                Arc::clone(&config),
                original.clone(),
                tx,
            )?);
            let mut session = ThingsBoardSession {
                handle: Arc::clone(&handle),
                config,
                router,
                client: Some(client),
                event_loop: Some(events),
                app_id: 1,
                pre_ready: Default::default(),
                identity: Some(identity),
                io_capacity: None,
                outbound,
            };
            assert!(matches!(
                session.run_delivery_loop(CancellationToken::new()).await,
                Err(NorthwardError::MqttError { .. })
            ));
            peer.await??;
            assert_eq!(called.load(Ordering::Acquire), 1);
            assert_eq!(original.used_bytes(), baseline);
            assert!(matches!(
                handle.reserve_slot(DeliveryLane::Reply),
                Err(NorthwardError::NotConnected)
            ));
            Ok::<(), Box<dyn Error + Send + Sync>>(())
        })
        .await??;
        Ok(())
    }

    /// Original-domain refusal happens before the real event loop can open its socket.
    #[tokio::test]
    async fn native_framed_capacity_refuses_before_socket_and_recovers_without_double_charge(
    ) -> TestResult {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let config = Arc::new(ThingsBoardPluginConfig {
            connection: ConnectionConfig::None {
                host: "127.0.0.1".into(),
                port: address.port(),
                client_id: None,
            },
            communication: CommunicationConfig::default(),
        });
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let other = ByteBudget::try_new(original.limit())?;
        let baseline = original.used_bytes();
        let identity = ClientIdentities::default()
            .resolve(
                &original,
                &config.connection,
                &ProvisionCredentials::None,
                &MemoryStore::shared(),
            )
            .await?;
        let (client, events) = mqtt::connect_mqtt_client(
            &config,
            &ProvisionCredentials::None,
            &identity,
            &identity
                .preparation
                .prepare(config.transport_input(true)?)
                .await?,
        )?;
        let identity_baseline = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - identity_baseline)
            .ok_or("test pressure admission failed")?;
        let batching = (
            events.mqtt_options.inflight(),
            events.mqtt_options.read_batch_size(),
            events.mqtt_options.max_request_batch(),
        );
        let (tx, outbound) =
            mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
        let handle = Arc::new(ThingsBoardHandle::new(
            Arc::clone(&config),
            original.clone(),
            tx,
        )?);
        let mut session = ThingsBoardSession {
            handle,
            config,
            router: Arc::new(MessageRouter::default()),
            client: Some(client),
            event_loop: Some(events),
            app_id: 1,
            outbound,
            pre_ready: Default::default(),
            identity: Some(identity),
            io_capacity: None,
        };
        assert!(matches!(
            session.run_delivery_loop(CancellationToken::new()).await,
            Err(NorthwardError::MemoryAdmission { .. })
        ));
        assert!(session.io_capacity.is_none());
        assert_eq!(original.used_bytes(), original.limit());
        assert!(
            other.used_bytes() < original.used_bytes(),
            "equal numeric limits cannot replace the original domain"
        );
        assert!(timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err());
        drop(pressure);
        assert_eq!(original.used_bytes(), identity_baseline);
        session.admit_io()?;
        let admitted = original.used_bytes();
        assert!(admitted > baseline);
        session.admit_io()?;
        assert_eq!(
            original.used_bytes(),
            admitted,
            "init followed by run must admit only once"
        );
        let options = &session
            .event_loop
            .as_ref()
            .ok_or("missing native event loop")?
            .mqtt_options;
        assert_eq!(
            batching,
            (
                options.inflight(),
                options.read_batch_size(),
                options.max_request_batch()
            )
        );
        Session::shutdown(&mut session).await?;
        assert_eq!(original.used_bytes(), baseline);
        assert!(timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err());
        Ok(())
    }

    /// Fragmented and coalesced frames keep their capacity through joined abort and last alias.
    #[tokio::test]
    async fn native_frame_capacity_follows_blocked_routes_and_last_context_alias() -> TestResult {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let peer = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await?;
                let (kind, _) = read_packet(&mut stream).await?;
                assert_eq!(kind >> 4, 1);
                stream.write_all(&[0x20, 2, 0, 0, 0x30]).await?;
                task::yield_now().await;
                // Complete frame one, followed immediately by frame two.
                stream
                    .write_all(&[4, 0, 1, b'x', b'1', 0x30, 4, 0, 1, b'x', b'2'])
                    .await?;
                assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                TestResult::Ok(())
            });
            let config = Arc::new(ThingsBoardPluginConfig {
                connection: ConnectionConfig::None {
                    host: "127.0.0.1".into(),
                    port: address.port(),
                    client_id: None,
                },
                communication: CommunicationConfig::default(),
            });
            let original = ByteBudget::try_new(64 * 1024 * 1024)?;
            let baseline = original.used_bytes();
            let identity = ClientIdentities::default()
                .resolve(
                    &original,
                    &config.connection,
                    &ProvisionCredentials::None,
                    &MemoryStore::shared(),
                )
                .await?;
            let (client, events) = mqtt::connect_mqtt_client(
                &config,
                &ProvisionCredentials::None,
                &identity,
                &identity
                    .preparation
                    .prepare(config.transport_input(true)?)
                    .await?,
            )?;
            let (context_tx, mut context_rx) = mpsc::channel(2);
            let router = Arc::new(MessageRouter::default());
            let blocked = CancellationToken::new();
            router
                .register(
                    "x",
                    Arc::new(move |context, topic, payload| {
                        assert_eq!(topic, "x");
                        assert!(payload == b"1" || payload == b"2");
                        let tx = context_tx.clone();
                        let blocked = blocked.clone();
                        Box::pin(async move {
                            tx.send(context)
                                .await
                                .map_err(|_| NorthwardError::NotConnected)?;
                            blocked.cancelled().await;
                            Ok(())
                        })
                    }),
                )
                .await;
            let (tx, outbound) =
                mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
            let handle = Arc::new(ThingsBoardHandle::new(
                Arc::clone(&config),
                original.clone(),
                tx,
            )?);
            let mut session = ThingsBoardSession {
                handle: Arc::clone(&handle),
                config,
                router,
                client: Some(client),
                event_loop: Some(events),
                app_id: 1,
                outbound,
                pre_ready: Default::default(),
                identity: Some(identity),
                io_capacity: None,
            };
            let cancel = CancellationToken::new();
            let runner = tokio::spawn({
                let cancel = cancel.clone();
                async move { session.run_delivery_loop(cancel).await }
            });
            let first = context_rx
                .recv()
                .await
                .ok_or("missing first route context")?;
            let second = context_rx
                .recv()
                .await
                .ok_or("missing second route context")?;
            assert!(first.receiving.is_admitted_by(&original));
            assert!(second.receiving.is_admitted_by(&original));
            let one_charge = first.receiving.bytes();
            assert!(
                one_charge > 10 * 1024,
                "native frame backing, not just its tiny payload, must remain admitted"
            );
            let both_live = original.used_bytes();
            cancel.cancel();
            runner.await??;
            peer.await??;
            let after_join = original.used_bytes();
            assert!(
                after_join < both_live,
                "native framed roots release after joined stop"
            );
            assert!(after_join >= baseline + first.receiving.bytes() + second.receiving.bytes());
            let last = first.clone();
            drop(first);
            assert_eq!(original.used_bytes(), after_join);
            drop(last);
            assert!(original.used_bytes() <= after_join - one_charge);
            drop(second);
            assert_eq!(
                original.used_bytes(),
                baseline,
                "only the final route/context alias retires its original charge"
            );
            Ok::<(), Box<dyn Error + Send + Sync>>(())
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn readiness_holds_pre_suback_publish_and_retires_on_refusal_or_cancel() -> TestResult {
        timeout(Duration::from_secs(8), async {
            // Clean/persistent-start handshakes, subscription refusal, cancellation and bounded ingress.
            for (clean, action) in [
                (true, 0u8),
                (false, 0),
                (false, 1),
                (false, 2),
                (false, 3),
                (false, 4),
            ] {
                let listener = TcpListener::bind("127.0.0.1:0").await?;
                let address = listener.local_addr()?;
                let (ingress_tx, ingress_rx) = oneshot::channel();
                let (acked, observed) = oneshot::channel();
                let (release_tx, release_rx) = oneshot::channel();
                let peer = tokio::spawn(async move {
                    let (mut stream, _) = listener.accept().await?;
                    let (kind, connect) = read_packet(&mut stream).await?;
                    assert_eq!(kind >> 4, 1);
                    assert_eq!(connect[7] & 2 != 0, clean);
                    stream.write_all(&[0x20, 2, 0, 0]).await?;
                    let (kind, subscribe) = read_packet(&mut stream).await?;
                    assert_eq!(kind >> 4, 8);
                    let id = [subscribe[0], subscribe[1]];
                    let mut offset = 2;
                    let mut filters = 0;
                    while offset < subscribe.len() {
                        let length = usize::from(u16::from_be_bytes([
                            subscribe[offset],
                            subscribe[offset + 1],
                        ]));
                        offset += 2 + length;
                        assert_eq!(subscribe[offset], 1);
                        offset += 1;
                        filters += 1;
                    }
                    assert_eq!(filters, if clean { 3 } else { 4 });
                    stream.write_all(&[0x32, 6, 0, 1, b'x', 0, 7, b'z']).await?;
                    assert!(
                        timeout(Duration::from_millis(40), read_packet(&mut stream))
                            .await
                            .is_err(),
                        "ACK before SUBACK"
                    );
                    let _ = ingress_tx.send(());
                    release_rx.await?;
                    if action == 3 {
                        stream.write_all(&[0x32, 6, 0, 1, b'x', 0, 8, b'z']).await?;
                    } else if action != 2 {
                        let mut suback = vec![
                            0x90,
                            if clean { 5 } else { 6 },
                            id[0],
                            id[1],
                            if action == 1 { 0x80 } else { 1 },
                            1,
                            1,
                        ];
                        if !clean {
                            suback.push(if action == 4 { 0 } else { 1 });
                        }
                        stream.write_all(&suback).await?;
                        if action == 0 {
                            assert_eq!(read_packet(&mut stream).await?, (0x40, vec![0, 7]));
                            let _ = acked.send(());
                        }
                    }
                    assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                    TestResult::Ok(())
                });
                let config = Arc::new(ThingsBoardPluginConfig {
                    connection: ConnectionConfig::None {
                        host: "127.0.0.1".into(),
                        port: address.port(),
                        client_id: None,
                    },
                    communication: CommunicationConfig {
                        clean_session: clean,
                        outbound_queue_capacity: 1,
                        ..CommunicationConfig::default()
                    },
                });
                let original = ByteBudget::try_new(64 * 1024 * 1024)?;
                let baseline = original.used_bytes();
                let identity = ClientIdentities::default()
                    .resolve(
                        &original,
                        &config.connection,
                        &ProvisionCredentials::None,
                        &MemoryStore::shared(),
                    )
                    .await?;
                let (client, events) = mqtt::connect_mqtt_client(
                    &config,
                    &ProvisionCredentials::None,
                    &identity,
                    &identity
                        .preparation
                        .prepare(config.transport_input(true)?)
                        .await?,
                )?;
                let router = Arc::new(MessageRouter::default());
                let ready = Arc::new(AtomicUsize::new(0));
                let ready_callback = Arc::clone(&ready);
                router
                    .set_connection_handler(Arc::new(move || {
                        ready_callback.fetch_add(1, Ordering::AcqRel);
                        Box::pin(async { Ok(()) })
                    }))
                    .await;
                let (message_tx, mut message_rx) = mpsc::channel(1);
                router
                    .register(
                        "x",
                        Arc::new(move |_, topic, payload| {
                            assert_eq!(topic, "x");
                            assert_eq!(payload, b"z");
                            let result = message_tx
                                .try_send(())
                                .map_err(|_| NorthwardError::QueueFull);
                            Box::pin(async move { result })
                        }),
                    )
                    .await;
                let (tx, outbound) =
                    mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
                let handle = Arc::new(ThingsBoardHandle::new(
                    Arc::clone(&config),
                    original.clone(),
                    tx,
                )?);
                let mut session = ThingsBoardSession {
                    handle,
                    config,
                    router,
                    client: Some(client),
                    event_loop: Some(events),
                    app_id: 1,
                    outbound,
                    pre_ready: Default::default(),
                    identity: Some(identity),
                    io_capacity: None,
                };
                let cancel = CancellationToken::new();
                let initializing = tokio::spawn({
                    let cancel = cancel.clone();
                    async move {
                        let result = session.initialize(&cancel).await;
                        (session, result)
                    }
                });
                ingress_rx.await?;
                assert!(
                    !initializing.is_finished(),
                    "Ready must wait for the tracked SUBACK"
                );
                assert_eq!(ready.load(Ordering::Acquire), 0);
                assert!(
                    message_rx.try_recv().is_err(),
                    "pre-Ready messages are retained without dispatch"
                );
                assert!(original.used_bytes() > baseline);
                if action == 2 {
                    cancel.cancel();
                }
                let _ = release_tx.send(());
                let (mut session, result) = initializing.await?;
                if action == 0 {
                    result?;
                    assert_eq!(ready.load(Ordering::Acquire), 1);
                    let runner = tokio::spawn({
                        let cancel = cancel.clone();
                        async move { session.run_delivery_loop(cancel).await }
                    });
                    timeout(Duration::from_millis(300), message_rx.recv())
                        .await?
                        .ok_or("pre-SUBACK publish was lost")?;
                    observed.await?;
                    cancel.cancel();
                    runner.await??;
                } else {
                    assert!(result.is_err());
                    if action == 3 {
                        assert!(matches!(result, Err(NorthwardError::QueueFull)));
                    }
                    assert_eq!(ready.load(Ordering::Acquire), 0);
                    Session::shutdown(&mut session).await?;
                    assert!(message_rx.try_recv().is_err());
                }
                peer.await??;
                assert_eq!(
                    original.used_bytes(),
                    baseline,
                    "init/run/failed readiness owners must retire"
                );
            }
            Ok::<(), Box<dyn Error + Send + Sync>>(())
        })
        .await??;
        Ok(())
    }

    /// The configured identity must reach the real CONNECT unchanged on both attempts.
    #[tokio::test]
    async fn configured_client_identity_reaches_both_actual_connect_attempts() -> TestResult {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let peer = tokio::spawn(async move {
                let mut ids = Vec::new();
                for _ in 0..2 {
                    let (mut stream, _) = listener.accept().await?;
                    let (kind, body) = read_packet(&mut stream).await?;
                    assert_eq!(kind >> 4, 1);
                    let length = usize::from(u16::from_be_bytes([body[10], body[11]]));
                    ids.push(str::from_utf8(&body[12..12 + length])?.to_owned());
                    stream.write_all(&[0x20, 2, 0, 0]).await?;
                    let (kind, subscribe) = read_packet(&mut stream).await?;
                    assert_eq!(kind >> 4, 8);
                    stream
                        .write_all(&[0x90, 6, subscribe[0], subscribe[1], 1, 1, 1, 1])
                        .await?;
                    assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                }
                TestResult::Ok(ids)
            });
            let config = Arc::new(ThingsBoardPluginConfig {
                connection: ConnectionConfig::None {
                    host: "127.0.0.1".into(),
                    port: address.port(),
                    client_id: Some("configured-stable-id".into()),
                },
                communication: CommunicationConfig::default(),
            });
            let original = ByteBudget::try_new(64 * 1024 * 1024)?;
            let baseline = original.used_bytes();
            for _ in 0..2 {
                let identity = ClientIdentities::default()
                    .resolve(
                        &original,
                        &config.connection,
                        &ProvisionCredentials::None,
                        &MemoryStore::shared(),
                    )
                    .await?;
                let (client, events) = mqtt::connect_mqtt_client(
                    &config,
                    &ProvisionCredentials::None,
                    &identity,
                    &identity
                        .preparation
                        .prepare(config.transport_input(true)?)
                        .await?,
                )?;
                let (tx, outbound) =
                    mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
                let handle = Arc::new(ThingsBoardHandle::new(
                    Arc::clone(&config),
                    original.clone(),
                    tx,
                )?);
                let mut session = ThingsBoardSession {
                    handle,
                    config: Arc::clone(&config),
                    router: Arc::new(MessageRouter::default()),
                    client: Some(client),
                    event_loop: Some(events),
                    app_id: 1,
                    outbound,
                    pre_ready: Default::default(),
                    identity: Some(identity),
                    io_capacity: None,
                };
                session.initialize(&CancellationToken::new()).await?;
                Session::shutdown(&mut session).await?;
                assert_eq!(original.used_bytes(), baseline);
            }
            let ids = peer.await??;
            assert_eq!(
                ids,
                ["configured-stable-id", "configured-stable-id"],
                "configuration identity must not be silently regenerated or rewritten"
            );
            Ok::<(), Box<dyn Error + Send + Sync>>(())
        })
        .await??;
        Ok(())
    }

    /// The generated identity survives resolver recreation and reaches both native CONNECTs.
    #[tokio::test]
    async fn default_client_identity_reaches_connect_after_resolver_recreation() -> TestResult {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let peer = tokio::spawn(async move {
                let mut ids = Vec::new();
                for _ in 0..2 {
                    let (mut stream, _) = listener.accept().await?;
                    let (kind, body) = read_packet(&mut stream).await?;
                    assert_eq!(kind >> 4, 1);
                    let length = usize::from(u16::from_be_bytes([body[10], body[11]]));
                    ids.push(str::from_utf8(&body[12..12 + length])?.to_owned());
                    stream.write_all(&[0x20, 2, 0, 0]).await?;
                    let (kind, subscribe) = read_packet(&mut stream).await?;
                    assert_eq!(kind >> 4, 8);
                    stream
                        .write_all(&[0x90, 6, subscribe[0], subscribe[1], 1, 1, 1, 1])
                        .await?;
                    assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                }
                TestResult::Ok(ids)
            });
            let config = Arc::new(ThingsBoardPluginConfig {
                connection: ConnectionConfig::None {
                    host: "127.0.0.1".into(),
                    port: address.port(),
                    client_id: None,
                },
                communication: CommunicationConfig::default(),
            });
            let original = ByteBudget::try_new(64 * 1024 * 1024)?;
            let baseline = original.used_bytes();
            let store = MemoryStore::shared();
            for _ in 0..2 {
                let identity = ClientIdentities::default()
                    .resolve(
                        &original,
                        &config.connection,
                        &ProvisionCredentials::None,
                        &store,
                    )
                    .await?;
                let (client, events) = mqtt::connect_mqtt_client(
                    &config,
                    &ProvisionCredentials::None,
                    &identity,
                    &identity
                        .preparation
                        .prepare(config.transport_input(true)?)
                        .await?,
                )?;
                let (tx, outbound) =
                    mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
                let handle = Arc::new(ThingsBoardHandle::new(
                    Arc::clone(&config),
                    original.clone(),
                    tx,
                )?);
                let mut session = ThingsBoardSession {
                    handle,
                    config: Arc::clone(&config),
                    router: Arc::new(MessageRouter::default()),
                    client: Some(client),
                    event_loop: Some(events),
                    app_id: 1,
                    outbound,
                    pre_ready: Default::default(),
                    identity: Some(identity),
                    io_capacity: None,
                };
                session.initialize(&CancellationToken::new()).await?;
                Session::shutdown(&mut session).await?;
                assert_eq!(original.used_bytes(), baseline);
            }
            let ids = peer.await??;
            assert_eq!(ids.len(), 2);
            assert_eq!(
                ids[0], ids[1],
                "persisted default identity must survive resolver recreation"
            );
            assert_eq!(ids[0].len(), 22);
            assert!(ids[0].bytes().all(|byte| byte.is_ascii_alphanumeric()));
            Ok::<(), Box<dyn Error + Send + Sync>>(())
        })
        .await??;
        Ok(())
    }

    /// A broker without a confirmed PUBREC may legally repeat its QoS2 PUBLISH.
    #[tokio::test]
    async fn persistent_qos2_duplicate_publish_is_not_dispatched_again_after_attempt_recreation(
    ) -> TestResult {
        incoming_recovery_fixture(false).await
    }

    #[tokio::test]
    async fn persistent_incoming_dedup_survives_new_component_owner_and_new_receiving_domain(
    ) -> TestResult {
        incoming_recovery_fixture(true).await
    }

    async fn incoming_recovery_fixture(recreate: bool) -> TestResult {
        timeout(Duration::from_secs(8), async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let first_routed = Arc::new(Notify::new());
            let peer_routed = Arc::clone(&first_routed);
            let (second_exchange_tx, second_exchange_rx) = oneshot::channel();
            let (stop_peer_tx, stop_peer_rx) = oneshot::channel();
            let peer = tokio::spawn(async move {
                for attempt in 0..2 {
                    let (mut stream, _) = listener.accept().await?;
                    assert_eq!(read_packet(&mut stream).await?.0 >> 4, 1);
                    stream
                        .write_all(&[0x20, 2, u8::from(attempt == 1), 0])
                        .await?;
                    let (kind, subscribe) = read_packet(&mut stream).await?;
                    assert_eq!(kind >> 4, 8);
                    stream
                        .write_all(&[0x90, 6, subscribe[0], subscribe[1], 1, 1, 1, 1])
                        .await?;
                    let kind = if attempt == 0 { 0x34 } else { 0x3c };
                    stream
                        .write_all(&[kind, 6, 0, 1, b'x', 0, 41, b'z'])
                        .await?;
                    if attempt == 0 {
                        // Do not receive PUBREC: this broker has no confirmed response.
                        peer_routed.notified().await;
                        drop(stream);
                    } else {
                        let (kind, body) = read_packet(&mut stream).await?;
                        assert_eq!(kind, 0x50);
                        assert_eq!(body, [0, 41]);
                        stream.write_all(&[0x62, 2, 0, 41]).await?;
                        let (kind, body) = read_packet(&mut stream).await?;
                        assert_eq!(kind, 0x70);
                        assert_eq!(body, [0, 41]);
                        let _ = second_exchange_tx.send(());
                        stop_peer_rx.await?;
                        assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                        break;
                    }
                }
                TestResult::Ok(())
            });
            let config = Arc::new(ThingsBoardPluginConfig {
                connection: ConnectionConfig::None {
                    host: "127.0.0.1".into(),
                    port: address.port(),
                    client_id: Some("persistent-qos2".into()),
                },
                communication: CommunicationConfig {
                    qos: 1,
                    clean_session: false,
                    ..CommunicationConfig::default()
                },
            });
            let mut original = ByteBudget::try_new(64 * 1024 * 1024)?;
            let baseline = original.used_bytes();
            let mut identities = ClientIdentities::default();
            let store = MemoryStore::shared();
            let called = Arc::new(AtomicUsize::new(0));
            let router = Arc::new(MessageRouter::default());
            let count = Arc::clone(&called);
            router
                .register(
                    "x",
                    Arc::new(move |_, topic, payload| {
                        assert_eq!(topic, "x");
                        assert_eq!(payload, b"z");
                        if count.fetch_add(1, Ordering::AcqRel) == 0 {
                            first_routed.notify_one();
                        }
                        Box::pin(async { Ok(()) })
                    }),
                )
                .await;
            for attempt in 0..2 {
                if recreate && attempt == 1 {
                    identities = ClientIdentities::default();
                    original = ByteBudget::try_new(64 * 1024 * 1024)?;
                }
                let identity = identities
                    .resolve(
                        &original,
                        &config.connection,
                        &ProvisionCredentials::None,
                        &store,
                    )
                    .await?;
                let (client, events) = mqtt::connect_mqtt_client(
                    &config,
                    &ProvisionCredentials::None,
                    &identity,
                    &identity
                        .preparation
                        .prepare(config.transport_input(true)?)
                        .await?,
                )?;
                let (tx, outbound) =
                    mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
                let handle = Arc::new(ThingsBoardHandle::new(
                    Arc::clone(&config),
                    original.clone(),
                    tx,
                )?);
                let mut session = ThingsBoardSession {
                    handle,
                    config: Arc::clone(&config),
                    router: Arc::clone(&router),
                    client: Some(client),
                    event_loop: Some(events),
                    app_id: 1,
                    outbound,
                    pre_ready: Default::default(),
                    identity: Some(identity),
                    io_capacity: None,
                };
                session.initialize(&CancellationToken::new()).await?;
                if attempt == 0 {
                    assert!(matches!(
                        session.run_delivery_loop(CancellationToken::new()).await,
                        Err(NorthwardError::MqttError { .. })
                    ));
                    assert_eq!(called.load(Ordering::Acquire), 1);
                    assert_eq!(original.used_bytes(), baseline);
                } else {
                    let cancel = CancellationToken::new();
                    let runner = tokio::spawn({
                        let cancel = cancel.clone();
                        async move { session.run_delivery_loop(cancel).await }
                    });
                    second_exchange_rx.await?;
                    // The protocol exchange is complete; allow actual route tasks to run.
                    tokio_time::sleep(Duration::from_millis(30)).await;
                    let _ = stop_peer_tx.send(());
                    cancel.cancel();
                    runner.await??;
                    break;
                }
            }
            peer.await??;
            assert_eq!(original.used_bytes(), baseline);
            assert_eq!(
                called.load(Ordering::Acquire),
                1,
                "persistent QoS2 duplicate must not become a second application delivery"
            );
            Ok::<(), Box<dyn Error + Send + Sync>>(())
        })
        .await??;
        Ok(())
    }

    /// Literal packet-id reuse cannot let the first retired TCP stream confirm new work.
    #[tokio::test]
    async fn old_socket_puback_or_pubcomp_cannot_finish_a_new_attempt_ticket() -> TestResult {
        timeout(Duration::from_secs(8), async {
            for qos in [1u8, 2u8] {
                let listener = TcpListener::bind("127.0.0.1:0").await?;
                let address = listener.local_addr()?;
                let (stale_sent_tx, stale_sent_rx) = oneshot::channel();
                let (release_ack_tx, release_ack_rx) = oneshot::channel();
                let peer = tokio::spawn(async move {
                    let (mut old, _) = listener.accept().await?;
                    assert_eq!(read_packet(&mut old).await?.0 >> 4, 1);
                    old.write_all(&[0x20, 2, 0, 0]).await?;
                    let (_, sub) = read_packet(&mut old).await?;
                    old.write_all(&[0x90, 5, sub[0], sub[1], qos, qos, qos])
                        .await?;
                    let (kind, publish) = read_packet(&mut old).await?;
                    assert_eq!((kind >> 1) & 3, qos);
                    let end = 2 + usize::from(u16::from_be_bytes([publish[0], publish[1]]));
                    let old_id = [publish[end], publish[end + 1]];
                    if qos == 2 {
                        old.write_all(&[0x50, 2, old_id[0], old_id[1]]).await?;
                        let (kind, body) = read_packet(&mut old).await?;
                        assert_eq!(kind, 0x62);
                        assert_eq!(body, old_id);
                    }
                    // The absolute first delivery deadline retires its actual socket.
                    assert_eq!(old.read(&mut [0; 1]).await?, 0);
                    let (mut current, _) = listener.accept().await?;
                    assert_eq!(read_packet(&mut current).await?.0 >> 4, 1);
                    current.write_all(&[0x20, 2, 0, 0]).await?;
                    let (_, sub) = read_packet(&mut current).await?;
                    current
                        .write_all(&[0x90, 5, sub[0], sub[1], qos, qos, qos])
                        .await?;
                    let (kind, publish) = read_packet(&mut current).await?;
                    assert_eq!((kind >> 1) & 3, qos);
                    let end = 2 + usize::from(u16::from_be_bytes([publish[0], publish[1]]));
                    let current_id = [publish[end], publish[end + 1]];
                    assert_eq!(old_id, current_id, "exercise actual native packet-id reuse");
                    if qos == 2 {
                        current
                            .write_all(&[0x50, 2, current_id[0], current_id[1]])
                            .await?;
                        let (kind, body) = read_packet(&mut current).await?;
                        assert_eq!(kind, 0x62);
                        assert_eq!(body, current_id);
                    }
                    let ack = if qos == 1 { 0x40 } else { 0x70 };
                    // Either an OS write refusal or buffered success is acceptable on
                    // the retired stream; neither is a response on `current`.
                    let stale_result = old.write_all(&[ack, 2, old_id[0], old_id[1]]).await;
                    let _ = stale_sent_tx.send(stale_result.is_ok());
                    release_ack_rx.await?;
                    current
                        .write_all(&[ack, 2, current_id[0], current_id[1]])
                        .await?;
                    assert_eq!(current.read(&mut [0; 1]).await?, 0);
                    TestResult::Ok(())
                });
                let config = Arc::new(ThingsBoardPluginConfig {
                    connection: ConnectionConfig::None {
                        host: "127.0.0.1".into(),
                        port: address.port(),
                        client_id: Some("old-ack-fence".into()),
                    },
                    communication: CommunicationConfig {
                        qos,
                        clean_session: true,
                        ..CommunicationConfig::default()
                    },
                });
                let original = ByteBudget::try_new(64 * 1024 * 1024)?;
                let baseline = original.used_bytes();
                let identities = ClientIdentities::default();
                let store = MemoryStore::shared();
                let mut stale_sent_rx = Some(stale_sent_rx);
                let mut release_ack_tx = Some(release_ack_tx);
                for attempt in 0..2 {
                    let identity = identities
                        .resolve(
                            &original,
                            &config.connection,
                            &ProvisionCredentials::None,
                            &store,
                        )
                        .await?;
                    let (client, events) = mqtt::connect_mqtt_client(
                        &config,
                        &ProvisionCredentials::None,
                        &identity,
                        &identity
                            .preparation
                            .prepare(config.transport_input(true)?)
                            .await?,
                    )?;
                    let (tx, outbound) =
                        mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
                    let handle = Arc::new(ThingsBoardHandle::new(
                        Arc::clone(&config),
                        original.clone(),
                        tx,
                    )?);
                    let mut session = ThingsBoardSession {
                        handle: Arc::clone(&handle),
                        config: Arc::clone(&config),
                        router: Arc::new(MessageRouter::default()),
                        client: Some(client),
                        event_loop: Some(events),
                        app_id: 1,
                        outbound,
                        pre_ready: Default::default(),
                        identity: Some(identity),
                        io_capacity: None,
                    };
                    session.initialize(&CancellationToken::new()).await?;
                    let cancel = CancellationToken::new();
                    let runner = tokio::spawn({
                        let cancel = cancel.clone();
                        async move { session.run_delivery_loop(cancel).await }
                    });
                    let ticket = handle
                        .submit_delivery(DeliveryRequest {
                            delivery_id: Uuid::new_v4(),
                            data: Arc::new(NorthwardData::Telemetry(TelemetryData::new(
                                1,
                                "meter",
                                vec![PointSample::observed(
                                    1,
                                    Arc::from("attempt"),
                                    NGValue::Boolean(attempt == 1),
                                    Utc::now(),
                                )],
                            )))
                            .into(),
                            deadline: Instant::now()
                                + if attempt == 0 {
                                    Duration::from_millis(150)
                                } else {
                                    Duration::from_secs(3)
                                },
                            max_payload_bytes: 8192,
                            fencing: DeliveryFencing::initial(0),
                        })
                        .await?;
                    if attempt == 0 {
                        assert_eq!(ticket.wait().await, Err(DeliveryError::OutcomeUnknown));
                        assert!(matches!(runner.await??, RunOutcome::ReconnectRequested(_)));
                    } else {
                        let _ = stale_sent_rx
                            .take()
                            .ok_or("missing stale write observation")?
                            .await?;
                        let mut completion = Box::pin(ticket.wait());
                        assert!(
                            timeout(Duration::from_millis(30), &mut completion)
                                .await
                                .is_err(),
                            "old TCP response must not confirm the current native notice"
                        );
                        let _ = release_ack_tx
                            .take()
                            .ok_or("missing current ACK gate")?
                            .send(());
                        assert_eq!(
                            completion.await?.confirmation,
                            DeliveryConfirmation::BrokerAcknowledged
                        );
                        cancel.cancel();
                        runner.await??;
                    }
                    assert_eq!(original.used_bytes(), baseline);
                }
                peer.await??;
            }
            Ok::<(), Box<dyn Error + Send + Sync>>(())
        })
        .await??;
        Ok(())
    }

    impl ThingsBoardSession {
        async fn managed_fixture(
            config: Arc<ThingsBoardPluginConfig>,
            original: &ByteBudget,
            identities: &ClientIdentities,
            store: &Arc<dyn ExtensionStore>,
        ) -> TestResult<Self> {
            let identity = identities
                .resolve(
                    original,
                    &config.connection,
                    &ProvisionCredentials::None,
                    store,
                )
                .await?;
            let (client, events) = mqtt::connect_mqtt_client(
                &config,
                &ProvisionCredentials::None,
                &identity,
                &identity
                    .preparation
                    .prepare(config.transport_input(true)?)
                    .await?,
            )?;
            let (tx, outbound) =
                mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
            let handle = Arc::new(ThingsBoardHandle::new(
                Arc::clone(&config),
                original.clone(),
                tx,
            )?);
            Ok(Self {
                handle,
                config,
                router: Arc::new(MessageRouter::default()),
                client: Some(client),
                event_loop: Some(events),
                app_id: 1,
                outbound,
                pre_ready: Default::default(),
                identity: Some(identity),
                io_capacity: None,
            })
        }
    }

    #[tokio::test]
    async fn persistent_outgoing_replay_holds_data_lane_but_not_reply_or_new_sdk_confirmation(
    ) -> TestResult {
        outgoing_recovery_fixture(1).await
    }

    #[tokio::test]
    async fn persistent_pubrel_recovery_keeps_reply_reserve_and_new_pubcomp_confirmation_separate(
    ) -> TestResult {
        outgoing_recovery_fixture(2).await
    }

    async fn outgoing_recovery_fixture(qos: u8) -> TestResult {
        timeout(Duration::from_secs(8),async {
            let listener=TcpListener::bind("127.0.0.1:0").await?;let address=listener.local_addr()?;
            let (release_old_tx,release_old_rx)=oneshot::channel();
            let (new_seen_tx,new_seen_rx)=oneshot::channel();let (release_new_tx,release_new_rx)=oneshot::channel();
            let peer=tokio::spawn(async move {
                let (mut stream,_)=listener.accept().await?;
                assert_eq!(read_packet(&mut stream).await?.0>>4,1);
                stream.write_all(&[0x20,2,0,0]).await?;
                let (kind,sub)=read_packet(&mut stream).await?;assert_eq!(kind>>4,8);
                stream.write_all(&[0x90,6,sub[0],sub[1],1,1,1,1]).await?;
                let (kind,old)=read_packet(&mut stream).await?;assert_eq!(kind>>4,3);assert_eq!(kind & 8,0,"the first publish is new on the wire");
                let end=2+usize::from(u16::from_be_bytes([old[0],old[1]]));let old_id=[old[end],old[end+1]];
                if qos==2 {
                    stream.write_all(&[0x50,2,old_id[0],old_id[1]]).await?;
                    let (kind,body)=read_packet(&mut stream).await?;assert_eq!(kind,0x62);assert_eq!(body,old_id);
                }
                drop(stream);
                let (mut stream,_)=listener.accept().await?;
                assert_eq!(read_packet(&mut stream).await?.0>>4,1);
                stream.write_all(&[0x20,2,1,0]).await?;
                let mut subscribed=false;let mut replayed=false;let mut replied=false;let mut reply_id=None;
                while !(subscribed&&replayed&&replied) {
                    let (kind,body)=read_packet(&mut stream).await?;
                    match kind>>4 {
                        8=>{stream.write_all(&[0x90,6,body[0],body[1],1,1,1,1]).await?;subscribed=true;},
                        3=>{
                            let end=2+usize::from(u16::from_be_bytes([body[0],body[1]]));
                            let id=[body[end],body[end+1]];
                            if &body[2..end]==b"v1/gateway/telemetry" {
                                assert_eq!(qos,1);assert_ne!(kind & 8,0,"the original pending publish is a retransmission");assert_eq!(body,old,"recovery must preserve the exact original topic/payload/id and not admit new data yet");replayed=true;
                            } else {
                                assert_eq!(&body[2..end],b"v1/devices/me/rpc/response/77");assert_ne!(id,old_id);
                                if qos==1 {stream.write_all(&[0x40,2,id[0],id[1]]).await?;replied=true;}
                                else {reply_id=Some(id);stream.write_all(&[0x50,2,id[0],id[1]]).await?;}

                            }
                        }
                        6=>{
                            assert_eq!(qos,2);
                            if body==old_id {replayed=true;} else {
                                let id=reply_id.ok_or("unexpected reply PUBREL")?;assert_eq!(body,id);
                                stream.write_all(&[0x70,2,id[0],id[1]]).await?;replied=true;
                            }
                        }
                        _=>return Err("unexpected MQTT packet during protocol recovery".into()),
                    }
                }
                let ack=if qos==1 {0x40} else {0x70};
                release_old_rx.await?;stream.write_all(&[ack,2,old_id[0],old_id[1]]).await?;
                let (kind,new)=read_packet(&mut stream).await?;assert_eq!(kind>>4,3);assert_ne!(new,old);
                let end=2+usize::from(u16::from_be_bytes([new[0],new[1]]));let new_id=[new[end],new[end+1]];
                if qos==2 {
                    stream.write_all(&[0x50,2,new_id[0],new_id[1]]).await?;
                    let (kind,body)=read_packet(&mut stream).await?;assert_eq!(kind,0x62);assert_eq!(body,new_id);
                }
                let _=new_seen_tx.send(());release_new_rx.await?;
                stream.write_all(&[ack,2,new_id[0],new_id[1]]).await?;
                assert_eq!(stream.read(&mut [0;1]).await?,0);TestResult::Ok(())
            });
            let config=Arc::new(ThingsBoardPluginConfig {connection:ConnectionConfig::None {host:"127.0.0.1".into(),port:address.port(),client_id:Some("outgoing-recovery".into())},communication:CommunicationConfig {qos,clean_session:false,publish_inflight_capacity:1,reply_queue_capacity:1,outbound_queue_capacity:1,..CommunicationConfig::default()}});
            let original=ByteBudget::try_new(64*1024*1024)?;let baseline=original.used_bytes();
            let identities=ClientIdentities::default();let store=MemoryStore::shared();
            let telemetry=|value|Arc::new(NorthwardData::Telemetry(TelemetryData::new(1,"meter",vec![PointSample::observed(1,Arc::from("value"),NGValue::Boolean(value),Utc::now())])));
            let request=|data: Arc<NorthwardData>|DeliveryRequest {delivery_id:Uuid::new_v4(),data:data.into(),deadline:Instant::now()+Duration::from_secs(5),max_payload_bytes:8192,fencing:DeliveryFencing::initial(0)};
            let mut first=ThingsBoardSession::managed_fixture(Arc::clone(&config),&original,&identities,&store).await?;
            first.initialize(&CancellationToken::new()).await?;let handle=Arc::clone(&first.handle);
            let first_runner=tokio::spawn(async move {first.run_delivery_loop(CancellationToken::new()).await});
            let old=handle.submit_delivery(request(telemetry(false))).await?;
            assert_eq!(old.wait().await,Err(DeliveryError::OutcomeUnknown));assert!(first_runner.await?.is_err());
            assert_eq!(original.used_bytes(),baseline);
            let lost_owner=ClientIdentities::default();
            let mut denied=ThingsBoardSession::managed_fixture(Arc::clone(&config),&original,&lost_owner,&store).await?;
            assert!(matches!(denied.initialize(&CancellationToken::new()).await,Err(NorthwardError::ConfigurationError {..})),"a new owner must not mint a fresh deadline for saved outgoing work");
            Session::shutdown(&mut denied).await?;
            assert_eq!(original.used_bytes(),baseline);
            let mut second=ThingsBoardSession::managed_fixture(Arc::clone(&config),&original,&identities,&store).await?;
            second.initialize(&CancellationToken::new()).await?;let handle=Arc::clone(&second.handle);let cancel=CancellationToken::new();
            let runner=tokio::spawn({let cancel=cancel.clone();async move {second.run_delivery_loop(cancel).await}});
            let data=handle.submit_delivery(request(telemetry(true))).await?;
            let reply=handle.submit_delivery(request(Arc::new(NorthwardData::RpcResponse(ClientRpcResponse::success("77".into(),TargetType::Gateway,0,None,serde_json::json!({"state":"synthetic"})))))).await?;
            assert_eq!(reply.wait().await?.confirmation,DeliveryConfirmation::BrokerAcknowledged);
            let mut data=Box::pin(data.wait());assert!(timeout(Duration::from_millis(20),&mut data).await.is_err());
            let _=release_old_tx.send(());new_seen_rx.await?;
            assert!(timeout(Duration::from_millis(20),&mut data).await.is_err(),"old replay ACK must not confirm the new SDK ticket");
            let _=release_new_tx.send(());assert_eq!(data.await?.confirmation,DeliveryConfirmation::BrokerAcknowledged);
            cancel.cancel();runner.await??;peer.await??;assert_eq!(original.used_bytes(),baseline);
            Ok::<(),Box<dyn Error+Send+Sync>>(())
        }).await??;
        Ok(())
    }

    #[tokio::test]
    async fn restored_subscription_drains_before_a_new_tracked_ready_subscription() -> TestResult {
        timeout(Duration::from_secs(5),async {
            let listener=TcpListener::bind("127.0.0.1:0").await?;let address=listener.local_addr()?;
            let peer=tokio::spawn(async move {
                let (mut stream,_)=listener.accept().await?;assert_eq!(read_packet(&mut stream).await?.0>>4,1);
                stream.write_all(&[0x20,2,0,0]).await?;let (kind,old)=read_packet(&mut stream).await?;assert_eq!(kind>>4,8);drop(stream);
                let (mut stream,_)=listener.accept().await?;assert_eq!(read_packet(&mut stream).await?.0>>4,1);
                stream.write_all(&[0x20,2,1,0]).await?;let (kind,replayed)=read_packet(&mut stream).await?;assert_eq!(kind>>4,8);assert_eq!(replayed,old);
                assert!(timeout(Duration::from_millis(20),read_packet(&mut stream)).await.is_err(),"new controls must not accumulate while the restored subscription is incomplete");
                stream.write_all(&[0x90,6,old[0],old[1],1,1,1,1]).await?;
                let (kind,new)=read_packet(&mut stream).await?;assert_eq!(kind>>4,8);assert_ne!(&new[..2],&old[..2]);
                stream.write_all(&[0x90,6,new[0],new[1],1,1,1,1]).await?;
                assert_eq!(stream.read(&mut [0;1]).await?,0);TestResult::Ok(())
            });
            let config=Arc::new(ThingsBoardPluginConfig {connection:ConnectionConfig::None {host:"127.0.0.1".into(),port:address.port(),client_id:Some("subscription-recovery".into())},communication:CommunicationConfig::default()});
            let original=ByteBudget::try_new(64*1024*1024)?;let baseline=original.used_bytes();let identities=ClientIdentities::default();let store=MemoryStore::shared();
            let mut first=ThingsBoardSession::managed_fixture(Arc::clone(&config),&original,&identities,&store).await?;
            assert!(first.initialize(&CancellationToken::new()).await.is_err());Session::shutdown(&mut first).await?;
            assert_eq!(original.used_bytes(),baseline);
            let mut second=ThingsBoardSession::managed_fixture(config,&original,&identities,&store).await?;
            second.initialize(&CancellationToken::new()).await?;Session::shutdown(&mut second).await?;
            peer.await??;assert_eq!(original.used_bytes(),baseline);Ok::<(),Box<dyn Error+Send+Sync>>(())
        }).await??;
        Ok(())
    }

    #[tokio::test]
    async fn expired_persistent_checkpoint_refuses_before_socket_and_explicit_clean_reset_recovers(
    ) -> TestResult {
        timeout(Duration::from_secs(5), async {
            let listener = Arc::new(TcpListener::bind("127.0.0.1:0").await?);
            let address = listener.local_addr()?;
            let first_peer = tokio::spawn({
                let listener = Arc::clone(&listener);
                async move {
                    let (mut stream, _) = listener.accept().await?;
                    assert_eq!(read_packet(&mut stream).await?.0 >> 4, 1);
                    stream.write_all(&[0x20, 2, 0, 0]).await?;
                    let (_, sub) = read_packet(&mut stream).await?;
                    stream
                        .write_all(&[0x90, 6, sub[0], sub[1], 1, 1, 1, 1])
                        .await?;
                    assert_eq!(read_packet(&mut stream).await?.0 >> 4, 3);
                    assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                    TestResult::Ok(())
                }
            });
            let config = Arc::new(ThingsBoardPluginConfig {
                connection: ConnectionConfig::None {
                    host: "127.0.0.1".into(),
                    port: address.port(),
                    client_id: Some("expiry-reset".into()),
                },
                communication: CommunicationConfig::default(),
            });
            let original = ByteBudget::try_new(64 * 1024 * 1024)?;
            let baseline = original.used_bytes();
            let identities = ClientIdentities::default();
            let store = MemoryStore::shared();
            let mut first = ThingsBoardSession::managed_fixture(
                Arc::clone(&config),
                &original,
                &identities,
                &store,
            )
            .await?;
            first.initialize(&CancellationToken::new()).await?;
            let handle = Arc::clone(&first.handle);
            let runner =
                tokio::spawn(
                    async move { first.run_delivery_loop(CancellationToken::new()).await },
                );
            let ticket = handle
                .submit_delivery(DeliveryRequest {
                    delivery_id: Uuid::new_v4(),
                    data: Arc::new(NorthwardData::Telemetry(TelemetryData::new(
                        1,
                        "meter",
                        vec![PointSample::observed(
                            1,
                            Arc::from("expiring"),
                            NGValue::Boolean(true),
                            Utc::now(),
                        )],
                    )))
                    .into(),
                    deadline: Instant::now() + Duration::from_millis(100),
                    max_payload_bytes: 8192,
                    fencing: DeliveryFencing::initial(0),
                })
                .await?;
            assert_eq!(ticket.wait().await, Err(DeliveryError::OutcomeUnknown));
            runner.await??;
            first_peer.await??;
            assert_eq!(original.used_bytes(), baseline);
            let mut denied = ThingsBoardSession::managed_fixture(
                Arc::clone(&config),
                &original,
                &identities,
                &store,
            )
            .await?;
            assert!(matches!(
                denied.initialize(&CancellationToken::new()).await,
                Err(NorthwardError::ConfigurationError { .. })
            ));
            assert!(timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err());
            Session::shutdown(&mut denied).await?;
            assert_eq!(original.used_bytes(), baseline);
            let reset_peer = tokio::spawn({
                let listener = Arc::clone(&listener);
                async move {
                    let (mut stream, _) = listener.accept().await?;
                    let (_, connect) = read_packet(&mut stream).await?;
                    assert_ne!(connect[7] & 2, 0, "reset is explicit on the wire");
                    stream.write_all(&[0x20, 2, 0, 0]).await?;
                    let (kind, sub) = read_packet(&mut stream).await?;
                    assert_eq!(kind >> 4, 8);
                    stream
                        .write_all(&[0x90, 5, sub[0], sub[1], 1, 1, 1])
                        .await?;
                    assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                    TestResult::Ok(())
                }
            });
            let mut reset = (*config).clone();
            reset.communication.clean_session = true;
            let mut reset = ThingsBoardSession::managed_fixture(
                Arc::new(reset),
                &original,
                &identities,
                &store,
            )
            .await?;
            reset.initialize(&CancellationToken::new()).await?;
            Session::shutdown(&mut reset).await?;
            reset_peer.await??;
            assert_eq!(original.used_bytes(), baseline);
            Ok::<(), Box<dyn Error + Send + Sync>>(())
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn confirmed_empty_session_can_resume_after_disconnect_before_subscribe() -> TestResult {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let peer = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await?;
                assert_eq!(read_packet(&mut stream).await?.0 >> 4, 1);
                stream.write_all(&[0x20, 2, 0, 0]).await?;
                assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                let (mut stream, _) = listener.accept().await?;
                assert_eq!(read_packet(&mut stream).await?.0 >> 4, 1);
                stream.write_all(&[0x20, 2, 1, 0]).await?;
                let (kind, sub) = read_packet(&mut stream).await?;
                assert_eq!(kind >> 4, 8);
                stream
                    .write_all(&[0x90, 6, sub[0], sub[1], 1, 1, 1, 1])
                    .await?;
                assert_eq!(stream.read(&mut [0; 1]).await?, 0);
                TestResult::Ok(())
            });
            let config = Arc::new(ThingsBoardPluginConfig {
                connection: ConnectionConfig::None {
                    host: "127.0.0.1".into(),
                    port: address.port(),
                    client_id: Some("empty-resume".into()),
                },
                communication: CommunicationConfig::default(),
            });
            let original = ByteBudget::try_new(64 * 1024 * 1024)?;
            let baseline = original.used_bytes();
            let identities = ClientIdentities::default();
            let store = MemoryStore::shared();
            let mut first = ThingsBoardSession::managed_fixture(
                Arc::clone(&config),
                &original,
                &identities,
                &store,
            )
            .await?;
            first.admit_io()?;
            assert!(matches!(
                first
                    .event_loop
                    .as_mut()
                    .ok_or("missing native owner")?
                    .poll()
                    .await?,
                Event::Incoming(Packet::ConnAck(_))
            ));
            Session::shutdown(&mut first).await?;
            assert_eq!(original.used_bytes(), baseline);
            let mut second =
                ThingsBoardSession::managed_fixture(config, &original, &identities, &store).await?;
            second.initialize(&CancellationToken::new()).await?;
            Session::shutdown(&mut second).await?;
            peer.await??;
            assert_eq!(original.used_bytes(), baseline);
            Ok::<(), Box<dyn Error + Send + Sync>>(())
        })
        .await??;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn qos0_checkpoint_completion_cannot_write_after_the_original_deadline() -> TestResult {
        timeout(Duration::from_secs(5),async {
            let listener=TcpListener::bind("127.0.0.1:0").await?;let address=listener.local_addr()?;
            let peer=tokio::spawn(async move {
                let (mut stream,_)=listener.accept().await?;assert_eq!(read_packet(&mut stream).await?.0>>4,1);
                stream.write_all(&[0x20,2,0,0]).await?;let (kind,sub)=read_packet(&mut stream).await?;assert_eq!(kind>>4,8);
                assert!(sub.ends_with(b"v1/gateway/rpc\x01"));
                stream.write_all(&[0x90,6,sub[0],sub[1],0,0,0,1]).await?;
                assert_eq!(stream.read(&mut [0;1]).await?,0,"expired QoS0 work must not reach the native socket after slow checkpoint completion");
                TestResult::Ok(())
            });
            let config=Arc::new(ThingsBoardPluginConfig {connection:ConnectionConfig::None {host:"127.0.0.1".into(),port:address.port(),client_id:Some("qos0-expiry".into())},communication:CommunicationConfig {qos:0,..CommunicationConfig::default()}});
            let original=ByteBudget::try_new(64*1024*1024)?;let baseline=original.used_bytes();let identities=ClientIdentities::default();let backend=Arc::new(MemoryStore::default());
            let store=Arc::clone(&backend) as Arc<dyn ExtensionStore>;
            let mut session=ThingsBoardSession::managed_fixture(config,&original,&identities,&store).await?;
            session.initialize(&CancellationToken::new()).await?;let handle=Arc::clone(&session.handle);
            backend.stall_next_write(150);
            let runner=tokio::spawn(async move {session.run_delivery_loop(CancellationToken::new()).await});
            let ticket=handle.submit_delivery(DeliveryRequest {delivery_id:Uuid::new_v4(),data:Arc::new(NorthwardData::Telemetry(TelemetryData::new(1,"meter",vec![PointSample::observed(1,Arc::from("late"),NGValue::Boolean(true),Utc::now())]))).into(),deadline:Instant::now()+Duration::from_millis(50),max_payload_bytes:8192,fencing:DeliveryFencing::initial(0)}).await?;
            assert_eq!(ticket.wait().await,Err(DeliveryError::OutcomeUnknown));let outcome=runner.await?;
            assert!(matches!(outcome,Err(NorthwardError::MqttError {..})|Ok(RunOutcome::ReconnectRequested(_))));
            assert_eq!(backend.stall_next_ms.load(Ordering::Acquire),0,"the planned checkpoint completion stall must occur");
            peer.await??;assert_eq!(original.used_bytes(),baseline);Ok::<(),Box<dyn Error+Send+Sync>>(())
        }).await??;
        Ok(())
    }
}
