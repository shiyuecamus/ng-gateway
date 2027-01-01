//! Shared flow control: one unacknowledged latest-state batch and no detached writers.
#[cfg(ng_measurement)]
use crate::observation::Monitor;
use crate::{
    ingress,
    response::error::WebError,
    streams::{
        traffic::{AcknowledgementSlot, StreamTraffic, TrafficPeak, TrafficRefusal},
        Endpoint, StreamAdmission,
    },
    ManagementServices,
};
use actix_web::{http::header, web, Error as ActixError, HttpRequest, HttpResponse};
use actix_ws::{
    AggregatedMessage, AggregatedMessageStream, CloseCode, CloseReason, Message, ProtocolError,
    Session,
};
use bytes::Bytes;
use chrono::Utc;
use futures_util::Sink;
use header::HeaderValue;
use ng_gateway_contracts::management::{
    connection::{
        StreamControl, StreamReceipt, StreamRequest, STREAM_MESSAGE_BYTES, STREAM_PROTOCOL,
    },
    monitor::{FragmentBoundary, FragmentHeader},
};
use ng_gateway_domain::{
    authentication::{AuthenticationAuthority, EffectivePermissionProjection, Permission},
    error::auth::AuthError,
    ports::observation::ObservationBinding,
};
use ng_gateway_models::generation::PolicyGeneration;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
    cancellation::Cancellation,
};
use oneshot::Receiver as OneshotReceiver;
use serde::{de::DeserializeOwned, Serialize};
use std::{
    future::{poll_fn, Future},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    num::NonZeroU64,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{oneshot, watch},
    time::{self, Interval, MissedTickBehavior},
};
use watch::Receiver;
use web::{Data, Payload};

pub(super) enum Event<T> {
    Selection(T),
    Ack,
    Tick,
    PolicyChanged,
    Closed,
}

const SAMPLE_INTERVAL: Duration = Duration::from_millis(200);

struct AcknowledgementWait {
    sequence: u64,
    deadline: Instant,
    receipts: Vec<StreamReceipt>,
    policy: PolicyGeneration,
    sources: Vec<ObservationBinding>,
    apps: Vec<(i32, NonZeroU64)>,
    _slot: AcknowledgementSlot,
}

/// This owner is the only sender for its connection and retains its capacity until exit.
pub(super) struct Connection {
    pub state: Data<ManagementServices>,
    endpoint: Endpoint,
    inflight: Option<AcknowledgementWait>,
    // Only the most recently applied batch may be replayed. Never retain its live slot.
    accepted: Option<(u64, Vec<StreamReceipt>)>,
    #[cfg(ng_measurement)]
    observed_monitor: Option<Monitor>,
    admission: StreamAdmission,
    authority: Arc<dyn AuthenticationAuthority>,
    policy: Receiver<i64>,
    session: Session,
    process: Cancellation,
    transport_retired: OneshotReceiver<()>,
    messages: AggregatedMessageStream,
    ticker: Interval,
    expires: Instant,
    sequence: u64,
    retired_through: u64,
    rate_window: Instant,
    messages_received: usize,
}

/// Wait without holding authority. The short read-side fence spans the transport's
/// synchronous enqueue and serializes it with publication of policy and lease revocation.
async fn admit_when_ready<S: Sink<Message> + Unpin>(
    session: &mut S,
    mut policy: Receiver<i64>,
    expected: PolicyGeneration,
    commit: impl FnOnce(&mut S) -> Result<bool, WebError>,
) -> Result<bool, WebError> {
    if PolicyGeneration::try_from(*policy.borrow_and_update()).ok() != Some(expected) {
        return Ok(false);
    }
    tokio::select! {
        biased;
        changed = policy.changed() => { changed.map_err(|_| WebError::ServiceUnavailable)?; return Ok(false); },
        ready = poll_fn(|cx| Pin::new(&mut *session).poll_ready(cx)) => {
            ready.map_err(|_| WebError::ServiceUnavailable)?;
        }
    }
    let published = policy.borrow();
    if PolicyGeneration::try_from(*published).ok() != Some(expected) {
        return Ok(false);
    }
    commit(session)
}

impl Connection {
    #[cfg(ng_measurement)]
    pub(super) fn record_subscription(&mut self, label: &str) {
        self.observed_monitor = Monitor::subscribed(label, || {
            self.admission.session.principal.credential_generation
        });
    }

