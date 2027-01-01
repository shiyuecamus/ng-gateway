use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{
    self,
    channel::{mpsc, oneshot},
    future::{select, Either},
    lock::Mutex,
    pin_mut,
    task::{Context, Poll},
    Future, FutureExt, Sink, SinkExt, Stream, StreamExt,
};
use proto::MessageIdData;
use rand::{seq::SliceRandom, thread_rng};
use url::Url;
use uuid::Uuid;

use crate::{
    connection_manager::BrokerRoute,
    consumer::ConsumerOptions,
    error::{AuthenticationError, ConnectionError, SharedError},
    executor::{Executor, ExecutorKind},
    frame_codec::FrameCodec,
    message::{
        admit_metadata,
        proto::{self, command_subscribe::SubType},
        BaseCommand, InboundFrame, Message, OutboundFrame, OutboundPayload,
    },
    producer::ProducerOptions,
    request_limits::{RequestClass, RequestPermit, RequestSlots},
    Certificate, RequestLimits,
};

mod ping;

use self::ping::{PingOutcome, PingSlot};

pub(crate) struct Registration {
    key: RequestKey,
    resolver: oneshot::Sender<NativeResponse>,
    permit: Option<RequestPermit>,
    closes_producer: Option<u64>,
    effect: Option<RegistrationEffect>,
}

pub(crate) enum RegistrationEffect {
    Producer {
        producer_id: u64,
    },
    Consumer {
        consumer_id: u64,
        resolver: mpsc::Sender<InboundFrame>,
        proof: Option<Arc<AtomicBool>>,
    },
    RemoveConsumer {
        consumer_id: u64,
        proof: Option<Arc<AtomicBool>>,
    },
}

/// Accepted outbound work owns its registration until the transport writer takes it.
pub(crate) struct OutboundWork {
    frame: OutboundFrame,
    registration: Option<Registration>,
}

impl From<Message> for OutboundWork {
    fn from(message: Message) -> Self {
        Self {
            frame: message.into(),
            registration: None,
        }
    }
}

/// The actual writer closes and discards accepted but unsent work on retirement.
struct OutboundQueues {
    data: async_channel::Receiver<OutboundWork>,
    control: async_channel::Receiver<OutboundWork>,
    ping: Arc<PingSlot>,
}

impl Drop for OutboundQueues {
    fn drop(&mut self) {
        self.control.close();
        self.data.close();
        self.ping.close();
        while self.control.try_recv().is_ok() {}
        while self.data.try_recv().is_ok() {}
    }
}

/// identifier for a message
#[derive(Debug, Clone, PartialEq, Ord, PartialOrd, Eq)]
pub enum RequestKey {
    RequestId(u64),
    ProducerSend { producer_id: u64, sequence_id: u64 },
    Consumer { consumer_id: u64 },
    CloseConsumer { consumer_id: u64, request_id: u64 },
    CloseProducer { producer_id: u64 },
    AuthChallenge,
}

/// Per-connection retry triggers, distinguished from explicit broker close notifications.
/// Retry notifications and explicit broker closure have different semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProducerClosure {
    RetryRequired,
    BrokerConfirmed,
}
type ClosedProducers = Arc<parking_lot::Mutex<BTreeMap<u64, ProducerClosure>>>;

/// Authentication parameters
#[derive(Clone)]
pub struct Authentication {
    /// Authentication kid. Use "token" for JWT
    pub name: String,
    /// Authentication data
    pub data: Vec<u8>,
}

#[async_trait]
impl crate::authentication::Authentication for Authentication {
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn auth_method_name(&self) -> String {
        self.name.clone()
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    async fn initialize(&mut self) -> Result<(), AuthenticationError> {
        Ok(())
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    async fn auth_data(&mut self) -> Result<Vec<u8>, AuthenticationError> {
        Ok(self.data.clone())
    }
}

struct PendingRequest {
    resolver: oneshot::Sender<NativeResponse>,
    permit: Option<RequestPermit>,
    closes_producer: Option<u64>,
    consumer: Option<ConsumerOperation>,
}

struct ConsumerOperation {
    consumer_id: u64,
    proof: Arc<AtomicBool>,
    closing: bool,
}

struct ConsumerIngress {
    resolver: Option<mpsc::Sender<InboundFrame>>,
    proof: Option<Arc<AtomicBool>>,
    subscribe_request_id: Option<u64>,
}

fn consumer_reply(command: &BaseCommand) -> Option<bool> {
    use proto::base_command::Type;
    match (command.success.is_some(), command.error.is_some()) {
        (true, false) if command.r#type == Type::Success as i32 => Some(true),
        (false, true) if command.r#type == Type::Error as i32 => Some(false),
        _ => None,
    }
}

/// Producer creation may move the admitted command data into longer-lived state.
pub(crate) struct ProducerSuccess {
    pub(crate) response: proto::CommandProducerSuccess,
    pub(crate) owner: Option<Bytes>,
}

impl ProducerSuccess {
    fn take(command: &mut BaseCommand, owner: &mut Option<Bytes>) -> Option<Self> {
        command.producer_success.take().map(|response| Self {
            response,
            owner: owner.take(),
        })
    }
}

pub(crate) struct LookupTopicResponse {
    pub(crate) response: proto::CommandLookupTopicResponse,
    _owner: Option<Bytes>,
}

enum NativeResponse {
    Frame(InboundFrame),
    ConsumerRetired,
    ProducerTerminal {
        producer_id: u64,
        closure: ProducerClosure,
    },
}

impl NativeResponse {
    fn extract<T>(
        self,
        extract: impl FnOnce(&mut BaseCommand, &mut Option<Bytes>) -> Option<T>,
    ) -> Result<T, ConnectionError> {
        match self {
            Self::Frame(frame) => frame.with_message(|mut message, owner| {
                let command = &mut message.command;
                if let Some(error) = command.error.take() {
                    return Err(ConnectionError::PulsarError(
                        crate::error::server_error(error.error),
                        Some(error.message),
                    ));
                }
                extract(command, owner).ok_or_else(|| {
                    ConnectionError::UnexpectedResponse(format!(
                        "command type {} lacks the expected response",
                        command.r#type,
                    ))
                })
            }),
            Self::ConsumerRetired => Err(ConnectionError::Canceled),
            Self::ProducerTerminal {
                producer_id,
                closure,
            } => {
                let reason = match closure {
                    ProducerClosure::RetryRequired => {
                        "requires retry after broker persistence error"
                    }
                    ProducerClosure::BrokerConfirmed => "was closed by the broker",
                };
                Err(ConnectionError::UnexpectedResponse(format!(
                    "producer {producer_id} {reason}"
                )))
            }
        }
    }
}

impl PendingRequest {
    fn finish(self, response: NativeResponse) {
        drop(self.permit);
        let _ = self.resolver.send(response);
    }
}

pub(crate) struct Receiver<S> {
    inbound: Pin<Box<S>>,
    control_tx: async_channel::Sender<OutboundWork>,
    error: SharedError,
    pending_requests: BTreeMap<RequestKey, PendingRequest>,
    consumers: BTreeMap<u64, ConsumerIngress>,
    received_messages: BTreeMap<RequestKey, InboundFrame>,
    retired_subscribes: BTreeSet<u64>,
    standalone_retired_limit: usize,
    registrations: Pin<Box<mpsc::UnboundedReceiver<Registration>>>,
    shutdown: Pin<Box<oneshot::Receiver<()>>>,
    ping: Arc<PingSlot>,
    auth_challenge: async_channel::Sender<()>,
    closed_producers: ClosedProducers,
    request_limits: Option<RequestLimits>,
}

impl<S, M> Receiver<S>
where
    S: Stream<Item = Result<M, ConnectionError>>,
    M: Into<InboundFrame>,
{
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn new(
        inbound: S,
        control_tx: async_channel::Sender<OutboundWork>,
        error: SharedError,
        registrations: mpsc::UnboundedReceiver<Registration>,
        shutdown: oneshot::Receiver<()>,
        auth_challenge: async_channel::Sender<()>,
        closed_producers: ClosedProducers,
        request_limits: Option<RequestLimits>,
    ) -> Receiver<S> {
        Receiver {
            inbound: Box::pin(inbound),
            control_tx,
            error,
            pending_requests: BTreeMap::new(),
            received_messages: BTreeMap::new(),
            retired_subscribes: BTreeSet::new(),
            standalone_retired_limit: 0,
            consumers: BTreeMap::new(),
            registrations: Box::pin(registrations),
            shutdown: Box::pin(shutdown),
            ping: Arc::new(PingSlot::new()),
            auth_challenge,
            closed_producers,
            request_limits,
        }
    }
    /// A full raw ingress is an observable connection failure, never a dropped message.
    fn deliver_consumer(
        &mut self,
        consumer_id: u64,
        message: InboundFrame,
    ) -> Result<bool, ConnectionError> {
        let result = self
            .consumers
            .get_mut(&consumer_id)
            .and_then(|consumer| consumer.resolver.as_mut())
            .map(|consumer| match consumer.try_send(message) {
                Ok(()) => Ok(()),
                Err(error) if error.is_full() => Err(ConnectionError::SlowDown),
                Err(_) => Err(ConnectionError::Disconnected),
            });
        match result {
            Some(Ok(())) => Ok(true),
            Some(Err(ConnectionError::SlowDown)) => Err(ConnectionError::SlowDown),
            Some(Err(_)) => {
                if let Some(consumer) = self.consumers.get_mut(&consumer_id) {
                    if consumer.proof.is_some() {
                        consumer.resolver = None;
                    } else {
                        self.consumers.remove(&consumer_id);
                    }
                }
                Ok(false)
            }
            None => Ok(false),
        }
    }

    fn response_cache_full(&self) -> bool {
        self.request_limits.is_some_and(|limits| {
            self.received_messages
                .len()
                .saturating_add(self.retired_subscribes.len())
                >= limits.cached_responses
        })
    }

    fn confirm_consumer_retirement(
        &mut self,
        consumer_id: u64,
        proof: &Arc<AtomicBool>,
    ) -> Result<(), ()> {
        let request_id = self
            .consumers
            .get(&consumer_id)
            .filter(|ingress| {
                ingress
                    .proof
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, proof))
            })
            .and_then(|ingress| ingress.subscribe_request_id);
        let pending = request_id.and_then(|request_id| {
            let key = RequestKey::RequestId(request_id);
            let matches = self
                .pending_requests
                .get(&key)
                .and_then(|pending| pending.consumer.as_ref())
                .is_some_and(|operation| {
                    !operation.closing
                        && operation.consumer_id == consumer_id
                        && Arc::ptr_eq(&operation.proof, proof)
                });
            if matches {
                self.pending_requests
                    .remove(&key)
                    .map(|pending| (request_id, pending))
            } else {
                None
            }
        });
        let Some((request_id, mut pending)) = pending else {
            proof.store(true, Ordering::Release);
            return Ok(());
        };
        let result = if self.response_cache_full()
            || (self.request_limits.is_none()
                && self.retired_subscribes.len() >= self.standalone_retired_limit)
        {
            // Preserve the close proof and retire the connection before another
            // frame is accepted when the exact retired ID cannot fit.
            self.error.set(ConnectionError::Decoding(
                "retired Subscribe response capacity exceeded".into(),
            ));
            Err(())
        } else {
            self.retired_subscribes.insert(request_id);
            Ok(())
        };
        drop(pending.permit.take());
        proof.store(true, Ordering::Release);
        pending.finish(NativeResponse::ConsumerRetired);
        result
    }

    /// Correlation retirement follows a real matching reply; producer close is never a send ACK.
    fn finish_request(&mut self, request: PendingRequest, frame: InboundFrame) -> Result<(), ()> {
        if let Some(producer_id) = request
            .closes_producer
            .filter(|_| frame.message.command.success.is_some())
        {
            self.closed_producers
                .lock()
                .insert(producer_id, ProducerClosure::BrokerConfirmed);
            self.finish_producer_sends(producer_id, ProducerClosure::BrokerConfirmed);
            self.received_messages.retain(|key, _| !matches!(key, RequestKey::ProducerSend { producer_id: id, .. } if *id == producer_id));
        }
        let mut result = Ok(());
        if let Some(operation) = &request.consumer {
            if consumer_reply(&frame.message.command) == Some(operation.closing) {
                if operation.closing {
                    result =
                        self.confirm_consumer_retirement(operation.consumer_id, &operation.proof);
                } else {
                    operation.proof.store(true, Ordering::Release);
                }
                if self
                    .consumers
                    .get(&operation.consumer_id)
                    .and_then(|consumer| consumer.proof.as_ref())
                    .is_some_and(|proof| Arc::ptr_eq(proof, &operation.proof))
                {
                    self.consumers.remove(&operation.consumer_id);
                }
            }
        }
        request.finish(NativeResponse::Frame(frame));
        result
    }

    fn finish_producer_sends(&mut self, producer_id: u64, closure: ProducerClosure) {
        let first = RequestKey::ProducerSend {
            producer_id,
            sequence_id: 0,
        };
        let last = RequestKey::ProducerSend {
            producer_id,
            sequence_id: u64::MAX,
        };
        while let Some(key) = self
            .pending_requests
            .range(first.clone()..=last.clone())
            .next()
            .map(|(key, _)| key.clone())
        {
            if let Some(request) = self.pending_requests.remove(&key) {
                request.finish(NativeResponse::ProducerTerminal {
                    producer_id,
                    closure,
                });
            }
        }
    }
}

impl<S> Drop for Receiver<S> {
    fn drop(&mut self) {
        self.ping.close();
    }
}

