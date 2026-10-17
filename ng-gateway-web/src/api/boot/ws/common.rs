//! Shared flow control: one unacknowledged latest-state batch and no detached writers.
use crate::{
    streams::{Endpoint, StreamAdmission, SUBPROTOCOL},
    AppState,
};
use actix_web::{http::header, web, Error as ActixError, HttpRequest, HttpResponse};
use actix_ws::{AggregatedMessage, AggregatedMessageStream, CloseCode, CloseReason, Session};
use ng_gateway_error::web::WebError;
use ng_gateway_models::authentication::{AuthenticationAuthority, Permission};
use serde::{Deserialize, Serialize};
use std::{
    future::Future,
    io::{self, Write},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::watch,
    time::{Interval, MissedTickBehavior},
};

pub(super) enum Event {
    Text(String),
    Tick,
    PolicyChanged,
}

/// This owner is the only sender for its connection and retains its capacity until exit.
pub(super) struct Connection {
    pub state: Arc<AppState>,
    endpoint: Endpoint,
    admission: StreamAdmission,
    authority: Arc<dyn AuthenticationAuthority>,
    policy: watch::Receiver<i64>,
    session: Session,
    messages: AggregatedMessageStream,
    ticker: Interval,
    expires: Instant,
    sequence: u64,
    inflight: Option<(u64, Instant)>,
    rate_window: Instant,
    messages_received: usize,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
enum ControlMessage {
    Ack { sequence: String },
    Ping { ts: i64 },
}

impl Connection {
    pub async fn require(&self, permission: &Permission) -> Result<(), WebError> {
        if self.admission.session.cancellation.is_cancelled()
            || self.state.streams.cancel.is_cancelled()
            || Instant::now() >= self.expires
        {
            return Err(WebError::Unauthorized);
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
    pub fn can_send_batch(&self) -> bool {
        self.inflight.is_none()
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
        Batch::new(next, self.state.streams.limits.max_ws_batch_bytes)
    }
    pub async fn send_batch(&mut self, batch: Batch) -> Result<(), WebError> {
        if self.inflight.is_some() {
            return Err(WebError::Conflict(
                "A stream batch is still unconfirmed".into(),
            ));
        }
        let sequence = batch.sequence;
        let text = batch.finish()?;
        self.send_text(text).await?;
        self.sequence = sequence;
        self.inflight = Some((
            sequence,
            Instant::now() + Duration::from_millis(self.state.streams.limits.ws_ack_timeout_ms),
        ));
        Ok(())
    }
    pub async fn send(&mut self, message: &impl Serialize) -> Result<(), WebError> {
        let mut buffer = LimitedBuffer::new(self.state.streams.limits.max_ws_frame_bytes);
        serde_json::to_writer(&mut buffer, message).map_err(|_| frame_error())?;
        self.send_text(String::from_utf8(buffer.bytes).map_err(|_| frame_error())?)
            .await
    }
    async fn send_text(&mut self, text: String) -> Result<(), WebError> {
        let deadline = self.expires.min(
            Instant::now() + Duration::from_millis(self.state.streams.limits.ws_ack_timeout_ms),
        );
        tokio::select! {
            biased;
            _ = self.state.streams.cancel.cancelled() => Err(WebError::ServiceUnavailable),
            _ = self.admission.session.cancellation.cancelled() => Err(WebError::Unauthorized),
            result = tokio::time::timeout_at(deadline.into(), self.session.text(text)) => result.map_err(|_| WebError::RequestTimeout)?.map_err(|_| WebError::ServiceUnavailable),
        }
    }
    pub async fn event(&mut self) -> Result<Event, WebError> {
        loop {
            if chrono::Utc::now().timestamp() >= self.admission.session.principal.claims.exp {
                return Err(WebError::Unauthorized);
            }
            let deadline = self
                .inflight
                .map_or(self.expires, |(_, deadline)| deadline.min(self.expires));
            let message = tokio::select! {
                biased;
                _ = self.state.streams.cancel.cancelled() => return Err(WebError::ServiceUnavailable),
                _ = self.admission.session.cancellation.cancelled() => return Err(WebError::Unauthorized),
                _ = tokio::time::sleep_until(deadline.into()) => return Err(WebError::RequestTimeout),
                changed = self.policy.changed() => { changed.map_err(|_| WebError::ServiceUnavailable)?; return Ok(Event::PolicyChanged); },
                _ = self.ticker.tick() => return Ok(Event::Tick),
                message = self.messages.recv() => message.ok_or(WebError::ServiceUnavailable)?.map_err(|_| frame_error())?,
            };
            if self.rate_window.elapsed() >= Duration::from_secs(1) {
                self.rate_window = Instant::now();
                self.messages_received = 0;
            }
            self.messages_received += 1;
            if self.messages_received > self.state.streams.limits.max_ws_messages_per_second {
                return Err(WebError::TooManyRequests);
            }
            match message {
                AggregatedMessage::Text(text) => {
                    // Parse control frames directly so duplicate fields are rejected by serde.
                    if let Ok(control) = serde_json::from_str::<ControlMessage>(&text) {
                        match control {
                            ControlMessage::Ack { sequence } => {
                                let parsed = sequence
                                    .parse::<u64>()
                                    .ok()
                                    .filter(|number| number.to_string() == sequence)
                                    .ok_or_else(frame_error)?;
                                if self.inflight.is_none_or(|(expected, _)| expected != parsed) {
                                    return Err(frame_error());
                                }
                                self.inflight = None;
                            }
                            ControlMessage::Ping { ts } => {
                                self.send(&serde_json::json!({"type":"pong","ts":ts}))
                                    .await?
                            }
                        }
                    } else {
                        return Ok(Event::Text(text.to_string()));
                    }
                }
                AggregatedMessage::Ping(bytes) => {
                    tokio::select! {
                        biased;
                        _ = self.state.streams.cancel.cancelled() => return Err(WebError::ServiceUnavailable),
                        _ = self.admission.session.cancellation.cancelled() => return Err(WebError::Unauthorized),
                        result = tokio::time::timeout_at(deadline.into(), self.session.pong(&bytes)) => { result.map_err(|_| WebError::RequestTimeout)?.map_err(|_| WebError::ServiceUnavailable)?; },
                    }
                }
                AggregatedMessage::Pong(_) => {}
                AggregatedMessage::Close(_) => return Err(WebError::ServiceUnavailable),
                AggregatedMessage::Binary(_) => return Err(frame_error()),
            }
        }
    }
    async fn close(self, failed: bool) {
        let reason = CloseReason {
            code: if failed {
                CloseCode::Policy
            } else {
                CloseCode::Normal
            },
            description: Some("snapshot_required".into()),
        };
        let _ = tokio::time::timeout(
            Duration::from_millis(self.state.streams.limits.ws_ack_timeout_ms),
            self.session.close(Some(reason)),
        )
        .await;
    }
}

/// Enforce endpoint authentication before producing the 101 response.
pub(super) async fn upgrade<F, Fut>(
    request: HttpRequest,
    body: web::Payload,
    state: web::Data<Arc<AppState>>,
    endpoint: Endpoint,
    run: F,
) -> Result<HttpResponse, ActixError>
where
    F: FnOnce(Connection) -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let authority = state.gateway.authentication();
    let admission = state
        .streams
        .consume(&request, endpoint, &authority)
        .await?;
    let remaining = admission
        .session
        .principal
        .claims
        .exp
        .saturating_sub(chrono::Utc::now().timestamp());
    let remaining = u64::try_from(remaining)
        .ok()
        .filter(|value| *value > 0)
        .ok_or(WebError::Unauthorized)?;
    let (mut response, session, messages) = actix_ws::handle(&request, body)?;
    response.headers_mut().insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        header::HeaderValue::from_static(SUBPROTOCOL),
    );
    let mut ticker = tokio::time::interval(Duration::from_millis(200));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let connection = Connection {
        state: Arc::clone(state.get_ref()),
        endpoint,
        admission,
        policy: authority.policy_events(),
        authority,
        session,
        messages: messages
            .max_frame_size(state.streams.limits.max_ws_frame_bytes)
            .aggregate_continuations()
            .max_continuation_size(state.streams.limits.max_ws_frame_bytes),
        ticker,
        expires: Instant::now() + Duration::from_secs(remaining),
        sequence: 0,
        inflight: None,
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
            WebError::BadRequest(_) | WebError::NotFound(_) | WebError::Conflict(_) => {
                "invalid_stream_request"
            }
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
struct LimitedBuffer {
    bytes: Vec<u8>,
    limit: usize,
}
impl LimitedBuffer {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }
}
impl Write for LimitedBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::Error::other("stream byte quota exhausted"));
        }
        let required = self.bytes.len() + bytes.len();
        if required > self.bytes.capacity() {
            let capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(required)
                .min(self.limit);
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(io::Error::other)?;
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// All messages in a batch are accepted together by the browser before its ACK.
pub(super) struct Batch {
    sequence: u64,
    buffer: LimitedBuffer,
    count: usize,
}
impl Batch {
    fn new(sequence: u64, limit: usize) -> Result<Self, WebError> {
        let mut buffer = LimitedBuffer::new(limit);
        write!(
            buffer,
            "{{\"type\":\"batch\",\"sequence\":\"{sequence}\",\"messages\":["
        )
        .map_err(|_| frame_error())?;
        Ok(Self {
            sequence,
            buffer,
            count: 0,
        })
    }
    pub fn push(&mut self, message: &impl Serialize) -> Result<(), WebError> {
        if self.count > 0 {
            self.buffer.write_all(b",").map_err(|_| frame_error())?;
        }
        serde_json::to_writer(&mut self.buffer, message).map_err(|_| frame_error())?;
        self.count += 1;
        Ok(())
    }
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
    fn finish(mut self) -> Result<String, WebError> {
        self.buffer.write_all(b"]}").map_err(|_| frame_error())?;
        String::from_utf8(self.buffer.bytes).map_err(|_| frame_error())
    }
}
fn frame_error() -> WebError {
    WebError::BadRequest("Invalid or oversized WebSocket frame; request a new snapshot".into())
}