    #[cfg(ng_measurement)]
    pub(super) fn record_acceptance(
        &self,
        subscription: uuid::Uuid,
        receipt: StreamReceipt,
        cursor: Option<ng_gateway_domain::ports::observation::ObservationCursor>,
    ) {
        if let Some(monitor) = self.observed_monitor {
            monitor.acknowledged(self.sequence, subscription, receipt, cursor);
        }
    }

    pub(super) fn current_policy_generation(&self) -> Result<PolicyGeneration, WebError> {
        PolicyGeneration::try_from(*self.policy.borrow()).map_err(|_| WebError::Unauthorized)
    }

    /// Lock-free effective permission projection against the published immutable policy snapshot
    /// (zero mutex locking and zero SQLite I/O on the WS hot path, delivery.16/18/20).
    pub(super) fn effective_projection(
        &self,
        permission: &Permission,
    ) -> Result<EffectivePermissionProjection, WebError> {
        if self.process.is_cancelled() {
            return Err(WebError::ServiceUnavailable);
        }
        if self.admission.session.cancellation.is_cancelled()
            || self.state.streams.cancel.is_cancelled()
            || Instant::now() >= self.expires
        {
            return Err(WebError::Unauthorized);
        }
        let projection = self
            .authority
            .effective_projection(&self.admission.session, permission)?;
        if !projection.allowed {
            return Err(WebError::Forbidden("Stream permission was revoked".into()));
        }
        Ok(projection)
    }