impl<S, M> Future for Receiver<S>
where
    S: Stream<Item = Result<M, ConnectionError>>,
    M: Into<InboundFrame>,
{
    type Output = Result<(), ()>;

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.shutdown.as_mut().poll(cx) {
            Poll::Ready(Ok(())) | Poll::Ready(Err(futures::channel::oneshot::Canceled)) => {
                return Poll::Ready(Err(()));
            }
            Poll::Pending => {}
        }

        self.ping.receiver_waker.register(cx.waker());
        loop {
            // Dispatch registrations between inbound commands so a decoded receipt
            // reaches its owner before a following EOF or transport error.
            loop {
                match self.registrations.as_mut().poll_next(cx) {
                    Poll::Ready(Some(Registration {
                        key,
                        resolver,
                        permit,
                        closes_producer,
                        effect,
                    })) => {
                        let consumer = match effect {
                            Some(RegistrationEffect::Producer { producer_id }) => {
                                self.closed_producers.lock().remove(&producer_id);
                                None
                            }
                            Some(RegistrationEffect::Consumer {
                                consumer_id,
                                resolver,
                                proof,
                            }) => {
                                self.consumers.insert(
                                    consumer_id,
                                    ConsumerIngress {
                                        resolver: Some(resolver),
                                        proof: proof.clone(),
                                        subscribe_request_id: match &key {
                                            RequestKey::RequestId(id) => Some(*id),
                                            _ => None,
                                        },
                                    },
                                );
                                proof.map(|proof| ConsumerOperation {
                                    consumer_id,
                                    proof,
                                    closing: false,
                                })
                            }
                            Some(RegistrationEffect::RemoveConsumer {
                                consumer_id,
                                proof: Some(proof),
                            }) => {
                                if let Some(consumer) = self.consumers.get_mut(&consumer_id) {
                                    if consumer
                                        .proof
                                        .as_ref()
                                        .is_some_and(|active| Arc::ptr_eq(active, &proof))
                                    {
                                        consumer.resolver = None;
                                    }
                                }
                                Some(ConsumerOperation {
                                    consumer_id,
                                    proof,
                                    closing: true,
                                })
                            }
                            Some(RegistrationEffect::RemoveConsumer {
                                consumer_id,
                                proof: None,
                            }) => {
                                self.consumers.remove(&consumer_id);
                                None
                            }
                            None => None,
                        };
                        let request = PendingRequest {
                            resolver,
                            permit,
                            closes_producer,
                            consumer,
                        };
                        if let Some(message) = self.received_messages.remove(&key) {
                            if self.finish_request(request, message).is_err() {
                                return Poll::Ready(Err(()));
                            }
                        } else {
                            let terminal = match &key {
                                RequestKey::ProducerSend { producer_id, .. } => {
                                    self.closed_producers.lock().get(producer_id).copied().map(
                                        |closure| NativeResponse::ProducerTerminal {
                                            producer_id: *producer_id,
                                            closure,
                                        },
                                    )
                                }
                                _ => None,
                            };
                            if let Some(terminal) = terminal {
                                request.finish(terminal);
                            } else {
                                self.pending_requests.insert(key, request);
                            }
                        }
                    }
                    Poll::Ready(None) => {
                        self.error.set(ConnectionError::Disconnected);
                        return Poll::Ready(Err(()));
                    }
                    Poll::Pending => break,
                }
            }
            if let Some(expired) = self.ping.poll_expired(cx) {
                self.error.set(ping::timeout_error());
                let _ = expired.send(PingOutcome::TimedOut);
                return Poll::Ready(Err(()));
            }
            match self.inbound.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(msg))) => {
                    let frame: InboundFrame = msg.into();
                    match &frame.message {
                        Message {
                            command: BaseCommand { ping: Some(_), .. },
                            ..
                        } => {
                            if let Err(error) = self.control_tx.try_send(messages::pong().into()) {
                                self.error.set(ConnectionError::from(error));
                                return Poll::Ready(Err(()));
                            }
                        }
                        Message {
                            command: BaseCommand { pong: Some(_), .. },
                            ..
                        } => {
                            self.ping.pong();
                        }
                        msg => {
                            match msg.request_key() {
                                Some(key @ RequestKey::RequestId(_))
                                | Some(key @ RequestKey::ProducerSend { .. }) => {
                                    trace!("received correlated response for {key:?}");
                                    if let RequestKey::RequestId(request_id) = &key {
                                        if self.retired_subscribes.contains(request_id) {
                                            if consumer_reply(&msg.command).is_some() {
                                                self.retired_subscribes.remove(request_id);
                                            }
                                            continue;
                                        }
                                    }
                                    if let Some(request) = self.pending_requests.remove(&key) {
                                        if self.finish_request(request, frame).is_err() {
                                            return Poll::Ready(Err(()));
                                        }
                                    } else {
                                        let confirmed_closed = match &key {
                                            RequestKey::ProducerSend { producer_id, .. } => {
                                                self.closed_producers.lock().get(producer_id)
                                                    == Some(&ProducerClosure::BrokerConfirmed)
                                            }
                                            _ => false,
                                        };
                                        if confirmed_closed {
                                            continue;
                                        }
                                        if !self.received_messages.contains_key(&key)
                                            && self.response_cache_full()
                                        {
                                            self.error.set(ConnectionError::Decoding(
                                                "unmatched response capacity exceeded".into(),
                                            ));
                                            return Poll::Ready(Err(()));
                                        }
                                        self.received_messages.insert(key, frame);
                                    }
                                }
                                Some(RequestKey::Consumer { consumer_id }) => {
                                    if let Err(error) = self.deliver_consumer(consumer_id, frame) {
                                        self.error.set(error);
                                        return Poll::Ready(Err(()));
                                    }
                                }
                                Some(RequestKey::CloseConsumer {
                                    consumer_id,
                                    request_id,
                                }) => {
                                    // FIXME: could the registration still be in queue while we get the
                                    // CloseConsumer message?
                                    if let Some(request) = self
                                        .pending_requests
                                        .remove(&RequestKey::RequestId(request_id))
                                    {
                                        if self.finish_request(request, frame).is_err() {
                                            return Poll::Ready(Err(()));
                                        }
                                    } else {
                                        let governed = self
                                            .consumers
                                            .get(&consumer_id)
                                            .and_then(|consumer| consumer.proof.as_ref())
                                            .map(Arc::clone);
                                        let confirmed = if let Some(proof) = governed {
                                            // Broker-initiated retirement uses the -1 request ID.
                                            if request_id != u64::MAX
                                                || msg.command.r#type
                                                    != proto::base_command::Type::CloseConsumer
                                                        as i32
                                            {
                                                continue;
                                            }
                                            if self
                                                .confirm_consumer_retirement(consumer_id, &proof)
                                                .is_err()
                                            {
                                                return Poll::Ready(Err(()));
                                            }
                                            true
                                        } else {
                                            false
                                        };
                                        let delivered =
                                            match self.deliver_consumer(consumer_id, frame) {
                                                Ok(delivered) => delivered,
                                                Err(error) => {
                                                    self.error.set(error);
                                                    return Poll::Ready(Err(()));
                                                }
                                            };
                                        if confirmed || !delivered {
                                            self.consumers.remove(&consumer_id);
                                            warn!(
                                                "consumer {} no longer receives close notifications",
                                                consumer_id
                                            );
                                        }
                                    }
                                }
                                Some(RequestKey::CloseProducer { producer_id }) => {
                                    match &msg.command.send_error {
                                        Some(e) => {
                                            warn!(
                                                "Producer {producer_id} send error code {}",
                                                e.error
                                            )
                                        }
                                        None => {
                                            info!(
                                                "Broker notification of closed producer: {producer_id}"
                                            )
                                        }
                                    }
                                    let closure = if msg.command.close_producer.is_some() {
                                        ProducerClosure::BrokerConfirmed
                                    } else {
                                        ProducerClosure::RetryRequired
                                    };
                                    let closure = {
                                        let mut closed = self.closed_producers.lock();
                                        let original = closed.entry(producer_id).or_insert(closure);
                                        if closure == ProducerClosure::BrokerConfirmed {
                                            *original = closure;
                                        }
                                        *original
                                    };
                                    self.finish_producer_sends(producer_id, closure);
                                }
                                Some(RequestKey::AuthChallenge) => {
                                    debug!("Received AuthChallenge");
                                    if let Err(async_channel::TrySendError::Full(())) =
                                        self.auth_challenge.try_send(())
                                    {
                                        self.error.set(ConnectionError::SlowDown);
                                        return Poll::Ready(Err(()));
                                    }
                                }
                                None => {
                                    warn!(
                                        "Received unexpected message; dropping. Message {:?}",
                                        msg.command
                                    )
                                }
                            }
                        }
                    }
                }
                Poll::Ready(None) => {
                    self.error.set(ConnectionError::Disconnected);
                    return Poll::Ready(Err(()));
                }
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Err(e))) => {
                    self.error.set(e);
                    return Poll::Ready(Err(()));
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct SerialId(Arc<AtomicUsize>);

impl Default for SerialId {
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn default() -> Self {
        SerialId(Arc::new(AtomicUsize::new(0)))
    }
}

impl SerialId {
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn get(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed) as u64
    }
}

/// Which outbound channel a message should travel on, and the backpressure
/// behavior to apply.
#[derive(Clone, Copy)]
enum SendChannel<'gate> {
    /// Unbounded control plane. Used for every command other than producer
    /// `Send` (Ping, Pong, Ack, Flow, Lookup, AuthResponse, Subscribe and
    /// its close, GetTopicsOfNamespace, etc.). Never blocks; only fails if
    /// the sink task has exited.
    Control,
    /// Bounded data plane: wait until there is room. Used by `Connection::send`
    /// when the caller opts into producer-side backpressure.
    DataBlocking,
    /// Bounded data plane: return `ConnectionError::SlowDown` if the channel
    /// is full. Used by `Connection::send` when the caller wants to react to
    /// backpressure rather than block.
    DataTrySend(Option<&'gate (dyn Fn() -> bool + Sync)>),
}

/// An owned type that can send messages like a connection
//#[derive(Clone)]
pub struct ConnectionSender<Exe: Executor> {
    connection_id: Uuid,
    data_tx: async_channel::Sender<OutboundWork>,
    control_tx: async_channel::Sender<OutboundWork>,
    registrations: mpsc::UnboundedSender<Registration>,
    receiver_shutdown: Option<oneshot::Sender<()>>,
    request_id: SerialId,
    error: SharedError,
    executor: Arc<Exe>,
    operation_timeout: Duration,
    closed_producers: ClosedProducers,
    frame_codec: FrameCodec,
    requests: Option<RequestSlots>,
    ping: Arc<PingSlot>,
}