    pub async fn require(&self, permission: &Permission) -> Result<(), WebError> {
        if self.process.is_cancelled() {
            return Err(WebError::ServiceUnavailable);
        }
        if self.admission.session.cancellation.is_cancelled()
            || self.state.streams.cancel.is_cancelled()
            || Instant::now() >= self.expires
        {
            return Err(WebError::Unauthorized);
        }
        match self
            .authority
            .effective_projection(&self.admission.session, permission)
        {
            Ok(projection) => {
                if !projection.allowed {
                    return Err(WebError::Forbidden("Stream permission was revoked".into()));
                }
                return Ok(());
            }
            Err(AuthError::InvalidSession) => return Err(WebError::Unauthorized),
            Err(_) => {}
        }
        let principal = &self.admission.session.principal;
        if !self
            .authority
            .authorize(
                principal.user_id,
                principal.credential_generation,
                permission,
            )
            .await?
            .allowed
        {
            return Err(WebError::Forbidden("Stream permission was revoked".into()));
        }
        Ok(())
    }
    pub async fn require_endpoint(&self) -> Result<(), WebError> {
        self.require(&self.endpoint.permission()).await
    }
    /// An explicit subscription change relinquishes credit without promoting any cursor.
    pub fn discard_inflight(&mut self) {
        if let Some(wait) = self.inflight.take() {
            self.retired_through = wait.sequence;
        }
    }
    pub fn can_send_batch(&self) -> bool {
        self.inflight.is_none()
    }
    /// Use returned credit for a narrow batch without speeding up idle polls.
    /// Leave at least half the inbound message allowance for selection and heartbeat.
    pub(super) fn schedule_continuation(&mut self) {
        let limits = &self.state.streams.limits;
        let rate = (limits.max_ws_messages_per_second / 2).clamp(1, 1000);
        let delay = Duration::from_millis(1000_usize.div_ceil(rate) as u64);
        if limits.max_ws_batch_bytes < STREAM_MESSAGE_BYTES && delay < SAMPLE_INTERVAL {
            self.ticker.reset_after(delay);
        }
    }
    pub fn batch(&self) -> Result<Batch, WebError> {
        if self.inflight.is_some() {
            return Err(WebError::Conflict(
                "A stream batch is still unconfirmed".into(),
            ));
        }
        let next = self
            .sequence
            .checked_add(1)
            .ok_or(WebError::ServiceUnavailable)?;
        Batch::new(
            next,
            self.state.streams.limits.max_ws_batch_bytes,
            Arc::clone(&self.state.streams.traffic),
            &self.state.stream_budget,
        )
    }
    pub async fn send_batch(
        &mut self,
        batch: Batch,
        expected: PolicyGeneration,
        mut sources: Vec<ObservationBinding>,
        apps: Vec<(i32, NonZeroU64)>,
    ) -> Result<bool, WebError> {
        if self.inflight.is_some() {
            return Err(WebError::Conflict(
                "A stream batch is still unconfirmed".into(),
            ));
        }
        let sequence = batch.sequence;
        #[cfg(ng_measurement)]
        let measured = self
            .observed_monitor
            .map(|monitor| (monitor, batch.receipts.len()));
        let EncodedBatch {
            bytes,
            receipts,
            lease,
        } = batch.finish()?;
        #[cfg(ng_measurement)]
        if let Some((monitor, count)) = measured {
            monitor.encoded(sequence, count, bytes.len(), bytes.capacity());
        }
        let deadline = self.output_deadline();
        let state = &self.state;
        let admission = &self.admission;
        let process = &self.process;
        let expires = self.expires;
        let body = Bytes::from_owner(BackingOwner::new(bytes, lease));
        let mut frame = Some(Message::Text(body.try_into().map_err(|_| frame_error())?));
        let authorized = admit_when_ready(
            &mut self.session,
            self.policy.clone(),
            expected,
            |session| {
                let mut sent = false;
                let mut apps_current = false;
                let mut refused = None;
                let current = state.runtime_observation.admit_current(&sources, &mut || {
                    apps_current = state.metrics.admit_apps(&apps, &mut || {
                        let now = Instant::now();
                        if admission.session.cancellation.is_cancelled() || now >= expires {
                            refused = Some(WebError::Unauthorized);
                        } else if process.is_cancelled() || state.streams.cancel.is_cancelled() {
                            refused = Some(WebError::ServiceUnavailable);
                        } else if now >= deadline {
                            refused = Some(WebError::RequestTimeout);
                        } else if let Some(frame) = frame.take() {
                            sent = Pin::new(&mut *session).start_send(frame).is_ok();
                        }
                    });
                });
                if let Some(error) = refused {
                    return Err(error);
                }
                if !current || !apps_current {
                    return Ok(false);
                }
                if !sent {
                    return Err(WebError::ServiceUnavailable);
                }
                Ok(true)
            },
        );
        let transferred = tokio::select! {
            biased;
            _ = process.cancelled() => return Err(WebError::ServiceUnavailable),
            _ = state.streams.cancel.cancelled() => return Err(WebError::ServiceUnavailable),
            _ = admission.session.cancellation.cancelled() => return Err(WebError::Unauthorized),
            result = time::timeout_at(deadline.into(), authorized) => result.map_err(|_| WebError::RequestTimeout)??,
        };
        if !transferred {
            return Ok(false);
        }
        time::timeout_at(
            deadline.into(),
            poll_fn(|cx| Pin::new(&mut self.session).poll_flush(cx)),
        )
        .await
        .map_err(|_| WebError::RequestTimeout)?
        .map_err(|_| WebError::ServiceUnavailable)?;
        // The batch receipt authenticates the entire grant. Monitor verifies
        // each frozen cut independently before committing that device's cursor.
        // A single gap must not retire other devices sharing this receipt.
        for binding in &mut sources {
            if let ObservationBinding::FrozenDevice { id, generation, .. } = binding {
                *binding = ObservationBinding::DeviceTopology {
                    id: *id,
                    generation: *generation,
                };
            }
        }
        self.sequence = sequence;
        self.inflight = Some(AcknowledgementWait {
            sequence,
            deadline: self.output_deadline(),
            receipts,
            sources,
            apps,
            policy: expected,
            _slot: self.state.streams.traffic.await_acknowledgement(),
        });
        Ok(true)
    }
    pub async fn send(&mut self, message: &impl Serialize) -> Result<(), WebError> {
        let mut buffer = LimitedBuffer::admitted(
            self.state
                .streams
                .limits
                .max_ws_frame_bytes
                .min(STREAM_MESSAGE_BYTES),
            ByteLease::new(self.state.stream_budget.clone()),
        );
        serde_json::to_writer(&mut buffer, message).map_err(|error| {
            if error.io_error_kind() == Some(StdErrorKind::FileTooLarge) {
                self.state
                    .streams
                    .traffic
                    .refuse(TrafficRefusal::EncodedFrames);
            }
            frame_error()
        })?;
        self.state
            .streams
            .traffic
            .observe(TrafficPeak::EncodedFrameBytes, buffer.bytes.len());
        self.send_text(buffer).await
    }

    fn output_deadline(&self) -> Instant {
        Instant::now()
            .checked_add(Duration::from_millis(
                self.state.streams.limits.ws_ack_timeout_ms,
            ))
            .map_or(self.expires, |deadline| deadline.min(self.expires))
    }

    async fn send_text(&mut self, buffer: LimitedBuffer) -> Result<(), WebError> {
        let text = Message::Text(
            Bytes::from_owner(buffer)
                .try_into()
                .map_err(|_| frame_error())?,
        );
        let deadline = self.output_deadline();
        tokio::select! {
            biased;
            _ = self.process.cancelled() => Err(WebError::ServiceUnavailable),
            _ = self.state.streams.cancel.cancelled() => Err(WebError::ServiceUnavailable),
            _ = self.admission.session.cancellation.cancelled() => Err(WebError::Unauthorized),
            result = time::timeout_at(deadline.into(), poll_fn(|cx| Pin::new(&mut self.session).poll_ready(cx))) => {
                result.map_err(|_| {
                    if deadline < self.expires {
                        self.state.streams.traffic.refuse(TrafficRefusal::OutputDeadlines);
                    }
                    WebError::RequestTimeout
                })?.map_err(|_| WebError::ServiceUnavailable)?;
                Pin::new(&mut self.session).start_send(text).map_err(|_|WebError::ServiceUnavailable)?;
                time::timeout_at(deadline.into(),poll_fn(|cx| Pin::new(&mut self.session).poll_flush(cx))).await
                    .map_err(|_| WebError::RequestTimeout)?.map_err(|_|WebError::ServiceUnavailable)
            },
        }
    }
    pub async fn event<T: DeserializeOwned>(&mut self) -> Result<Event<T>, WebError> {
        loop {
            if Utc::now().timestamp() >= self.admission.session.principal.claims.exp {
                return Err(WebError::Unauthorized);
            }
            let deadline = self
                .inflight
                .as_ref()
                .map_or(self.expires, |wait| wait.deadline);
            let message = tokio::select! {
                biased;
                _ = self.process.cancelled() => return Err(WebError::ServiceUnavailable),
                _ = self.state.streams.cancel.cancelled() => return Err(WebError::ServiceUnavailable),
                _ = self.admission.session.cancellation.cancelled() => return Err(WebError::Unauthorized),
                _ = time::sleep_until(deadline.into()) => {
                    if deadline < self.expires {
                        self.state.streams.traffic.refuse(TrafficRefusal::AckDeadlines);
                    }
                    return Err(WebError::RequestTimeout);
                },
                changed = self.policy.changed() => { changed.map_err(|_| WebError::ServiceUnavailable)?; return Ok(Event::PolicyChanged); },
                _ = self.ticker.tick() => return Ok(Event::Tick),
                message = self.messages.recv() => message.ok_or(WebError::ServiceUnavailable)?.map_err(|error| {
                    if matches!(error, ProtocolError::Overflow) {
                        self.state.streams.traffic.refuse(TrafficRefusal::IncomingFrames);
                    }
                    frame_error()
                })?,
            };
            if !matches!(&message, AggregatedMessage::Close(_)) {
                if self.rate_window.elapsed() >= Duration::from_secs(1) {
                    self.rate_window = Instant::now();
                    self.messages_received = 0;
                }
                self.messages_received += 1;
                if self.messages_received > self.state.streams.limits.max_ws_messages_per_second {
                    self.state
                        .streams
                        .traffic
                        .refuse(TrafficRefusal::MessageRate);
                    return Err(WebError::TooManyRequests);
                }
                self.state
                    .streams
                    .traffic
                    .observe(TrafficPeak::MessageRate, self.messages_received);
            }
            match message {
                AggregatedMessage::Text(text) => {
                    match serde_json::from_str::<StreamRequest<T>>(&text)
                        .map_err(|_| frame_error())?
                    {
                        StreamRequest::Selection(selection) => {
                            return Ok(Event::Selection(selection))
                        }
                        StreamRequest::Control(StreamControl::Ping { ts }) => {
                            self.send(&serde_json::json!({"type":"pong","ts":ts}))
                                .await?;
                        }
                        StreamRequest::Control(StreamControl::Ack { sequence, receipts }) => {
                            if let Some((last, accepted)) = &self.accepted {
                                if *last == sequence.0 {
                                    if accepted != &receipts {
                                        return Err(frame_error());
                                    }
                                    continue;
                                }
                            }
                            if sequence.0 != 0 && sequence.0 <= self.retired_through {
                                continue;
                            }
                            let wait = self.inflight.as_ref().ok_or_else(frame_error)?;
                            if wait.sequence != sequence.0 || receipts != wait.receipts {
                                return Err(frame_error());
                            }
                            let mut admitted = false;
                            {
                                let policy = self.policy.borrow();
                                if PolicyGeneration::try_from(*policy).ok() == Some(wait.policy) {
                                    self.state.runtime_observation.admit_current(
                                        &wait.sources,
                                        &mut || {
                                            self.state.metrics.admit_apps(&wait.apps, &mut || {
                                                admitted = Instant::now() < wait.deadline
                                                    && !self
                                                        .admission
                                                        .session
                                                        .cancellation
                                                        .is_cancelled();
                                            });
                                        },
                                    );
                                }
                            }
                            if !admitted {
                                return Err(WebError::Conflict(
                                    "Stream sources changed before application".into(),
                                ));
                            }
                            self.accepted = Some((sequence.0, receipts));
                            self.inflight = None;
                            return Ok(Event::Ack);
                        }
                    }
                }
                AggregatedMessage::Ping(bytes) => {
                    tokio::select! {
                        biased;
                        _ = self.process.cancelled() => return Err(WebError::ServiceUnavailable),
                        _ = self.state.streams.cancel.cancelled() => return Err(WebError::ServiceUnavailable),
                        _ = self.admission.session.cancellation.cancelled() => return Err(WebError::Unauthorized),
                        result = time::timeout_at(deadline.into(), self.session.pong(&bytes)) => { result.map_err(|_| WebError::RequestTimeout)?.map_err(|_| WebError::ServiceUnavailable)?; },
                    }
                }
                AggregatedMessage::Pong(_) => {}
                AggregatedMessage::Close(_) => return Ok(Event::Closed),
                AggregatedMessage::Binary(_) => return Err(frame_error()),
            }
        }
    }
    async fn close(mut self, failed: bool) {
        self.inflight = None;
        let reason = CloseReason {
            code: if failed {
                CloseCode::Policy
            } else {
                CloseCode::Normal
            },
            description: failed.then(|| "snapshot_required".into()),
        };
        let Some(deadline) = Instant::now().checked_add(self.state.streams.close_timeout) else {
            return;
        };
        let _retired = if time::timeout_at(deadline.into(), self.session.close(Some(reason)))
            .await
            .is_ok_and(|result| result.is_ok())
        {
            // The transport owner drops its sender after native output retires.
            time::timeout_at(deadline.into(), self.transport_retired)
                .await
                .is_ok()
        } else {
            false
        };
        #[cfg(ng_measurement)]
        if let Some(monitor) = self.observed_monitor {
            monitor.closed(failed, _retired, self.sequence);
        }
    }
}