impl<Exe: Executor> ConnectionSender<Exe> {
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn new(
        connection_id: Uuid,
        data_tx: async_channel::Sender<OutboundWork>,
        control_tx: async_channel::Sender<OutboundWork>,
        registrations: mpsc::UnboundedSender<Registration>,
        receiver_shutdown: oneshot::Sender<()>,
        request_id: SerialId,
        error: SharedError,
        executor: Arc<Exe>,
        operation_timeout: Duration,
        closed_producers: ClosedProducers,
        frame_codec: FrameCodec,
        requests: Option<RequestSlots>,
        ping: Arc<PingSlot>,
    ) -> ConnectionSender<Exe> {
        ConnectionSender {
            connection_id,
            data_tx,
            control_tx,
            registrations,
            receiver_shutdown: Some(receiver_shutdown),
            request_id,
            error,
            executor,
            operation_timeout,
            closed_producers,
            frame_codec,
            requests,
            ping,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub(crate) async fn send(
        &self,
        producer_id: u64,
        sequence_id: u64,
        message: OutboundPayload,
        block_if_queue_full: bool,
        permitted: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Result<
        impl Future<Output = Result<proto::CommandSendReceipt, ConnectionError>>,
        ConnectionError,
    > {
        let key = RequestKey::ProducerSend {
            producer_id,
            sequence_id,
        };
        let msg = messages::send(producer_id, sequence_id, message);
        let via = if block_if_queue_full {
            SendChannel::DataBlocking
        } else {
            SendChannel::DataTrySend(permitted)
        };
        self.send_message_non_blocking(
            msg,
            key,
            None,
            |command, _owner| command.send_receipt.take(),
            via,
        )
        .await
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub async fn send_ping(&self) -> Result<(), ConnectionError> {
        let response = self.ping.submit(&self.control_tx, || {
            self.executor.delay(self.operation_timeout)
        })?;
        match response.await {
            Ok(PingOutcome::Pong) => Ok(()),
            Ok(PingOutcome::TimedOut) => Err(ping::timeout_error()),
            Err(_) => Err(ConnectionError::Disconnected),
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub(crate) async fn lookup_topic<S: Into<String>>(
        &self,
        topic: S,
        authoritative: bool,
    ) -> Result<LookupTopicResponse, ConnectionError> {
        let request_id = self.request_id.get();
        let msg = messages::lookup_topic(topic.into(), authoritative, request_id);
        self.send_message(
            msg,
            RequestKey::RequestId(request_id),
            None,
            |command, owner| {
                command
                    .lookup_topic_response
                    .take()
                    .map(|response| LookupTopicResponse {
                        response,
                        _owner: owner.take(),
                    })
            },
        )
        .await
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub async fn lookup_partitioned_topic<S: Into<String>>(
        &self,
        topic: S,
    ) -> Result<proto::CommandPartitionedTopicMetadataResponse, ConnectionError> {
        let request_id = self.request_id.get();
        let msg = messages::lookup_partitioned_topic(topic.into(), request_id);
        self.send_message(
            msg,
            RequestKey::RequestId(request_id),
            None,
            |command, _owner| command.partition_metadata_response.take(),
        )
        .await
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub async fn get_consumer_stats(
        &self,
        consumer_id: u64,
    ) -> Result<proto::CommandConsumerStatsResponse, ConnectionError> {
        let request_id = self.request_id.get();
        let msg = messages::consumer_stats(request_id, consumer_id);
        self.send_message(
            msg,
            RequestKey::RequestId(request_id),
            None,
            |command, _owner| command.consumer_stats_response.take(),
        )
        .await
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub async fn get_last_message_id(
        &self,
        consumer_id: u64,
    ) -> Result<proto::CommandGetLastMessageIdResponse, ConnectionError> {
        let request_id = self.request_id.get();
        let msg = messages::get_last_message_id(consumer_id, request_id);
        self.send_message(
            msg,
            RequestKey::RequestId(request_id),
            None,
            |command, _owner| command.get_last_message_id_response.take(),
        )
        .await
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub(crate) async fn create_producer(
        &self,
        topic: String,
        producer_id: u64,
        producer_name: Option<String>,
        options: ProducerOptions,
    ) -> Result<ProducerSuccess, ConnectionError> {
        let request_id = self.request_id.get();
        let msg = messages::create_producer(topic, producer_name, producer_id, request_id, options);
        self.send_message(
            msg,
            RequestKey::RequestId(request_id),
            Some(RegistrationEffect::Producer { producer_id }),
            ProducerSuccess::take,
        )
        .await
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub(crate) async fn wait_for_exclusive_access(
        &self,
        request_id: u64,
    ) -> Result<ProducerSuccess, ConnectionError> {
        self.wait_exclusive_access(RequestKey::RequestId(request_id), ProducerSuccess::take)
            .await
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub async fn get_topics_of_namespace(
        &self,
        namespace: String,
        mode: proto::command_get_topics_of_namespace::Mode,
    ) -> Result<proto::CommandGetTopicsOfNamespaceResponse, ConnectionError> {
        let request_id = self.request_id.get();
        let msg = messages::get_topics_of_namespace(request_id, namespace, mode);
        self.send_message(
            msg,
            RequestKey::RequestId(request_id),
            None,
            |command, _owner| command.get_topics_of_namespace_response.take(),
        )
        .await
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub async fn close_producer(
        &self,
        producer_id: u64,
    ) -> Result<proto::CommandSuccess, ConnectionError> {
        let request_id = self.request_id.get();
        let msg = messages::close_producer(producer_id, request_id);
        self.send_message(
            msg,
            RequestKey::RequestId(request_id),
            None,
            |command, _owner| command.success.take(),
        )
        .await
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub(crate) async fn subscribe(
        &self,
        resolver: mpsc::Sender<InboundFrame>,
        topic: String,
        subscription: String,
        sub_type: SubType,
        consumer_id: u64,
        consumer_name: Option<String>,
        options: ConsumerOptions,
        proof: Option<Arc<AtomicBool>>,
    ) -> Result<proto::CommandSuccess, ConnectionError> {
        let request_id = self.request_id.get();
        let msg = messages::subscribe(
            topic,
            subscription,
            sub_type,
            consumer_id,
            request_id,
            consumer_name,
            options,
        );
        self.send_message(
            msg,
            RequestKey::RequestId(request_id),
            Some(RegistrationEffect::Consumer {
                consumer_id,
                resolver,
                proof,
            }),
            |command, _owner| command.success.take(),
        )
        .await
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub async fn send_flow(
        &self,
        consumer_id: u64,
        message_permits: u32,
    ) -> Result<(), ConnectionError> {
        self.control_tx
            .send(messages::flow(consumer_id, message_permits).into())
            .await?;
        Ok(())
    }

    /// Settle one complete entry on a tracked consumer. Only a matching,
    /// successful AckResponse proves the broker accepted the ACK.
    pub(crate) async fn confirm_entry(
        &self,
        consumer_id: u64,
        entry: proto::MessageIdData,
    ) -> Result<(), ConnectionError> {
        let request_id = self.request_id.get();
        let mut message = messages::ack(consumer_id, vec![entry], false);
        let ack = message
            .command
            .ack
            .as_mut()
            .ok_or_else(|| ConnectionError::Unexpected("missing ACK command".into()))?;
        ack.request_id = Some(request_id);
        let reply = self
            .send_message(
                message,
                RequestKey::RequestId(request_id),
                None,
                |command, _| command.ack_response.take(),
            )
            .await?;
        if reply.consumer_id != consumer_id
            || reply.request_id != Some(request_id)
            || reply.error.is_some()
        {
            return Err(ConnectionError::UnexpectedResponse(
                "mismatched or refused entry acknowledgement".into(),
            ));
        }
        Ok(())
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub async fn send_ack(
        &self,
        consumer_id: u64,
        message_ids: Vec<proto::MessageIdData>,
        cumulative: bool,
    ) -> Result<(), ConnectionError> {
        self.control_tx
            .send(messages::ack(consumer_id, message_ids, cumulative).into())
            .await?;
        Ok(())
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub async fn send_redeliver_unacknowleged_messages(
        &self,
        consumer_id: u64,
        message_ids: Vec<proto::MessageIdData>,
    ) -> Result<(), ConnectionError> {
        self.control_tx
            .send(messages::redeliver_unacknowleged_messages(consumer_id, message_ids).into())
            .await?;
        Ok(())
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub async fn close_consumer(
        &self,
        consumer_id: u64,
    ) -> Result<proto::CommandSuccess, ConnectionError> {
        self.close_consumer_with_proof(consumer_id, None).await
    }

    pub(crate) async fn close_consumer_with_proof(
        &self,
        consumer_id: u64,
        proof: Option<Arc<AtomicBool>>,
    ) -> Result<proto::CommandSuccess, ConnectionError> {
        let request_id = self.request_id.get();
        let msg = messages::close_consumer(consumer_id, request_id);
        self.send_message(
            msg,
            RequestKey::RequestId(request_id),
            Some(RegistrationEffect::RemoveConsumer { consumer_id, proof }),
            |command, _owner| command.success.take(),
        )
        .await
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub async fn seek(
        &self,
        consumer_id: u64,
        message_id: Option<MessageIdData>,
        timestamp: Option<u64>,
    ) -> Result<proto::CommandSuccess, ConnectionError> {
        let request_id = self.request_id.get();
        let msg = messages::seek(consumer_id, request_id, message_id, timestamp);
        self.send_message(
            msg,
            RequestKey::RequestId(request_id),
            None,
            |command, _owner| command.success.take(),
        )
        .await
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub async fn unsubscribe(
        &self,
        consumer_id: u64,
    ) -> Result<proto::CommandSuccess, ConnectionError> {
        let request_id = self.request_id.get();
        let msg = messages::unsubscribe(consumer_id, request_id);
        self.send_message(
            msg,
            RequestKey::RequestId(request_id),
            None,
            |command, _owner| command.success.take(),
        )
        .await
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    async fn send_message<R, F>(
        &self,
        msg: Message,
        key: RequestKey,
        effect: Option<RegistrationEffect>,
        extract: F,
    ) -> Result<R, ConnectionError>
    where
        F: FnOnce(&mut BaseCommand, &mut Option<Bytes>) -> Option<R> + 'static,
    {
        // Control has independent request admission and queue capacity, so data pressure
        // cannot consume its slots; control pressure remains observable and bounded.
        self.send_message_non_blocking(msg.into(), key, effect, extract, SendChannel::Control)
            .await?
            .await
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    async fn send_message_non_blocking<R, F>(
        &self,
        msg: OutboundFrame,
        key: RequestKey,
        effect: Option<RegistrationEffect>,
        extract: F,
        via: SendChannel<'_>,
    ) -> Result<impl Future<Output = Result<R, ConnectionError>>, ConnectionError>
    where
        F: FnOnce(&mut BaseCommand, &mut Option<Bytes>) -> Option<R> + 'static,
    {
        self.frame_codec.outgoing(msg.frame())?;
        let kind = if matches!(&via, SendChannel::Control) {
            RequestClass::Control
        } else {
            RequestClass::Data
        };
        let permit = self
            .requests
            .as_ref()
            .map(|slots| slots.acquire(kind))
            .transpose()?;
        let closes_producer = msg
            .command
            .close_producer
            .as_ref()
            .map(|command| command.producer_id);
        let (resolver, response) = oneshot::channel();
        trace!(
            "sending command type {} (key = {:?})",
            msg.command.r#type,
            key
        );

        let k = key.clone();
        let error = self.error.clone();
        let response = async move {
            response
                .await
                .map_err(|oneshot::Canceled| {
                    error!(
                        "response has been canceled (key = {:?}), we are disconnected",
                        k
                    );
                    error.set(ConnectionError::Disconnected);
                    ConnectionError::Disconnected
                })
                .map(move |response: NativeResponse| {
                    trace!("received native response for {k:?}");
                    response.extract(extract)
                })?
        };

        let subscribe_proof = match &effect {
            Some(RegistrationEffect::Consumer {
                proof: Some(proof), ..
            }) => Some(Arc::clone(proof)),
            _ => None,
        };
        let work = OutboundWork {
            frame: msg,
            registration: Some(Registration {
                key,
                resolver,
                permit,
                closes_producer,
                effect,
            }),
        };
        match via {
            SendChannel::Control => {
                if let Some(proof) = &subscribe_proof {
                    proof.store(false, Ordering::Release);
                }
                if let Err(error) = self.control_tx.try_send(work) {
                    if let Some(proof) = &subscribe_proof {
                        proof.store(true, Ordering::Release);
                    }
                    return Err(ConnectionError::from(error));
                }
            }
            SendChannel::DataBlocking => {
                self.data_tx.send(work).await.map_err(|e| {
                    warn!(
                        "connection {} disconnected when sending the message: {}",
                        self.connection_id, e
                    );
                    ConnectionError::Disconnected
                })?;
            }
            SendChannel::DataTrySend(permitted) => {
                // Check after all encoding and request admission, immediately before
                // the synchronous commit to the native transport queue.
                if permitted.is_some_and(|check| !check()) {
                    return Err(ConnectionError::Canceled);
                }
                self.data_tx.try_send(work).map_err(|e| {
                    if e.is_full() {
                        ConnectionError::SlowDown
                    } else {
                        warn!(
                            "connection {} disconnected when sending the message: {}",
                            self.connection_id, e
                        );
                        ConnectionError::Disconnected
                    }
                })?;
            }
        };

        let connection_id = self.connection_id;
        let error = self.error.clone();
        let delay_f = self.executor.delay(self.operation_timeout);
        trace!(
            "Create timeout futures with operation timeout at {:?}",
            self.operation_timeout
        );
        let fut = async move {
            pin_mut!(response);
            pin_mut!(delay_f);
            match select(response, delay_f).await {
                Either::Left((result, _)) => result,
                Either::Right(_) => {
                    warn!(
                        "connection {} timedout sending message to the Pulsar server",
                        connection_id
                    );
                    error.set(ConnectionError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            " connection {} timedout sending message to the Pulsar server",
                            connection_id
                        ),
                    )));
                    Err(ConnectionError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            " connection {} timedout sending message to the Pulsar server",
                            connection_id
                        ),
                    )))
                }
            }
        };

        Ok(fut)
    }

    /// wait for desired message(commandproducersuccess with ready field true)
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    async fn wait_exclusive_access<R, F>(
        &self,
        key: RequestKey,
        extract: F,
    ) -> Result<R, ConnectionError>
    where
        F: FnOnce(&mut BaseCommand, &mut Option<Bytes>) -> Option<R>,
    {
        let permit = self
            .requests
            .as_ref()
            .map(|slots| slots.acquire(RequestClass::Control))
            .transpose()?;
        let (resolver, response) = oneshot::channel();

        let k = key.clone();
        let response = async {
            response
                .await
                .map_err(|oneshot::Canceled| {
                    self.error.set(ConnectionError::Disconnected);
                    ConnectionError::Disconnected
                })
                .map(move |response: NativeResponse| {
                    trace!("received native response for {k:?}");
                    response.extract(extract)
                })?
        };

        match self.registrations.unbounded_send(Registration {
            key,
            resolver,
            permit,
            closes_producer: None,
            effect: None,
        }) {
            Ok(_) => {
                //there should be no timeout for this message
                pin_mut!(response);
                response.await
            }
            _ => Err(ConnectionError::Disconnected),
        }
    }

    pub(crate) async fn get_schema(
        &self,
        topic: &str,
        version: Option<Vec<u8>>,
    ) -> Result<proto::CommandGetSchemaResponse, ConnectionError> {
        let request_id = self.request_id.get();
        let msg = messages::get_schema(request_id, topic, version);
        self.send_message(
            msg,
            RequestKey::RequestId(request_id),
            None,
            |command, _owner| command.get_schema_response.take(),
        )
        .await
    }
}

pub struct Connection<Exe: Executor> {
    id: Uuid,
    route: Arc<BrokerRoute>,
    sender: ConnectionSender<Exe>,
}

impl<Exe: Executor> Connection<Exe> {
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub(crate) async fn new(
        route: Arc<BrokerRoute>,
        auth_data: Option<Arc<Mutex<Box<dyn crate::authentication::Authentication>>>>,
        certificate_chain: &[Certificate],
        allow_insecure_connection: bool,
        tls_hostname_verification_enabled: bool,
        connection_timeout: Duration,
        operation_timeout: Duration,
        outbound_channel_size: usize,
        max_frame_bytes: Option<usize>,
        request_limits: Option<RequestLimits>,
        executor: Arc<Exe>,
    ) -> Result<Connection<Exe>, ConnectionError> {
        let url = &route.address.url;
        if url.scheme() != "pulsar" && url.scheme() != "pulsar+ssl" {
            error!("invalid scheme: {}", url.scheme());
            return Err(ConnectionError::NotFound);
        }
        let hostname = url.host_str().ok_or(ConnectionError::NotFound)?;

        let tls = match url.scheme() {
            "pulsar" => false,
            "pulsar+ssl" => true,
            s => {
                error!("invalid scheme: {}", s);
                return Err(ConnectionError::NotFound);
            }
        };

        let dns_route = Arc::clone(&route);
        let addresses: Vec<SocketAddr> = match executor
            .spawn_blocking(move || {
                let url = &dns_route.address.url;
                url.socket_addrs(|| match url.scheme() {
                    "pulsar" => Some(6650),
                    "pulsar+ssl" => Some(6651),
                    _ => None,
                })
                .map_err(|e| {
                    error!("could not look up address: {:?}", e);
                    e
                })
                .ok()
                .map(|mut v| {
                    v.shuffle(&mut thread_rng());
                    v
                })
            })
            .await
        {
            Some(Some(addresses)) if !addresses.is_empty() => addresses,
            _ => return Err(ConnectionError::NotFound),
        };

        let id = Uuid::new_v4();
        let mut first_retryable_error = None;
        for address in addresses {
            debug!("Connecting to {}: {}, as {}", url, address, id);
            let sender = {
                let sender_prepare = Connection::prepare_stream(
                    id,
                    address,
                    hostname,
                    tls,
                    auth_data.clone(),
                    route.proxy_target(),
                    certificate_chain,
                    allow_insecure_connection,
                    tls_hostname_verification_enabled,
                    executor.clone(),
                    operation_timeout,
                    outbound_channel_size,
                    max_frame_bytes,
                    request_limits,
                );
                let delay_f = executor.delay(connection_timeout);

                pin_mut!(sender_prepare);
                pin_mut!(delay_f);

                match select(sender_prepare, delay_f).await {
                    Either::Left((Ok(res), _)) => res,
                    // Security and protocol refusal is terminal for this broker identity.
                    // Another DNS candidate must not erase it with a refused socket.
                    Either::Left((Err(err), _)) if !err.establish_retryable() => return Err(err),
                    Either::Left((Err(err), _)) => {
                        first_retryable_error.get_or_insert(err);
                        continue;
                    }
                    Either::Right(_) => {
                        first_retryable_error.get_or_insert(ConnectionError::Io(
                            std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "timeout connecting to the Pulsar server",
                            ),
                        ));
                        continue;
                    }
                }
            };

            return Ok(Connection { id, route, sender });
        }

        match first_retryable_error {
            Some(error) => Err(error),
            None => Err(ConnectionError::NotFound),
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    async fn prepare_auth_data(
        auth: Option<Arc<Mutex<Box<dyn crate::authentication::Authentication>>>>,
    ) -> Result<Option<Authentication>, ConnectionError> {
        match auth {
            Some(m_auth) => {
                let mut auth_guard = m_auth.lock().await;
                let name = auth_guard.auth_method_name();
                // wrap the future of auth_data() with Shared so that it implements Sync
                let data_fut = auth_guard.auth_data().shared();
                let data = data_fut.await?;
                Ok(Some(Authentication { name, data }))
            }
            None => Ok(None),
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    #[allow(unused_variables)] // allow_insecure_connection and tls_hostname_verification_enabled are native-tls only
    async fn prepare_stream(
        connection_id: Uuid,
        address: SocketAddr,
        hostname: &str,
        tls: bool,
        auth: Option<Arc<Mutex<Box<dyn crate::authentication::Authentication>>>>,
        proxy_to_broker_url: Option<&str>,
        certificate_chain: &[Certificate],
        allow_insecure_connection: bool,
        tls_hostname_verification_enabled: bool,
        executor: Arc<Exe>,
        operation_timeout: Duration,
        outbound_channel_size: usize,
        max_frame_bytes: Option<usize>,
        request_limits: Option<RequestLimits>,
    ) -> Result<ConnectionSender<Exe>, ConnectionError> {
        let codec = FrameCodec::new(max_frame_bytes, executor.payload_admission())?;
        match executor.kind() {
            #[cfg(feature = "tokio-runtime")]
            ExecutorKind::Tokio => {
                if tls {
                    let stream = tokio::net::TcpStream::connect(&address).await?;

                    let mut builder = native_tls::TlsConnector::builder();
                    for certificate in certificate_chain {
                        builder.add_root_certificate(certificate.clone());
                    }
                    builder.danger_accept_invalid_hostnames(
                        allow_insecure_connection || !tls_hostname_verification_enabled,
                    );
                    builder.danger_accept_invalid_certs(allow_insecure_connection);
                    let cx = builder.build()?;
                    let cx = tokio_native_tls::TlsConnector::from(cx);
                    let stream = cx.connect(hostname, stream).await?;
                    let stream = codec.into_tokio_framed(stream)?;

                    Connection::connect(
                        connection_id,
                        stream,
                        auth,
                        proxy_to_broker_url,
                        executor,
                        operation_timeout,
                        outbound_channel_size,
                        max_frame_bytes,
                        request_limits,
                    )
                    .await
                } else {
                    let stream = tokio::net::TcpStream::connect(&address).await?;
                    let stream = codec.into_tokio_framed(stream)?;

                    Connection::connect(
                        connection_id,
                        stream,
                        auth,
                        proxy_to_broker_url,
                        executor,
                        operation_timeout,
                        outbound_channel_size,
                        max_frame_bytes,
                        request_limits,
                    )
                    .await
                }
            }
            #[cfg(all(
                feature = "tokio-rustls-runtime-aws-lc-rs",
                not(feature = "tokio-runtime")
            ))]
            ExecutorKind::Tokio => {
                if tls {
                    let stream = tokio::net::TcpStream::connect(&address).await?;
                    let mut root_store = rustls::RootCertStore::empty();

                    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                    for certificate in certificate_chain {
                        root_store.add(certificate.clone())?;
                    }

                    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
                        rustls::crypto::aws_lc_rs::default_provider(),
                    ))
                    .with_safe_default_protocol_versions()?
                    .with_root_certificates(root_store)
                    .with_no_client_auth();

                    let cx = tokio_rustls::TlsConnector::from(Arc::new(config));
                    let stream = cx
                        .connect(
                            rustls::pki_types::ServerName::try_from(hostname)?.to_owned(),
                            stream,
                        )
                        .await?;
                    let stream = codec.into_tokio_framed(stream)?;

                    Connection::connect(
                        connection_id,
                        stream,
                        auth,
                        proxy_to_broker_url,
                        executor,
                        operation_timeout,
                        outbound_channel_size,
                        max_frame_bytes,
                        request_limits,
                    )
                    .await
                } else {
                    let stream = tokio::net::TcpStream::connect(&address).await?;
                    let stream = codec.into_tokio_framed(stream)?;

                    Connection::connect(
                        connection_id,
                        stream,
                        auth,
                        proxy_to_broker_url,
                        executor,
                        operation_timeout,
                        outbound_channel_size,
                        max_frame_bytes,
                        request_limits,
                    )
                    .await
                }
            }
            #[cfg(all(
                not(feature = "tokio-runtime"),
                not(feature = "tokio-rustls-runtime-aws-lc-rs"),
            ))]
            ExecutorKind::Tokio => {
                unimplemented!("the tokio-runtime cargo feature is not active");
            }
            #[cfg(feature = "async-std-runtime")]
            ExecutorKind::AsyncStd => {
                if tls {
                    let stream = async_std::net::TcpStream::connect(&address).await?;
                    let mut connector = async_native_tls::TlsConnector::new();
                    for certificate in certificate_chain {
                        connector = connector.add_root_certificate(certificate.clone());
                    }
                    connector = connector.danger_accept_invalid_hostnames(
                        allow_insecure_connection || !tls_hostname_verification_enabled,
                    );
                    connector = connector.danger_accept_invalid_certs(allow_insecure_connection);
                    let stream = connector
                        .connect(hostname, stream)
                        .await
                        .map(|stream| asynchronous_codec::Framed::new(stream, codec))?;

                    Connection::connect(
                        connection_id,
                        stream,
                        auth,
                        proxy_to_broker_url,
                        executor,
                        operation_timeout,
                        outbound_channel_size,
                        max_frame_bytes,
                        request_limits,
                    )
                    .await
                } else {
                    let stream = async_std::net::TcpStream::connect(&address)
                        .await
                        .map(|stream| asynchronous_codec::Framed::new(stream, codec))?;

                    Connection::connect(
                        connection_id,
                        stream,
                        auth,
                        proxy_to_broker_url,
                        executor,
                        operation_timeout,
                        outbound_channel_size,
                        max_frame_bytes,
                        request_limits,
                    )
                    .await
                }
            }
            #[cfg(all(
                feature = "async-std-rustls-runtime-aws-lc-rs",
                not(feature = "async-std-runtime")
            ))]
            #[allow(deprecated)]
            ExecutorKind::AsyncStd => {
                if tls {
                    let stream = async_std::net::TcpStream::connect(&address).await?;
                    let mut root_store = rustls::RootCertStore::empty();

                    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                    for certificate in certificate_chain {
                        root_store.add(certificate.clone())?;
                    }

                    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
                        rustls::crypto::aws_lc_rs::default_provider(),
                    ))
                    .with_safe_default_protocol_versions()?
                    .with_root_certificates(root_store)
                    .with_no_client_auth();

                    let connector = futures_rustls::TlsConnector::from(Arc::new(config));
                    let stream = connector
                        .connect(
                            rustls::pki_types::ServerName::try_from(hostname)?.to_owned(),
                            stream,
                        )
                        .await
                        .map(|stream| asynchronous_codec::Framed::new(stream, codec))?;

                    Connection::connect(
                        connection_id,
                        stream,
                        auth,
                        proxy_to_broker_url,
                        executor,
                        operation_timeout,
                        outbound_channel_size,
                        max_frame_bytes,
                        request_limits,
                    )
                    .await
                } else {
                    let stream = async_std::net::TcpStream::connect(&address)
                        .await
                        .map(|stream| asynchronous_codec::Framed::new(stream, codec))?;

                    Connection::connect(
                        connection_id,
                        stream,
                        auth,
                        proxy_to_broker_url,
                        executor,
                        operation_timeout,
                        outbound_channel_size,
                        max_frame_bytes,
                        request_limits,
                    )
                    .await
                }
            }
            #[cfg(all(
                not(feature = "async-std-runtime"),
                not(feature = "async-std-rustls-runtime-aws-lc-rs"),
            ))]
            ExecutorKind::AsyncStd => {
                unimplemented!("the async-std-runtime cargo feature is not active");
            }
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    async fn connect<S>(
        connection_id: Uuid,
        mut stream: S,
        auth: Option<Arc<Mutex<Box<dyn crate::authentication::Authentication>>>>,
        proxy_to_broker_url: Option<&str>,
        executor: Arc<Exe>,
        operation_timeout: Duration,
        outbound_channel_size: usize,
        max_frame_bytes: Option<usize>,
        request_limits: Option<RequestLimits>,
    ) -> Result<ConnectionSender<Exe>, ConnectionError>
    where
        S: Stream<Item = Result<InboundFrame, ConnectionError>>,
        S: Sink<OutboundFrame, Error = ConnectionError>,
        S: Send + std::marker::Unpin + 'static,
    {
        let frame_codec = FrameCodec::new(max_frame_bytes, None)?;
        let auth_data = Self::prepare_auth_data(auth.clone()).await?;
        {
            let owner = admit_metadata(executor.payload_admission().as_ref(), || {
                Some(proxy_to_broker_url.map_or(0, str::len))
            })?;
            let msg = OutboundFrame::from(messages::connect(
                auth_data,
                proxy_to_broker_url.map(str::to_owned),
            ));
            frame_codec.outgoing(msg.frame())?;
            trace!("sending Pulsar CONNECT");
            stream.send(msg).await?;
            drop(owner);
        }

        match stream.next().await {
            Some(Ok(frame)) => frame.with_message(|message, _owner| match message.command.error {
                Some(error) => Err(ConnectionError::PulsarError(
                    crate::error::server_error(error.error),
                    Some(error.message),
                )),
                None if message.command.connected.is_some() => Ok(()),
                None => Err(ConnectionError::Unexpected(format!(
                    "Unexpected message from pulsar: {:?}",
                    message.command
                ))),
            }),
            Some(Err(error)) => Err(error),
            None => Err(ConnectionError::Disconnected),
        }?;

        let (mut sink, stream) = stream.split();
        // Data plane: bounded so that producer Send commands experience natural
        // backpressure when the broker can't keep up.
        let (data_tx, data_rx) = async_channel::bounded(outbound_channel_size);
        // The configured control queue stays independent from producer data backpressure.
        let (control_tx, control_rx) = match request_limits {
            Some(limits) => async_channel::bounded(limits.control_messages),
            None => async_channel::unbounded(),
        };
        let (registrations_tx, registrations_rx) = mpsc::unbounded();
        let error = SharedError::new();
        let (receiver_shutdown_tx, receiver_shutdown_rx) = oneshot::channel();
        let (auth_challenge_tx, auth_challenge_rx) = match request_limits {
            Some(limits) => async_channel::bounded(limits.control_messages),
            None => async_channel::unbounded(),
        };
        if auth.is_none() {
            auth_challenge_rx.close();
        }
        let (receiver_alive, receiver_retired) = oneshot::channel::<()>();
        let receiver_retired = receiver_retired.shared();
        let closed_producers = ClosedProducers::default();

        let mut receiver = Receiver::new(
            stream,
            control_tx.clone(),
            error.clone(),
            registrations_rx,
            receiver_shutdown_rx,
            auth_challenge_tx,
            closed_producers.clone(),
            request_limits,
        );
        receiver.standalone_retired_limit = outbound_channel_size;
        let ping = Arc::clone(&receiver.ping);
        if executor
            .spawn(Box::pin(async move {
                let _ = receiver.await;
                // Dropping the sender also signals cancellation if this task is aborted.
                drop(receiver_alive);
            }))
            .is_err()
        {
            error!("the executor could not spawn the Receiver future");
            return Err(ConnectionError::Shutdown);
        }

        let err = error.clone();
        let writer_registrations = registrations_tx.clone();
        let writer_retired = receiver_retired.clone();
        let queues = OutboundQueues {
            data: data_rx,
            control: control_rx,
            ping: Arc::clone(&ping),
        };
        let res = executor.spawn(Box::pin(async move {
            let write = async move {
                let writer_queues = queues;
                loop {
                    // Drain the control plane ahead of the data plane so that broker
                    // keepalive pongs and other RPCs are flushed promptly even when
                    // producer fan-in has saturated the data channel.
                    let work = futures::select_biased! {
                        msg = writer_queues.control.recv().fuse() => match msg {
                            Ok(msg) => msg,
                            Err(_) => break,
                        },
                        msg = writer_queues.data.recv().fuse() => match msg {
                            Ok(msg) => msg,
                            Err(_) => break,
                        },
                    };
                    if work.frame.command.ping.is_some() && !writer_queues.ping.start_write() {
                        continue;
                    }
                    if let Some(registration) = work.registration {
                        if writer_registrations.unbounded_send(registration).is_err() {
                            break;
                        }
                    }
                    if let Err(e) = sink.send(work.frame).await {
                        err.set(e);
                        break;
                    }
                }
            };
            pin_mut!(writer_retired, write);
            let _ = select(writer_retired, write).await;
        }));
        if res.is_err() {
            error!("the executor could not spawn the Receiver future");
            return Err(ConnectionError::Shutdown);
        }

        if auth.is_some() {
            let auth_challenge_res = executor.spawn({
                let err = error.clone();
                let control_tx = control_tx.clone();
                let auth = auth.clone();
                Box::pin(async move {
                    let refresh = async move {
                        while let Ok(()) = auth_challenge_rx.recv().await {
                            // Receiver retirement closes the queue. Its buffered
                            // notifications cannot start fresh authentication work.
                            if auth_challenge_rx.is_closed() {
                                break;
                            }
                            let auth_data = match Self::prepare_auth_data(auth.clone()).await {
                                Ok(Some(auth_data)) => auth_data,
                                Ok(None) => continue,
                                Err(error) => {
                                    err.set(error);
                                    break;
                                }
                            };
                            if auth_challenge_rx.is_closed()
                                || control_tx
                                    .send(messages::auth_response(auth_data).into())
                                    .await
                                    .is_err()
                            {
                                break;
                            }
                        }
                    };
                    // The receiving task owns the connection lifetime, including
                    // an authentication refresh blocked in the provider.
                    pin_mut!(receiver_retired, refresh);
                    let _ = select(receiver_retired, refresh).await;
                })
            });
            if auth_challenge_res.is_err() {
                error!("the executor could not spawn the auth_challenge future");
                return Err(ConnectionError::Shutdown);
            }
        }

        let sender = ConnectionSender::new(
            connection_id,
            data_tx,
            control_tx,
            registrations_tx,
            receiver_shutdown_tx,
            SerialId::new(),
            error,
            executor.clone(),
            operation_timeout,
            closed_producers,
            frame_codec,
            request_limits.map(RequestSlots::new),
            ping,
        );

        Ok(sender)
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn id(&self) -> Uuid {
        self.id
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn error(&self) -> Option<ConnectionError> {
        self.sender.error.remove()
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn is_valid(&self) -> bool {
        !self.sender.error.is_set()
    }

    /// Whether this producer requires recovery on this connection.
    /// A persistence retry signal is not evidence of confirmed closure.
    pub fn is_producer_closed(&self, producer_id: u64) -> bool {
        self.sender
            .closed_producers
            .lock()
            .contains_key(&producer_id)
    }

    /// Only an explicit broker CloseProducer on this exact connection confirms closure.
    /// PersistenceError requires retry and must never become closure evidence.
    pub(crate) fn is_producer_close_confirmed(&self, producer_id: u64) -> bool {
        self.sender.closed_producers.lock().get(&producer_id)
            == Some(&ProducerClosure::BrokerConfirmed)
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn url(&self) -> &Url {
        &self.route.address.url
    }

    pub(crate) fn route(&self) -> &Arc<BrokerRoute> {
        &self.route
    }

    /// Chain to send a message, e.g. conn.sender().send_ping()
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn sender(&self) -> &ConnectionSender<Exe> {
        &self.sender
    }
}

impl<Exe: Executor> Drop for Connection<Exe> {
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn drop(&mut self) {
        debug!("dropping connection {} for {}", self.id, self.url());
        if let Some(shutdown) = self.sender.receiver_shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

pub(crate) mod messages {
    use chrono::Utc;
    use proto::MessageIdData;

    use crate::{
        connection::Authentication,
        consumer::ConsumerOptions,
        message::{
            proto::{self, base_command::Type as CommandType, command_subscribe::SubType},
            Message, OutboundFrame, OutboundPayload,
        },
        producer::ProducerOptions,
    };

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn connect(auth: Option<Authentication>, proxy_to_broker_url: Option<String>) -> Message {
        let supports_auth_refresh = auth.is_some();
        let (auth_method_name, auth_data) = match auth {
            Some(auth) => (Some(auth.name), Some(auth.data)),
            None => (None, None),
        };

        Message {
            command: proto::BaseCommand {
                r#type: CommandType::Connect as i32,
                connect: Some(proto::CommandConnect {
                    auth_method_name,
                    auth_data,
                    proxy_to_broker_url,
                    client_version: proto::client_version(),
                    protocol_version: Some(proto::ProtocolVersion::V14 as i32),
                    feature_flags: Some(proto::FeatureFlags {
                        supports_auth_refresh: Some(supports_auth_refresh),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn ping() -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::Ping as i32,
                ping: Some(proto::CommandPing {}),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn pong() -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::Pong as i32,
                pong: Some(proto::CommandPong {}),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn create_producer(
        topic: String,
        producer_name: Option<String>,
        producer_id: u64,
        request_id: u64,
        options: ProducerOptions,
    ) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::Producer as i32,
                producer: Some(proto::CommandProducer {
                    topic,
                    producer_id,
                    request_id,
                    producer_name,
                    encrypted: options.encrypted,
                    metadata: options
                        .metadata
                        .iter()
                        .map(|(k, v)| proto::KeyValue {
                            key: k.clone(),
                            value: v.clone(),
                        })
                        .collect(),
                    schema: options.schema,
                    producer_access_mode: options.access_mode,
                    ..Default::default()
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn get_topics_of_namespace(
        request_id: u64,
        namespace: String,
        mode: proto::command_get_topics_of_namespace::Mode,
    ) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::GetTopicsOfNamespace as i32,
                get_topics_of_namespace: Some(proto::CommandGetTopicsOfNamespace {
                    request_id,
                    namespace,
                    mode: Some(mode as i32),
                    ..Default::default()
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn get_schema(request_id: u64, topic: &str, version: Option<Vec<u8>>) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::GetSchema as i32,
                get_schema: Some(proto::CommandGetSchema {
                    request_id,
                    topic: topic.to_string(),
                    schema_version: version,
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub(crate) fn send(
        producer_id: u64,
        sequence_id: u64,
        mut payload: OutboundPayload,
    ) -> OutboundFrame {
        payload.metadata.sequence_id = sequence_id;
        payload.metadata.publish_time = Utc::now().timestamp_millis() as u64;
        OutboundFrame {
            command: proto::BaseCommand {
                r#type: CommandType::Send as i32,
                send: Some(proto::CommandSend {
                    producer_id,
                    sequence_id,
                    num_messages: payload.metadata.num_messages_in_batch,
                    ..Default::default()
                }),
                ..Default::default()
            },
            payload: Some(payload),
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn lookup_topic(topic: String, authoritative: bool, request_id: u64) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::Lookup as i32,
                lookup_topic: Some(proto::CommandLookupTopic {
                    topic,
                    request_id,
                    authoritative: Some(authoritative),
                    ..Default::default()
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn lookup_partitioned_topic(topic: String, request_id: u64) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::PartitionedMetadata as i32,
                partition_metadata: Some(proto::CommandPartitionedTopicMetadata {
                    topic,
                    request_id,
                    ..Default::default()
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn consumer_stats(request_id: u64, consumer_id: u64) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::ConsumerStats as i32,
                consumer_stats: Some(proto::CommandConsumerStats {
                    request_id,
                    consumer_id,
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn get_last_message_id(consumer_id: u64, request_id: u64) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::GetLastMessageId as i32,
                get_last_message_id: Some(proto::CommandGetLastMessageId {
                    consumer_id,
                    request_id,
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn close_producer(producer_id: u64, request_id: u64) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::CloseProducer as i32,
                close_producer: Some(proto::CommandCloseProducer {
                    producer_id,
                    request_id,
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn subscribe(
        topic: String,
        subscription: String,
        sub_type: SubType,
        consumer_id: u64,
        request_id: u64,
        consumer_name: Option<String>,
        options: ConsumerOptions,
    ) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::Subscribe as i32,
                subscribe: Some(proto::CommandSubscribe {
                    topic,
                    subscription,
                    sub_type: sub_type as i32,
                    consumer_id,
                    request_id,
                    consumer_name,
                    priority_level: options.priority_level,
                    durable: options.durable,
                    metadata: options
                        .metadata
                        .iter()
                        .map(|(k, v)| proto::KeyValue {
                            key: k.clone(),
                            value: v.clone(),
                        })
                        .collect(),
                    read_compacted: Some(options.read_compacted.unwrap_or(false)),
                    initial_position: Some(options.initial_position.into()),
                    schema: options.schema,
                    start_message_id: options.start_message_id,
                    ..Default::default()
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn flow(consumer_id: u64, message_permits: u32) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::Flow as i32,
                flow: Some(proto::CommandFlow {
                    consumer_id,
                    message_permits,
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn ack(
        consumer_id: u64,
        message_id: Vec<proto::MessageIdData>,
        cumulative: bool,
    ) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::Ack as i32,
                ack: Some(proto::CommandAck {
                    consumer_id,
                    ack_type: if cumulative {
                        proto::command_ack::AckType::Cumulative as i32
                    } else {
                        proto::command_ack::AckType::Individual as i32
                    },
                    message_id,
                    validation_error: None,
                    properties: Vec::new(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn redeliver_unacknowleged_messages(
        consumer_id: u64,
        message_ids: Vec<proto::MessageIdData>,
    ) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::RedeliverUnacknowledgedMessages as i32,
                redeliver_unacknowledged_messages: Some(
                    proto::CommandRedeliverUnacknowledgedMessages {
                        consumer_id,
                        message_ids,
                        ..Default::default()
                    },
                ),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn close_consumer(consumer_id: u64, request_id: u64) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::CloseConsumer as i32,
                close_consumer: Some(proto::CommandCloseConsumer {
                    consumer_id,
                    request_id,
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn seek(
        consumer_id: u64,
        request_id: u64,
        message_id: Option<MessageIdData>,
        message_publish_time: Option<u64>,
    ) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::Seek as i32,
                seek: Some(proto::CommandSeek {
                    consumer_id,
                    request_id,
                    message_id,
                    message_publish_time,
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub fn unsubscribe(consumer_id: u64, request_id: u64) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::Unsubscribe as i32,
                unsubscribe: Some(proto::CommandUnsubscribe {
                    consumer_id,
                    request_id,
                }),
                ..Default::default()
            },
            payload: None,
        }
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    /// Answer a broker challenge; authentication refresh has no generic success receipt.
    pub fn auth_response(auth: Authentication) -> Message {
        Message {
            command: proto::BaseCommand {
                r#type: CommandType::AuthResponse as i32,
                auth_response: Some(proto::CommandAuthResponse {
                    client_version: Some(proto::client_version()),
                    protocol_version: Some(proto::ProtocolVersion::V14 as i32),
                    response: Some(proto::AuthData {
                        auth_method_name: Some(auth.name),
                        auth_data: Some(auth.data),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            payload: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use async_trait::async_trait;
    use futures::{
        channel::{mpsc, oneshot},
        lock::Mutex,
        stream::StreamExt,
        SinkExt,
    };
    use tokio::{net::TcpListener, sync::RwLock};
    use uuid::Uuid;

    use super::{Connection, NativeResponse, ProducerClosure, Receiver, Registration, RequestKey};
    #[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs",))]
    use crate::TokioExecutor;
    use crate::{
        authentication::Authentication,
        error::{AuthenticationError, ConnectionError, SharedError},
        message::{BaseCommand, Codec, Message},
        proto::{AuthData, CommandAuthChallenge, CommandAuthResponse, CommandConnected},
    };

    #[test]
    fn terminal_transport_keeps_a_decoded_receipt_for_its_queued_registration(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for transport_error in [false, true] {
            let (registrations, registration_rx) = mpsc::unbounded();
            let (resolver, mut response) = oneshot::channel();
            let mut registration = Some(Registration {
                key: RequestKey::ProducerSend {
                    producer_id: 11,
                    sequence_id: 7,
                },
                resolver,
                permit: None,
                closes_producer: None,
                effect: None,
            });
            // Model the registration arriving after Receiver's initial queue poll,
            // but before a valid decoded receipt and terminal transport are consumed.
            let inbound = futures::stream::poll_fn(move |_| {
                if let Some(registration) = registration.take() {
                    if registrations.unbounded_send(registration).is_err() {
                        return std::task::Poll::Ready(Some(Err(ConnectionError::Disconnected)));
                    }
                    return std::task::Poll::Ready(Some(Ok(Message {
                        command: BaseCommand {
                            r#type: crate::proto::base_command::Type::SendReceipt as i32,
                            send_receipt: Some(crate::proto::CommandSendReceipt {
                                producer_id: 11,
                                sequence_id: 7,
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        payload: None,
                    })));
                }
                std::task::Poll::Ready(if transport_error {
                    Some(Err(ConnectionError::Disconnected))
                } else {
                    None
                })
            });
            let (outbound, _outbound_rx) = async_channel::bounded(1);
            let (_shutdown, shutdown_rx) = oneshot::channel();
            let (auth, _auth_rx) = async_channel::unbounded();
            let receiver = Receiver::new(
                inbound,
                outbound,
                SharedError::new(),
                registration_rx,
                shutdown_rx,
                auth,
                super::ClosedProducers::default(),
                None,
            );
            assert_eq!(futures::executor::block_on(receiver), Err(()));
            let NativeResponse::Frame(decoded) = response
                .try_recv()?
                .ok_or("decoded broker receipt was lost at EOF")?
            else {
                return Err("expected a broker receipt frame".into());
            };
            let receipt = decoded
                .message
                .command
                .send_receipt
                .ok_or("wrong correlated response")?;
            assert_eq!((receipt.producer_id, receipt.sequence_id), (11, 7));
        }
        Ok(())
    }

    #[test]
    fn disconnected_consumer_retirement_preserves_following_correlated_receipt(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for close_notice in [false, true] {
            let (registrations, registration_rx) = mpsc::unbounded();
            let (consumer, consumer_rx) = mpsc::channel(1);
            drop(consumer_rx);
            let (resolver, mut response) = oneshot::channel();
            registrations
                .unbounded_send(Registration {
                    key: RequestKey::ProducerSend {
                        producer_id: 11,
                        sequence_id: 7,
                    },
                    resolver,
                    permit: None,
                    closes_producer: None,
                    effect: None,
                })
                .map_err(|_| "fixture request registration failed")?;
            let command = if close_notice {
                BaseCommand {
                    r#type: crate::proto::base_command::Type::CloseConsumer as i32,
                    close_consumer: Some(crate::proto::CommandCloseConsumer {
                        consumer_id: 17,
                        request_id: 99,
                    }),
                    ..Default::default()
                }
            } else {
                BaseCommand {
                    r#type: crate::proto::base_command::Type::Message as i32,
                    message: Some(crate::proto::CommandMessage {
                        consumer_id: 17,
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            };
            let receipt = Message {
                command: BaseCommand {
                    r#type: crate::proto::base_command::Type::SendReceipt as i32,
                    send_receipt: Some(crate::proto::CommandSendReceipt {
                        producer_id: 11,
                        sequence_id: 7,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                payload: None,
            };
            let inbound = futures::stream::iter([
                Ok(Message {
                    command,
                    payload: None,
                }),
                Ok(receipt),
            ]);
            let (outbound, _outbound_rx) = async_channel::bounded(1);
            let (_shutdown, shutdown_rx) = oneshot::channel();
            let (auth, _auth_rx) = async_channel::unbounded();
            let mut receiver = Receiver::new(
                inbound,
                outbound,
                SharedError::new(),
                registration_rx,
                shutdown_rx,
                auth,
                super::ClosedProducers::default(),
                None,
            );
            receiver.consumers.insert(
                17,
                super::ConsumerIngress {
                    resolver: Some(consumer),
                    proof: None,
                    subscribe_request_id: None,
                },
            );
            assert_eq!(futures::executor::block_on(&mut receiver), Err(()));
            assert!(
                receiver.consumers.is_empty(),
                "closed route retained its sender"
            );
            let NativeResponse::Frame(response) =
                response.try_recv()?.ok_or("following receipt was lost")?
            else {
                return Err("expected a correlated response frame".into());
            };
            let receipt = response
                .message
                .command
                .send_receipt
                .ok_or("wrong response correlation")?;
            assert_eq!((receipt.producer_id, receipt.sequence_id), (11, 7));
        }
        Ok(())
    }

    #[tokio::test]
    #[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs",))]
    async fn receiver_auth_challenge_test() {
        let (message_tx, message_rx) = mpsc::unbounded();
        let (control_tx, _control_rx) = async_channel::unbounded();
        let (_registrations_tx, registrations_rx) = mpsc::unbounded();
        let error = SharedError::new();
        let (_receiver_shutdown_tx, receiver_shutdown_rx) = oneshot::channel();
        let (auth_challenge_tx, auth_challenge_rx) = async_channel::bounded(1);

        let _ = message_tx.unbounded_send(Ok(Message {
            command: BaseCommand {
                r#type: 36,
                auth_challenge: Some(CommandAuthChallenge {
                    ..Default::default()
                }),
                ..Default::default()
            },
            payload: None,
        }));

        tokio::spawn(Box::pin(Receiver::new(
            message_rx,
            control_tx,
            error.clone(),
            registrations_rx,
            receiver_shutdown_rx,
            auth_challenge_tx,
            Default::default(),
            None,
        )));

        if error.is_set() {
            panic!("{:?}", error.remove())
        }

        match tokio::time::timeout(Duration::from_secs(1), auth_challenge_rx.recv()).await {
            Ok(auth) => assert!(auth.is_ok()),
            _ => panic!("operation timeout"),
        };
    }

    #[tokio::test]
    #[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs",))]
    async fn receiver_routes_ping_to_control_channel() {
        let (message_tx, message_rx) = mpsc::unbounded();
        let (control_tx, control_rx) = async_channel::unbounded();
        let (_registrations_tx, registrations_rx) = mpsc::unbounded();
        let error = SharedError::new();
        let (_receiver_shutdown_tx, receiver_shutdown_rx) = oneshot::channel();
        let (auth_challenge_tx, _auth_challenge_rx) = async_channel::unbounded();

        message_tx
            .unbounded_send(Ok(super::messages::ping()))
            .unwrap();

        tokio::spawn(Box::pin(Receiver::new(
            message_rx,
            control_tx,
            error.clone(),
            registrations_rx,
            receiver_shutdown_rx,
            auth_challenge_tx,
            Default::default(),
            None,
        )));

        let pong = tokio::time::timeout(Duration::from_secs(1), control_rx.recv())
            .await
            .expect("timed out waiting for pong on control channel")
            .expect("control channel closed unexpectedly");

        assert!(
            pong.frame.command.pong.is_some(),
            "expected pong response on control channel, got {:?}",
            pong.frame.command
        );
        assert!(!error.is_set(), "receiver should not set error on ping");
    }

    #[tokio::test]
    #[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs",))]
    async fn receiver_fails_sends_of_producer_closed_by_broker() {
        let (message_tx, message_rx) = mpsc::unbounded();
        let (control_tx, _control_rx) = async_channel::unbounded();
        let (registrations_tx, registrations_rx) = mpsc::unbounded();
        let error = SharedError::new();
        let (_receiver_shutdown_tx, receiver_shutdown_rx) = oneshot::channel();
        let (auth_challenge_tx, _auth_challenge_rx) = async_channel::unbounded();
        let closed_producers = super::ClosedProducers::default();

        tokio::spawn(Box::pin(Receiver::new(
            message_rx,
            control_tx,
            error.clone(),
            registrations_rx,
            receiver_shutdown_rx,
            auth_challenge_tx,
            closed_producers.clone(),
            None,
        )));

        let send = |producer_id, sequence_id| {
            let (resolver, response) = oneshot::channel();
            let key = RequestKey::ProducerSend {
                producer_id,
                sequence_id,
            };
            registrations_tx
                .unbounded_send(Registration {
                    key,
                    resolver,
                    permit: None,
                    closes_producer: None,
                    effect: None,
                })
                .unwrap();
            response
        };
        let wait = Duration::from_millis(200);
        let pending = send(1, 0);
        let other_producer = send(2, 0);

        // the broker sends request_id -1 when it closes a producer
        message_tx
            .unbounded_send(Ok(super::messages::close_producer(1, u64::MAX)))
            .unwrap();

        let msg = tokio::time::timeout(wait, pending).await.unwrap().unwrap();
        assert!(matches!(
            msg,
            NativeResponse::ProducerTerminal {
                producer_id: 1,
                closure: ProducerClosure::BrokerConfirmed,
            }
        ));
        assert!(closed_producers.lock().contains_key(&1));
        // a send registered after the close does not wait for a receipt either
        tokio::time::timeout(wait, send(1, 1))
            .await
            .unwrap()
            .unwrap();
        assert!(tokio::time::timeout(wait, other_producer).await.is_err());

        // re-creating the producer forgets the close
        let (resolver, _created) = oneshot::channel();
        registrations_tx
            .unbounded_send(Registration {
                key: RequestKey::RequestId(9),
                resolver,
                permit: None,
                closes_producer: None,
                effect: Some(super::RegistrationEffect::Producer { producer_id: 1 }),
            })
            .unwrap();
        assert!(tokio::time::timeout(wait, send(1, 2)).await.is_err());
        assert!(!closed_producers.lock().contains_key(&1));
        assert!(!error.is_set());
    }

    #[tokio::test]
    #[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs"))]
    async fn concurrent_ping_observers_share_one_wire_probe_and_abandoned_probe_expires(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use futures::FutureExt;

        let wait = Duration::from_secs(3);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let socket = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
        let stream = super::FrameCodec::new(None, None)?.into_tokio_framed(socket)?;
        let (socket, _) = listener.accept().await?;
        let mut peer = tokio_util::codec::Framed::new(socket, Codec);
        peer.send(Message {
            command: BaseCommand {
                connected: Some(CommandConnected::default()),
                ..Default::default()
            },
            payload: None,
        })
        .await?;
        let connection = tokio::time::timeout(
            wait,
            Connection::connect(
                Uuid::new_v4(),
                stream,
                None,
                None,
                TokioExecutor.into(),
                Duration::from_secs(1),
                2,
                None,
                Some(crate::RequestLimits::new(2, 2, 2)?),
            ),
        )
        .await??;
        let handshake = tokio::time::timeout(wait, peer.next())
            .await?
            .ok_or("missing CONNECT")??;
        assert!(handshake.command.connect.is_some());

        let mut first = Box::pin(connection.send_ping());
        assert!(first.as_mut().now_or_never().is_none());
        let request = tokio::time::timeout(wait, peer.next())
            .await?
            .ok_or("missing first PING")??;
        assert!(request.command.ping.is_some());

        let mut second = Box::pin(connection.send_ping());
        assert!(second.as_mut().now_or_never().is_none());
        drop(first);
        assert!(
            tokio::time::timeout(Duration::from_millis(40), peer.next())
                .await
                .is_err(),
            "concurrent observers must emit one physical PING"
        );
        peer.send(super::messages::pong()).await?;
        tokio::time::timeout(wait, second).await??;

        let mut abandoned = Box::pin(connection.send_ping());
        assert!(abandoned.as_mut().now_or_never().is_none());
        let request = tokio::time::timeout(wait, peer.next())
            .await?
            .ok_or("missing new PING")??;
        assert!(request.command.ping.is_some());
        drop(abandoned);
        tokio::time::timeout(wait, async {
            while !connection.error.is_set() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(matches!(
            connection.error.remove(),
            Some(ConnectionError::Io(error)) if error.kind() == std::io::ErrorKind::TimedOut
        ));
        assert!(matches!(
            connection.send_ping().await,
            Err(ConnectionError::Disconnected)
        ));
        Ok(())
    }

    #[tokio::test]
    #[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs"))]
    async fn broker_persistence_fanout_keeps_retry_identity_without_copying_wire_details(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let wait = Duration::from_secs(3);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let socket = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
        let stream = super::FrameCodec::new(None, None)?.into_tokio_framed(socket)?;
        let (socket, _) = listener.accept().await?;
        let mut peer = tokio_util::codec::Framed::new(socket, Codec);
        peer.send(Message {
            command: BaseCommand {
                connected: Some(CommandConnected::default()),
                ..Default::default()
            },
            payload: None,
        })
        .await?;
        let connection = tokio::time::timeout(
            wait,
            Connection::connect(
                Uuid::new_v4(),
                stream,
                None,
                None,
                TokioExecutor.into(),
                wait,
                2,
                None,
                Some(crate::RequestLimits::new(2, 2, 2)?),
            ),
        )
        .await??;
        let handshake = tokio::time::timeout(wait, peer.next())
            .await?
            .ok_or("missing CONNECT")??;
        assert!(handshake.command.connect.is_some());

        let payload = || {
            super::OutboundPayload::new(
                crate::message::Metadata {
                    producer_name: "fixture".into(),
                    ..Default::default()
                },
                b"data".to_vec(),
                None,
            )
        };
        let first = connection.send(7, 1, payload(), false).await?;
        let second = connection.send(7, 2, payload(), false).await?;
        for sequence in [1, 2] {
            let sent = tokio::time::timeout(wait, peer.next())
                .await?
                .ok_or("missing producer SEND")??;
            let sent = sent.command.send.ok_or("expected producer SEND")?;
            assert_eq!((sent.producer_id, sent.sequence_id), (7, sequence));
        }
        let persistence = || Message {
            command: BaseCommand {
                r#type: crate::proto::base_command::Type::SendError as i32,
                send_error: Some(crate::proto::CommandSendError {
                    producer_id: 7,
                    sequence_id: 1,
                    error: crate::proto::ServerError::PersistenceError as i32,
                    message: "broker fixture detail".repeat(256),
                }),
                ..Default::default()
            },
            payload: None,
        };
        peer.send(persistence()).await?;
        for pending in [first, second] {
            let Err(ConnectionError::UnexpectedResponse(detail)) =
                tokio::time::timeout(wait, pending).await?
            else {
                return Err("expected a typed terminal send error".into());
            };
            assert!(
                detail.len() < 128 && detail.contains("persistence"),
                "terminal fanout must not copy the broker's wire detail into every response"
            );
        }
        assert_eq!(
            connection.closed_producers.lock().get(&7),
            Some(&super::ProducerClosure::RetryRequired)
        );

        peer.send(super::messages::close_producer(7, u64::MAX))
            .await?;
        peer.send(persistence()).await?;
        peer.send(super::messages::ping()).await?;
        let pong = tokio::time::timeout(wait, peer.next())
            .await?
            .ok_or("missing PONG after terminal notifications")??;
        assert!(pong.command.pong.is_some());
        assert_eq!(
            connection.closed_producers.lock().get(&7),
            Some(&super::ProducerClosure::BrokerConfirmed)
        );
        Ok(())
    }

    struct StalledRefresh {
        started: oneshot::Sender<()>,
        retired: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    }

    struct StalledAuthentication {
        connected: bool,
        refresh: Option<StalledRefresh>,
    }

    #[async_trait]
    impl Authentication for StalledAuthentication {
        fn auth_method_name(&self) -> String {
            "fixture".into()
        }

        async fn initialize(&mut self) -> Result<(), AuthenticationError> {
            Ok(())
        }

        async fn auth_data(&mut self) -> Result<Vec<u8>, AuthenticationError> {
            if !std::mem::replace(&mut self.connected, true) {
                return Ok(Vec::new());
            }
            if let Some(refresh) = self.refresh.take() {
                struct RetireRefresh(Option<oneshot::Sender<()>>);

                impl Drop for RetireRefresh {
                    fn drop(&mut self) {
                        if let Some(retired) = self.0.take() {
                            let _ = retired.send(());
                        }
                    }
                }

                let _retirement = RetireRefresh(Some(refresh.retired));
                let _ = refresh.started.send(());
                let _ = refresh.release.await;
            }
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    #[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs"))]
    async fn auth_refresh_retires_on_challenge_pressure_or_connection_drop(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let wait = Duration::from_secs(2);
        for overload in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let stream = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
            let stream = super::FrameCodec::new(None, None)?.into_tokio_framed(stream)?;
            let (socket, _) = listener.accept().await?;
            let mut peer = tokio_util::codec::Framed::new(socket, Codec);
            peer.send(Message {
                command: BaseCommand {
                    r#type: crate::proto::base_command::Type::Connected as i32,
                    connected: Some(CommandConnected::default()),
                    ..Default::default()
                },
                payload: None,
            })
            .await?;

            let (started, started_rx) = oneshot::channel();
            let (retired, mut retired_rx) = oneshot::channel();
            let (release, release_rx) = oneshot::channel();
            let connection = tokio::time::timeout(
                wait,
                Connection::connect(
                    Uuid::new_v4(),
                    stream,
                    Some(Arc::new(Mutex::new(Box::new(StalledAuthentication {
                        connected: false,
                        refresh: Some(StalledRefresh {
                            started,
                            retired,
                            release: release_rx,
                        }),
                    })))),
                    None,
                    TokioExecutor.into(),
                    wait,
                    1,
                    None,
                    Some(crate::RequestLimits::new(1, 1, 1)?),
                ),
            )
            .await??;
            let connect = tokio::time::timeout(wait, peer.next())
                .await?
                .ok_or("missing native CONNECT")??;
            assert!(connect.command.connect.is_some());
            let challenge = || Message {
                command: BaseCommand {
                    r#type: crate::proto::base_command::Type::AuthChallenge as i32,
                    auth_challenge: Some(CommandAuthChallenge::default()),
                    ..Default::default()
                },
                payload: None,
            };
            peer.send(challenge()).await?;
            tokio::time::timeout(wait, started_rx).await??;
            let connection = if overload {
                // One pending notification fits while the first refresh is stalled.
                peer.send(challenge()).await?;
                peer.send(challenge()).await?;
                Some(connection)
            } else {
                drop(connection);
                None
            };

            let retired_while_stalled = tokio::time::timeout(wait, &mut retired_rx).await;
            let error = connection.as_ref().and_then(|owner| owner.error.remove());
            drop(connection);
            let _ = release.send(());
            if retired_while_stalled.is_err() {
                tokio::time::timeout(wait, &mut retired_rx).await??;
            }
            assert!(
                matches!(retired_while_stalled, Ok(Ok(()))),
                "auth refresh must retire while the authentication provider is still stalled"
            );
            if overload {
                assert!(matches!(error, Some(ConnectionError::SlowDown)));
            }
        }
        Ok(())
    }

    struct TestAuthentication {
        count: Arc<RwLock<usize>>,
    }

    #[async_trait]
    impl Authentication for TestAuthentication {
        fn auth_method_name(&self) -> String {
            "test_auth".to_string()
        }
        async fn initialize(&mut self) -> Result<(), AuthenticationError> {
            Ok(())
        }
        async fn auth_data(&mut self) -> Result<Vec<u8>, AuthenticationError> {
            *self.count.write().await += 1;
            Ok("test_auth_data".as_bytes().to_vec())
        }
    }

    #[tokio::test]
    #[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs",))]
    async fn connection_auth_challenge_test() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();

        let stream = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let stream = super::FrameCodec::new(None, None)
            .unwrap()
            .into_tokio_framed(stream)
            .unwrap();

        let mut server_stream = listener
            .accept()
            .await
            .map(|(stream, _)| tokio_util::codec::Framed::new(stream, Codec))
            .unwrap();

        let auth_count = Arc::new(RwLock::new(0));

        server_stream
            .send(Message {
                command: BaseCommand {
                    connected: Some(CommandConnected {
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                payload: None,
            })
            .await
            .unwrap();

        server_stream
            .send(Message {
                command: BaseCommand {
                    r#type: 36,
                    auth_challenge: Some(CommandAuthChallenge {
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                payload: None,
            })
            .await
            .unwrap();

        let connection = Connection::connect(
            Uuid::new_v4(),
            stream,
            Some(Arc::new(Mutex::new(Box::new(TestAuthentication {
                count: auth_count.clone(),
            })))),
            None,
            TokioExecutor.into(),
            Duration::from_secs(10),
            100,
            None,
            Some(crate::RequestLimits::new(1, 1, 1).unwrap()),
        )
        .await;

        let _ = server_stream.next().await;
        let auth_challenge = server_stream.next().await.unwrap();

        assert!(connection.is_ok());
        assert_eq!(*auth_count.read().await, 2);
        match auth_challenge {
            Ok(Message {
                command:
                    BaseCommand {
                        auth_response:
                            Some(CommandAuthResponse {
                                response:
                                    Some(AuthData {
                                        auth_method_name,
                                        auth_data,
                                    }),
                                ..
                            }),
                        ..
                    },
                ..
            }) => {
                assert_eq!(auth_method_name.unwrap(), "test_auth");
                assert_eq!(
                    String::from_utf8(auth_data.unwrap()).unwrap(),
                    "test_auth_data"
                );
            }
            _ => panic!("Unexpected message"),
        };
    }
}

#[cfg(test)]
mod application_data_owner_tests {
    use super::messages;
    use crate::producer::{Message, ProducerMessage};
    use bytes::Bytes;
    use std::{
        error::Error,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
    };
    /// An opaque source-capacity owner, independent from producer receipt observers.
    struct Owner {
        value: [u8; 1],
        retired: Arc<AtomicBool>,
    }
    impl AsRef<[u8]> for Owner {
        fn as_ref(&self) -> &[u8] {
            &self.value
        }
    }
    impl Drop for Owner {
        fn drop(&mut self) {
            self.retired.store(true, Ordering::SeqCst);
        }
    }
    /// First send and retransmission alias the pending backing and retain its original credit.
    #[test]
    fn native_conversion_and_low_level_payload_keep_application_owner() -> Result<(), Box<dyn Error>>
    {
        let retired = Arc::new(AtomicBool::new(false));
        let owner = Bytes::from_owner(Owner {
            value: [0],
            retired: Arc::clone(&retired),
        });
        let bytes = b"state".to_vec();
        let allocation = bytes.as_ptr();
        let pending = ProducerMessage::from(Message {
            payload: bytes,
            data_owner: Some(owner),
            ..Default::default()
        })
        .into_outbound(None)?;
        let first = messages::send(1, 9, pending.try_for_send("producer", None)?);
        let retry = messages::send(1, 9, pending.try_for_send("producer", None)?);
        assert_eq!(pending.data.as_ptr(), allocation);
        assert_eq!(
            first.payload.as_ref().ok_or("first payload")?.data.as_ptr(),
            allocation
        );
        let last = retry.payload.as_ref().ok_or("retry payload")?.data.clone();
        assert_eq!(last.as_ptr(), allocation);
        drop(pending);
        drop(first);
        drop(retry);
        assert!(!retired.load(Ordering::SeqCst));
        assert_eq!(last.as_ref(), b"state");
        drop(last);
        assert!(retired.load(Ordering::SeqCst));
        Ok(())
    }

    /// Opaque source responsibility is not serialized and does not own encoded wire backing.
    #[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs"))]
    #[test]
    fn owner_is_out_of_band_and_encoder_source_retirement_is_not_wire_retirement(
    ) -> Result<(), Box<dyn Error>> {
        let retired = Arc::new(AtomicBool::new(false));
        let owned = messages::send(
            1,
            9,
            ProducerMessage::from(Message {
                payload: b"state".to_vec(),
                data_owner: Some(Bytes::from_owner(Owner {
                    value: [0],
                    retired: Arc::clone(&retired),
                })),
                ..Default::default()
            })
            .into_outbound(None)?
            .try_for_send("producer", None)?,
        );
        let payload = owned.payload.as_ref().ok_or("payload")?;
        let plain = crate::message::Message {
            command: owned.command.clone(),
            payload: Some(crate::message::Payload {
                metadata: payload.metadata.clone(),
                data: payload.data.to_vec(),
                data_owner: None,
            }),
        };
        let mut plain_wire = bytes::BytesMut::new();
        let mut owned_wire = bytes::BytesMut::new();
        tokio_util::codec::Encoder::encode(&mut crate::message::Codec, plain, &mut plain_wire)?;
        assert!(!retired.load(Ordering::SeqCst));
        tokio_util::codec::Encoder::encode(
            &mut crate::frame_codec::FrameCodec::new(None, None)?,
            owned,
            &mut owned_wire,
        )?;
        assert_eq!(owned_wire, plain_wire);
        assert!(!owned_wire.is_empty());
        assert!(
            retired.load(Ordering::SeqCst),
            "wire backing remains an independent open ownership gate"
        );
        Ok(())
    }
}

#[cfg(test)]
mod request_admission_tests {
    use super::*;
    use futures::FutureExt;
    use std::error::Error;
    type TestResult = Result<(), Box<dyn Error>>;

    #[tokio::test]
    #[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs"))]
    async fn refused_producer_create_preserves_original_closure_and_registration_capacity(
    ) -> TestResult {
        let limits = RequestLimits::new(1, 1, 1)?;
        let slots = RequestSlots::new(limits);
        let (data, _data_rx) = async_channel::bounded(1);
        let (control, _control_rx) = async_channel::bounded(1);
        control.try_send(messages::ping().into())?;
        let (registrations, mut registry) = mpsc::unbounded();
        let (shutdown, _shutdown_rx) = oneshot::channel();
        let closed = ClosedProducers::default();
        closed.lock().insert(7, ProducerClosure::BrokerConfirmed);
        let sender = ConnectionSender::new(
            Uuid::new_v4(),
            data,
            control,
            registrations,
            shutdown,
            SerialId::new(),
            SharedError::new(),
            crate::TokioExecutor.into(),
            Duration::from_secs(1),
            Arc::clone(&closed),
            FrameCodec::new(None, None)?,
            Some(slots.clone()),
            Arc::new(PingSlot::new()),
        );

        let result = sender
            .create_producer(
                "persistent://public/default/refused-create-fixture".into(),
                7,
                None,
                ProducerOptions::default(),
            )
            .await;
        assert!(matches!(result, Err(ConnectionError::SlowDown)));
        assert!(
            registry.next().now_or_never().is_none(),
            "refused create must not publish a lifecycle or correlation registration"
        );
        assert_eq!(
            closed.lock().get(&7),
            Some(&ProducerClosure::BrokerConfirmed)
        );
        drop(slots.acquire(RequestClass::Control)?);
        Ok(())
    }

    #[test]
    fn observer_drop_keeps_capacity_until_actual_correlated_reply() -> TestResult {
        let limits = RequestLimits::new(1, 1, 2)?;
        let slots = RequestSlots::new(limits);
        let (input, incoming) = mpsc::unbounded::<Result<Message, ConnectionError>>();
        let (registrations, registry) = mpsc::unbounded();
        let (control, _control_rx) = async_channel::bounded(2);
        let (_shutdown, shutdown) = oneshot::channel();
        let (auth, _auth_rx) = async_channel::unbounded();
        let mut receiver = Receiver::new(
            incoming,
            control,
            SharedError::new(),
            registry,
            shutdown,
            auth,
            ClosedProducers::default(),
            Some(limits),
        );
        let (resolver, response) = oneshot::channel();
        registrations.unbounded_send(Registration {
            key: RequestKey::ProducerSend {
                producer_id: 7,
                sequence_id: 1,
            },
            resolver,
            permit: Some(slots.acquire(RequestClass::Data)?),
            closes_producer: None,
            effect: None,
        })?;
        assert!((&mut receiver).now_or_never().is_none());
        drop(response);
        assert!(matches!(
            slots.acquire(RequestClass::Data),
            Err(ConnectionError::SlowDown)
        ));
        drop(slots.acquire(RequestClass::Control)?);
        input.unbounded_send(Ok(Message {
            command: BaseCommand {
                r#type: proto::base_command::Type::SendReceipt as i32,
                send_receipt: Some(proto::CommandSendReceipt {
                    producer_id: 7,
                    sequence_id: 1,
                    ..Default::default()
                }),
                ..Default::default()
            },
            payload: None,
        }))?;
        assert!((&mut receiver).now_or_never().is_none());
        drop(slots.acquire(RequestClass::Data)?);
        Ok(())
    }

    #[test]
    fn failed_close_keeps_data_and_only_matching_success_retires_it() -> TestResult {
        let limits = RequestLimits::new(1, 1, 2)?;
        let slots = RequestSlots::new(limits);
        let (input, incoming) = mpsc::unbounded::<Result<Message, ConnectionError>>();
        let (registrations, registry) = mpsc::unbounded();
        let (control, _control_rx) = async_channel::bounded(2);
        let (_shutdown, shutdown) = oneshot::channel();
        let (auth, _auth_rx) = async_channel::unbounded();
        let closed = ClosedProducers::default();
        let mut receiver = Receiver::new(
            incoming,
            control,
            SharedError::new(),
            registry,
            shutdown,
            auth,
            Arc::clone(&closed),
            Some(limits),
        );
        let (data, data_result) = oneshot::channel();
        registrations.unbounded_send(Registration {
            key: RequestKey::ProducerSend {
                producer_id: 7,
                sequence_id: 1,
            },
            resolver: data,
            permit: Some(slots.acquire(RequestClass::Data)?),
            closes_producer: None,
            effect: None,
        })?;
        for (request_id, success) in [(9, false), (10, true)] {
            let (control, result) = oneshot::channel();
            registrations.unbounded_send(Registration {
                key: RequestKey::RequestId(request_id),
                resolver: control,
                permit: Some(slots.acquire(RequestClass::Control)?),
                closes_producer: Some(7),
                effect: None,
            })?;
            let command = if success {
                BaseCommand {
                    r#type: proto::base_command::Type::Success as i32,
                    success: Some(proto::CommandSuccess {
                        request_id,
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            } else {
                BaseCommand {
                    r#type: proto::base_command::Type::Error as i32,
                    error: Some(proto::CommandError {
                        request_id,
                        error: proto::ServerError::ServiceNotReady as i32,
                        message: "not closed".into(),
                    }),
                    ..Default::default()
                }
            };
            input.unbounded_send(Ok(Message {
                command,
                payload: None,
            }))?;
            assert!((&mut receiver).now_or_never().is_none());
            let NativeResponse::Frame(response) = futures::executor::block_on(result)? else {
                return Err("expected a close response frame".into());
            };
            assert_eq!(response.message.command.success.is_some(), success);
            if !success {
                assert!(matches!(
                    slots.acquire(RequestClass::Data),
                    Err(ConnectionError::SlowDown)
                ));
            }
        }
        assert_eq!(
            closed.lock().get(&7),
            Some(&ProducerClosure::BrokerConfirmed)
        );
        assert!(matches!(
            futures::executor::block_on(data_result)?,
            NativeResponse::ProducerTerminal {
                producer_id: 7,
                closure: ProducerClosure::BrokerConfirmed,
            }
        ));
        drop(slots.acquire(RequestClass::Data)?);
        drop(slots.acquire(RequestClass::Control)?);
        Ok(())
    }

    #[tokio::test]
    #[cfg(any(feature = "tokio-runtime", feature = "tokio-rustls-runtime-aws-lc-rs"))]
    async fn cancellation_before_queue_acceptance_reclaims_registration_capacity() -> TestResult {
        let limits = RequestLimits::new(1, 1, 1)?;
        let slots = RequestSlots::new(limits);
        let (data, _data_rx) = async_channel::bounded(1);
        data.try_send(messages::ping().into())?;
        let (control, _control_rx) = async_channel::bounded(1);
        let (registrations, mut registry) = mpsc::unbounded();
        let (shutdown, _shutdown_rx) = oneshot::channel();
        let sender = ConnectionSender::new(
            Uuid::new_v4(),
            data,
            control,
            registrations,
            shutdown,
            SerialId::new(),
            SharedError::new(),
            crate::TokioExecutor.into(),
            Duration::from_secs(1),
            ClosedProducers::default(),
            FrameCodec::new(None, None)?,
            Some(slots.clone()),
            Arc::new(PingSlot::new()),
        );
        {
            let submitting = sender.send(
                7,
                9,
                OutboundPayload::new(Default::default(), b"state".to_vec(), None)
                    .try_for_send("producer", None)?,
                true,
            );
            pin_mut!(submitting);
            assert!(submitting.as_mut().now_or_never().is_none());
            assert!(matches!(
                slots.acquire(RequestClass::Data),
                Err(ConnectionError::SlowDown)
            ));
        }
        assert!(registry.next().now_or_never().is_none());
        drop(slots.acquire(RequestClass::Data)?);
        Ok(())
    }

    #[test]
    fn writer_retirement_releases_queued_registrations_with_senders_still_alive() -> TestResult {
        let slots = RequestSlots::new(RequestLimits::new(1, 1, 1)?);
        let (data, data_rx) = async_channel::bounded(1);
        let (control, control_rx) = async_channel::bounded(1);
        let queues = OutboundQueues {
            data: data_rx,
            control: control_rx,
            ping: Arc::new(PingSlot::new()),
        };
        for (sender, class, key) in [
            (&data, RequestClass::Data, RequestKey::RequestId(1)),
            (&control, RequestClass::Control, RequestKey::RequestId(2)),
        ] {
            let (resolver, _response) = oneshot::channel();
            sender.try_send(OutboundWork {
                frame: messages::ping().into(),
                registration: Some(Registration {
                    key,
                    resolver,
                    permit: Some(slots.acquire(class)?),
                    closes_producer: None,
                    effect: None,
                }),
            })?;
            assert!(matches!(
                slots.acquire(class),
                Err(ConnectionError::SlowDown)
            ));
        }
        drop(queues);
        assert!(data.is_closed() && data.is_empty());
        assert!(control.is_closed() && control.is_empty());
        drop(slots.acquire(RequestClass::Data)?);
        drop(slots.acquire(RequestClass::Control)?);
        Ok(())
    }

    #[test]
    fn cached_command_credit_follows_the_correlated_response_until_extraction() -> TestResult {
        use std::sync::atomic::AtomicBool;

        struct Retired(Arc<AtomicBool>);
        impl AsRef<[u8]> for Retired {
            fn as_ref(&self) -> &[u8] {
                &[0]
            }
        }
        impl Drop for Retired {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let (input, incoming) = mpsc::unbounded::<Result<InboundFrame, ConnectionError>>();
        let (registrations, registry) = mpsc::unbounded();
        let (control, _control_rx) = async_channel::bounded(1);
        let (_shutdown, shutdown) = oneshot::channel();
        let (auth, _auth_rx) = async_channel::unbounded();
        let mut receiver = Receiver::new(
            incoming,
            control,
            SharedError::new(),
            registry,
            shutdown,
            auth,
            ClosedProducers::default(),
            Some(RequestLimits::new(1, 1, 1)?),
        );
        let retired = Arc::new(AtomicBool::new(false));
        input.unbounded_send(Ok(InboundFrame {
            message: Message {
                command: BaseCommand {
                    r#type: proto::base_command::Type::LookupResponse as i32,
                    lookup_topic_response: Some(proto::CommandLookupTopicResponse {
                        request_id: 9,
                        broker_service_url: Some("pulsar://fixture".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                payload: None,
            },
            metadata_owner: None,
            command_owner: Some(bytes::Bytes::from_owner(Retired(Arc::clone(&retired)))),
        }))?;
        assert!((&mut receiver).now_or_never().is_none());
        assert_eq!(receiver.received_messages.len(), 1);
        assert!(!retired.load(Ordering::SeqCst));

        let (resolver, response) = oneshot::channel();
        registrations.unbounded_send(Registration {
            key: RequestKey::RequestId(9),
            resolver,
            permit: None,
            closes_producer: None,
            effect: None,
        })?;
        assert!((&mut receiver).now_or_never().is_none());
        let NativeResponse::Frame(frame) = futures::executor::block_on(response)? else {
            return Err("expected a lookup response frame".into());
        };
        assert!(receiver.received_messages.is_empty());
        frame.with_message(|message, _owner| {
            assert!(!retired.load(Ordering::SeqCst));
            assert_eq!(
                message
                    .command
                    .lookup_topic_response
                    .as_ref()
                    .and_then(|response| response.broker_service_url.as_deref()),
                Some("pulsar://fixture")
            );
        });
        assert!(retired.load(Ordering::SeqCst));
        Ok(())
    }

    #[test]
    fn orphan_response_cache_fails_closed_at_configured_capacity() -> TestResult {
        let limits = RequestLimits::new(1, 1, 2)?;
        let incoming = futures::stream::iter((0..3).map(|request_id| {
            Ok(Message {
                command: BaseCommand {
                    r#type: proto::base_command::Type::Success as i32,
                    success: Some(proto::CommandSuccess {
                        request_id,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                payload: None,
            })
        }));
        let (_registrations, registry) = mpsc::unbounded();
        let (control, _control_rx) = async_channel::bounded(2);
        let (_shutdown, shutdown) = oneshot::channel();
        let (auth, _auth_rx) = async_channel::unbounded();
        let error = SharedError::new();
        let mut receiver = Receiver::new(
            incoming,
            control,
            error.clone(),
            registry,
            shutdown,
            auth,
            ClosedProducers::default(),
            Some(limits),
        );
        assert!(futures::executor::block_on(&mut receiver).is_err());
        assert_eq!(receiver.received_messages.len(), 2);
        assert!(matches!(error.remove(), Some(ConnectionError::Decoding(_))));
        Ok(())
    }

    #[test]
    fn full_prioritized_pong_queue_terminates_receiver_without_growth() -> TestResult {
        let limits = RequestLimits::new(1, 1, 1)?;
        let incoming = futures::stream::iter((0..2).map(|_| Ok(messages::ping())));
        let (_registrations, registry) = mpsc::unbounded();
        let (control, control_rx) = async_channel::bounded(1);
        let (_shutdown, shutdown) = oneshot::channel();
        let (auth, _auth_rx) = async_channel::unbounded();
        let error = SharedError::new();
        let mut receiver = Receiver::new(
            incoming,
            control,
            error.clone(),
            registry,
            shutdown,
            auth,
            ClosedProducers::default(),
            Some(limits),
        );
        assert!(futures::executor::block_on(&mut receiver).is_err());
        assert_eq!(control_rx.len(), 1);
        assert!(matches!(error.remove(), Some(ConnectionError::SlowDown)));
        Ok(())
    }
}

#[cfg(test)]
mod consumer_ingress_tests {
    use super::*;
    use futures::{FutureExt, StreamExt};
    /// The bounded raw ingress keeps queued data and exposes peer overflow instead of dropping it.
    #[test]
    fn full_consumer_ingress_fails_connection_with_existing_data_retained(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (consumer, mut data) = mpsc::channel(1);
        let (_registrations, registry) = mpsc::unbounded();
        let incoming = futures::stream::iter((0..3).map(|entry_id| {
            Ok(Message {
                command: BaseCommand {
                    r#type: proto::base_command::Type::Message as i32,
                    message: Some(proto::CommandMessage {
                        consumer_id: 7,
                        message_id: proto::MessageIdData {
                            ledger_id: 1,
                            entry_id,
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                payload: Some(crate::Payload {
                    metadata: Default::default(),
                    data: vec![entry_id as u8],
                    data_owner: None,
                }),
            })
        }));
        let (control, _control_rx) = async_channel::bounded(2);
        let (_shutdown, shutdown) = oneshot::channel();
        let (auth, _auth_rx) = async_channel::unbounded();
        let error = SharedError::new();
        let mut receiver = Receiver::new(
            incoming,
            control,
            error.clone(),
            registry,
            shutdown,
            auth,
            ClosedProducers::default(),
            None,
        );
        receiver.consumers.insert(
            7,
            super::ConsumerIngress {
                resolver: Some(consumer),
                proof: None,
                subscribe_request_id: None,
            },
        );
        assert!(futures::executor::block_on(&mut receiver).is_err());
        assert!(matches!(error.remove(), Some(ConnectionError::SlowDown)));
        assert_eq!(
            futures::executor::block_on(data.next())
                .ok_or("first message")?
                .message
                .payload
                .ok_or("payload")?
                .data,
            [0]
        );
        assert_eq!(
            futures::executor::block_on(data.next())
                .ok_or("second message")?
                .message
                .payload
                .ok_or("payload")?
                .data,
            [1]
        );
        assert!(data.next().now_or_never().is_none());
        Ok(())
    }
}