/// Enforce endpoint authentication before producing the 101 response.
pub(super) async fn upgrade<F, Fut>(
    request: HttpRequest,
    body: Payload,
    state: Data<ManagementServices>,
    endpoint: Endpoint,
    run: F,
) -> Result<HttpResponse, ActixError>
where
    F: FnOnce(Connection) -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let authority = Arc::clone(&state.authentication);
    let admission = state
        .streams
        .consume(&request, endpoint, &authority)
        .await?;
    let remaining = admission
        .session
        .principal
        .claims
        .exp
        .saturating_sub(Utc::now().timestamp());
    let remaining = u64::try_from(remaining)
        .ok()
        .filter(|value| *value > 0)
        .ok_or(WebError::Unauthorized)?;
    let transport = ingress::upgrade_output(&request, state.streams.close_timeout)
        .map_err(ingress::input_error)?;
    let (mut response, session, messages) = actix_ws::handle(&request, body)?;
    response.head_mut().output_owner = Some(transport.output);
    response.headers_mut().insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static(STREAM_PROTOCOL),
    );
    let mut ticker = time::interval(SAMPLE_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let connection = Connection {
        state: state.clone(),
        endpoint,
        admission,
        policy: authority.policy_events(),
        authority,
        session,
        process: transport.process,
        transport_retired: transport.retired,
        messages: messages
            .max_frame_size(state.streams.limits.max_ws_frame_bytes)
            .aggregate_continuations()
            .max_continuation_size(state.streams.limits.max_ws_frame_bytes),
        ticker,
        expires: Instant::now() + Duration::from_secs(remaining),
        sequence: 0,
        retired_through: 0,
        inflight: None,
        accepted: None,
        #[cfg(ng_measurement)]
        observed_monitor: None,
        rate_window: Instant::now(),
        messages_received: 0,
    };
    state.streams.spawn(run(connection)).await?;
    Ok(response)
}

pub(super) async fn conclude(mut connection: Connection, result: Result<(), WebError>) {
    if let Err(error) = &result {
        tracing::debug!(%error, "WebSocket closed; a new authenticated snapshot is required");
        let code = match error {
            WebError::Unauthorized | WebError::Forbidden(_) => "permission_revoked",
            WebError::TooManyRequests => "capacity_exceeded",
            WebError::PayloadTooLarge => "stream_item_too_large",
            WebError::BadRequest(_) | WebError::NotFound(_) => "invalid_stream_request",
            _ => "snapshot_required",
        };
        // A failed notice never delays cancellation or makes the transport current again.
        let _ = connection
            .send(&serde_json::json!({"type":"error","code":code,"message":error.to_string()}))
            .await;
    }
    connection.close(result.is_err()).await;
}

/// Serialization stops before allocating beyond the connection's configured byte quota.
pub(super) struct LimitedBuffer {
    bytes: Vec<u8>,
    credit: Option<ByteLease>,
    limit: usize,
}
impl AsRef<[u8]> for LimitedBuffer {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}
impl LimitedBuffer {
    pub(super) fn len(&self) -> usize {
        self.bytes.len()
    }
    pub(super) fn truncate(&mut self, len: usize) {
        self.bytes.truncate(len);
    }
    #[cfg(test)]
    fn new(limit: usize) -> Self {
        Self {
            credit: None,
            bytes: Vec::new(),
            limit,
        }
    }
    pub(super) fn admitted(limit: usize, lease: ByteLease) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            credit: Some(lease),
        }
    }
    pub(super) fn into_admitted_text(self) -> StdResult<(String, ByteLease)> {
        let text = String::from_utf8(self.bytes).map_err(|_| StdErrorKind::InvalidData)?;
        Ok((text, self.credit.ok_or(StdErrorKind::InvalidInput)?))
    }
}
impl Write for LimitedBuffer {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(IoError::new(
                StdErrorKind::FileTooLarge,
                "stream byte quota exhausted",
            ));
        }
        let required = self.bytes.len() + bytes.len();
        if required > self.bytes.capacity() {
            let capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(required)
                .min(self.limit);
            let old_capacity = self.bytes.capacity();
            if let Some(credit) = &mut self.credit {
                if !credit.grow(capacity) {
                    return Err(StdErrorKind::OutOfMemory.into());
                }
            }
            if self
                .bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .is_err()
            {
                if let Some(credit) = &mut self.credit {
                    credit.shrink_to(credit.bytes() - capacity);
                }
                return Err(StdErrorKind::OutOfMemory.into());
            }
            if let Some(credit) = &mut self.credit {
                credit.shrink_to(credit.bytes() - old_capacity);
            }
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

/// A complete transport frame. The backing lease follows the bytes into Actix.
pub(super) struct EncodedBatch {
    pub(super) bytes: Vec<u8>,
    pub(super) receipts: Vec<StreamReceipt>,
    lease: ByteLease,
}

/// All members are accepted together. No member can consume a neighbor's suffix.
pub(super) struct Batch {
    buffer: LimitedBuffer,
    receipts: Vec<StreamReceipt>,
    sequence: u64,
    traffic: Arc<StreamTraffic>,
}

const LAST: &[u8] = br#"],"boundary":"last"}"#;
const MORE: &[u8] = br#"],"boundary":"more"}"#;
const END: &[u8] = b"]}";
const _: () = assert!(LAST.len() == MORE.len());

pub(super) struct FragmentSpace {
    before: usize,
    pub(super) limit: usize,
}

impl Batch {
    pub(super) fn new(
        sequence: u64,
        limit: usize,
        traffic: Arc<StreamTraffic>,
        budget: &ByteBudget,
    ) -> Result<Self, WebError> {
        let mut batch = Self {
            sequence,
            buffer: LimitedBuffer::admitted(
                limit.min(STREAM_MESSAGE_BYTES),
                ByteLease::new(budget.clone()),
            ),
            receipts: Vec::new(),
            traffic,
        };
        write!(
            batch.buffer,
            "{{\"type\":\"batch\",\"sequence\":\"{sequence}\",\"messages\":["
        )
        .map_err(|error| batch.encoding_error(Some(error.kind())))?;
        Ok(batch)
    }
    fn append(&mut self, bytes: &[u8]) -> Result<(), WebError> {
        self.buffer
            .write_all(bytes)
            .map_err(|error| self.encoding_error(Some(error.kind())))
    }
    fn serialize(&mut self, item: &impl Serialize) -> Result<(), WebError> {
        serde_json::to_writer(&mut self.buffer, item)
            .map_err(|error| self.encoding_error(error.io_error_kind()))
    }
    fn separator(&mut self) -> Result<(), WebError> {
        if !self.is_empty() {
            self.append(b",")?;
        }
        Ok(())
    }
    /// Defer an intact snapshot when a preceding member consumed its space.
    pub fn try_push_snapshot(
        &mut self,
        message: &impl Serialize,
        receipt: StreamReceipt,
    ) -> Result<bool, WebError> {
        let before = self.buffer.len();
        let attempt = self
            .separator()
            .and_then(|()| self.serialize(message))
            .and_then(|()| {
                if self.buffer.len() + END.len() > self.buffer.limit {
                    return Err(self.encoding_error(Some(StdErrorKind::FileTooLarge)));
                }
                Ok(())
            });
        if let Err(error) = attempt {
            self.buffer.truncate(before);
            if matches!(error, WebError::PayloadTooLarge) && !self.is_empty() {
                return Ok(false);
            }
            return Err(error);
        }
        self.receipts.push(receipt);
        Ok(true)
    }
    /// Serialize the actual private envelope before computing the remaining body quota.
    pub(super) fn begin_fragment(
        &mut self,
        header: &FragmentHeader<'_>,
    ) -> Result<Option<FragmentSpace>, WebError> {
        let before = self.buffer.len();
        let result = (|| {
            self.separator()?;
            self.append(br#"{"type":"fragment","header":"#)?;
            self.serialize(header)?;
            self.append(br#","changes":["#)?;
            let limit = self
                .buffer
                .limit
                .checked_sub(self.buffer.len() + LAST.len() + END.len())
                .ok_or(WebError::PayloadTooLarge)?;
            Ok(FragmentSpace { before, limit })
        })();
        match result {
            Err(WebError::PayloadTooLarge) => {
                self.buffer.truncate(before);
                if self.is_empty() {
                    Err(WebError::PayloadTooLarge)
                } else {
                    Ok(None)
                }
            }
            other => other.map(Some),
        }
    }
    pub(super) fn defer_fragment(&mut self, space: FragmentSpace) {
        self.buffer.truncate(space.before);
    }
    pub(super) fn finish_fragment(
        &mut self,
        body: &str,
        boundary: FragmentBoundary,
        receipt: StreamReceipt,
    ) -> Result<(), WebError> {
        self.append(body.as_bytes())?;
        self.append(match boundary {
            FragmentBoundary::More => MORE,
            FragmentBoundary::Last => LAST,
        })?;
        self.receipts.push(receipt);
        Ok(())
    }
    pub fn is_empty(&self) -> bool {
        self.receipts.is_empty()
    }
    pub(super) fn finish(mut self) -> Result<EncodedBatch, WebError> {
        if self.is_empty() {
            return Err(frame_error());
        }
        self.append(END)?;
        self.traffic
            .observe(TrafficPeak::EncodedBatchBytes, self.buffer.len());
        Ok(EncodedBatch {
            bytes: self.buffer.bytes,
            receipts: self.receipts,
            lease: self.buffer.credit.ok_or(WebError::ServiceUnavailable)?,
        })
    }
    fn encoding_error(&self, kind: Option<StdErrorKind>) -> WebError {
        match kind {
            Some(StdErrorKind::FileTooLarge) => {
                if self.is_empty() {
                    self.traffic.refuse(TrafficRefusal::EncodedBatches);
                }
                WebError::PayloadTooLarge
            }
            Some(StdErrorKind::OutOfMemory) => WebError::TooManyRequests,
            _ => frame_error(),
        }
    }
}
fn frame_error() -> WebError {
    WebError::BadRequest("Invalid or oversized WebSocket frame; request a new snapshot".into())
}

#[cfg(test)]
mod tests {

    use super::*;
    use futures_util::sink::unfold;
    use ng_gateway_contracts::management::connection::ApplicationState;
    use serde_json::{Error as JsonError, Value};
    use std::{cell::Cell, io::ErrorKind as StdErrorKind};
    use tokio::task::yield_now;
    use uuid::Uuid;

    #[test]
    fn deferred_metrics_snapshot_rolls_back_envelope_and_credit() -> Result<(), WebError> {
        let budget = ByteBudget::try_new(8192)?;
        let receipt = StreamReceipt {
            transfer_id: Uuid::from_u128(1),
            part: 0,
            state: ApplicationState::Applied,
        };
        let mut batch = Batch::new(1, 1024, Arc::new(StreamTraffic::default()), &budget)?;
        let first = "a".repeat(600);
        assert!(batch.try_push_snapshot(&first, receipt)?);
        let second = "b".repeat(600);
        assert!(!batch.try_push_snapshot(
            &second,
            StreamReceipt {
                transfer_id: Uuid::from_u128(2),
                ..receipt
            }
        )?);
        let encoded = batch.finish()?;
        assert_eq!(encoded.receipts, [receipt]);
        assert_eq!(
            serde_json::from_slice::<Value>(&encoded.bytes).map_err(|_| frame_error())?["messages"],
            serde_json::json!([first])
        );
        let mut next = Batch::new(2, 1024, Arc::new(StreamTraffic::default()), &budget)?;
        let room = 1024 - next.buffer.len() - END.len() - 2;
        assert!(matches!(
            next.try_push_snapshot(&"c".repeat(room + 1), receipt),
            Err(WebError::PayloadTooLarge)
        ));
        assert!(next.try_push_snapshot(&"c".repeat(room), receipt)?);
        assert_eq!(next.finish()?.bytes.len(), 1024);
        drop(encoded);
        assert_eq!(budget.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }

    #[tokio::test]
    async fn pending_transport_drops_revoked_frame_before_enqueue() -> Result<(), WebError> {
        let (publish, receiver) = watch::channel(1);
        let (release, waiting) = oneshot::channel::<()>();
        // The first item occupies the sink until the downstream receiver is released.
        let sink = unfold(Some(waiting), |wait, _: Message| async move {
            if let Some(wait) = wait {
                let _ = wait.await;
            }
            Ok::<_, ()>(None)
        });
        tokio::pin!(sink);
        Pin::new(&mut sink)
            .start_send(Message::Nop)
            .map_err(|_| WebError::ServiceUnavailable)?;
        let submitted = Cell::new(false);
        let attempt = admit_when_ready(&mut sink, receiver, PolicyGeneration::initial(), |_| {
            submitted.set(true);
            Ok(true)
        });
        tokio::pin!(attempt);
        tokio::select! {
            biased;
            _ = &mut attempt => return Err(WebError::InternalError("unexpected transport readiness".into())),
            _ = yield_now() => {}
        }
        publish.send_replace(2);
        let _ = release.send(());
        assert!(!attempt.await?);
        assert!(!submitted.get());
        Ok(())
    }

    #[test]
    fn encoded_frame_limit_reports_its_exact_writer_error() -> Result<(), JsonError> {
        let mut exact = LimitedBuffer::new(1024);
        serde_json::to_writer(&mut exact, &"x".repeat(1022))?;
        assert_eq!(exact.bytes.len(), 1024);

        let mut above = LimitedBuffer::new(1024);
        let error = serde_json::to_writer(&mut above, &"x".repeat(1023));
        assert!(
            matches!(error, Err(error) if error.io_error_kind() == Some(StdErrorKind::FileTooLarge))
        );
        assert!(above.bytes.len() <= 1024);
        Ok(())
    }
}
