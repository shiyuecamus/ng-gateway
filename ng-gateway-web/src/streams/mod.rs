//! One-time upgrades and owned, bounded WebSocket lifetimes across all HTTP workers.

use chrono::Utc;
use ng_gateway_utils::hash;
use url::Url;
pub(crate) mod traffic;

use crate::{response::error::WebError, streams::traffic::StreamTraffic};
use actix_web::{
    http::{header, uri::Authority, Version},
    HttpRequest,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ng_gateway_contracts::management::{
    connection,
    identity::{AuthTicketEndpoint, AuthTicketView},
};
use ng_gateway_domain::{
    authentication::{
        AuthenticatedPrincipal, AuthenticatedSessionLease, AuthenticationAuthority, Permission,
    },
    domain::resource_quota::{
        websocket_admission::{WebSocketAdmissionQuotaSnapshot, WebSocketQuotaSource},
        websocket_traffic::WebSocketTrafficQuotaSnapshot,
        QuotaAmount, QuotaUsage,
    },
    error::{auth::AuthError, NGError, NGResult},
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    settings::{Authentication, WebSocketAdmissionQuotaLimits, WebSocketTrafficQuotaLimits},
};
use rand::{rngs::SysRng, TryRng};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    future::Future,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex as StdMutex, Weak,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, TryAcquireError},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const TICKET_PREFIX: &str = "ng-ticket.";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Endpoint {
    Monitor,
    Metrics,
}
impl From<AuthTicketEndpoint> for Endpoint {
    fn from(value: AuthTicketEndpoint) -> Self {
        match value {
            AuthTicketEndpoint::Monitor => Self::Monitor,
            AuthTicketEndpoint::Metrics => Self::Metrics,
        }
    }
}

impl Endpoint {
    pub(crate) fn permission(self) -> Permission {
        Permission::Any(vec![
            Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
            Permission::Scope(
                match self {
                    Self::Monitor => "monitor:read",
                    Self::Metrics => "metrics:read",
                }
                .into(),
            ),
        ])
    }
}
struct Ticket {
    endpoint: Endpoint,
    origin: String,
    expires: Instant,
    session: Arc<AuthenticatedSessionLease>,
}

impl Ticket {
    fn is_pending(&self, now: Instant) -> bool {
        self.expires > now && !self.session.cancellation.is_cancelled()
    }
}

/// Lifetime permits remain owned until the connection task has actually exited.
pub(crate) struct StreamAdmission {
    pub session: Arc<AuthenticatedSessionLease>,
    connection_permit: Option<OwnedSemaphorePermit>,
    session_permit: Option<OwnedSemaphorePermit>,
}

impl Drop for StreamAdmission {
    fn drop(&mut self) {
        drop(self.session_permit.take());
        drop(self.connection_permit.take());
    }
}

#[derive(Default)]
struct AdmissionMeasurements {
    ticket_peak: AtomicUsize,
    connection_peak: AtomicUsize,
    total_ticket_refusals: AtomicU64,
    session_ticket_refusals: AtomicU64,
    total_connection_refusals: AtomicU64,
    session_connection_refusals: AtomicU64,
}

fn record_refusal(counter: &AtomicU64) {
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        Some(value.saturating_add(1))
    });
}

fn record_peak(counter: &AtomicUsize, value: usize) {
    if value > counter.load(Ordering::Relaxed) {
        counter.fetch_max(value, Ordering::Relaxed);
    }
}

pub(crate) struct Streams {
    pub limits: Authentication,
    pub cancel: CancellationToken,
    pub(crate) close_timeout: Duration,
    pub(crate) traffic: Arc<StreamTraffic>,
    owner_id: Uuid,
    measured: AdmissionMeasurements,
    tickets: StdMutex<HashMap<String, Ticket>>,
    sessions: StdMutex<HashMap<Uuid, Weak<Semaphore>>>,
    capacity: Arc<Semaphore>,
    jobs: Mutex<JoinSet<()>>,
    fault: StdMutex<Option<String>>,
}
impl Streams {
    pub fn new(limits: Authentication, shutdown_timeout: Duration) -> NGResult<Arc<Self>> {
        WebSocketAdmissionQuotaLimits::from(&limits).validate()?;
        WebSocketTrafficQuotaLimits::from(&limits).validate()?;
        if limits.allowed_ws_origins.len() > 128
            || limits.allowed_ws_origins.iter().any(|origin| {
                origin.len() > 512
                    || Url::parse(origin).map_or(true, |url| {
                        !matches!(url.scheme(), "http" | "https")
                            || url.origin().ascii_serialization() != *origin
                    })
            })
        {
            return Err(NGError::ConfigurationError("WebSocket origins must be exact http(s) origins without wildcard, path or credentials".into()));
        }
        Ok(Arc::new(Self {
            capacity: Arc::new(Semaphore::new(limits.max_ws_connections)),
            close_timeout: Duration::from_millis(limits.ws_ack_timeout_ms).min(shutdown_timeout),
            limits,
            cancel: CancellationToken::new(),
            owner_id: Uuid::new_v4(),
            measured: AdmissionMeasurements::default(),
            traffic: Arc::new(StreamTraffic::default()),
            tickets: StdMutex::new(HashMap::new()),
            sessions: StdMutex::new(HashMap::new()),
            jobs: Mutex::new(JoinSet::new()),
            fault: StdMutex::new(None),
        }))
    }

    pub fn origin(&self, request: &HttpRequest) -> Result<String, WebError> {
        let mut origins = request.headers().get_all(header::ORIGIN);
        let origin = origins
            .next()
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| WebError::Forbidden("An allowed Origin is required".into()))?;
        if origins.next().is_some() {
            return Err(WebError::Forbidden("Ambiguous Origin".into()));
        }
        if origin.len() > 512 {
            return Err(WebError::BadRequest("Origin is too long".into()));
        }
        let url = Url::parse(origin).map_err(|_| WebError::Forbidden("Invalid Origin".into()))?;
        if !matches!(url.scheme(), "http" | "https") || url.origin().ascii_serialization() != origin
        {
            return Err(WebError::Forbidden("Invalid Origin".into()));
        }
        // Forwarded headers are not an authority source. Reverse proxies must declare
        // their public origins explicitly when their TLS boundary differs from this listener.
        let scheme = if request.app_config().secure() {
            "https"
        } else {
            "http"
        };
        // RFC 9113 §8.3.1: Actix carries HTTP/2 :authority in the URI.
        // The HTTPS ticket request and the HTTP/1.1 upgrade must agree even
        // when only the latter carries a Host field.
        let parse_authority = |value: &str| {
            if value.len() > 512 || value.contains('@') || value.parse::<Authority>().is_err() {
                return Err(WebError::Forbidden("Invalid request authority".into()));
            }
            Url::parse(&format!("{scheme}://{value}"))
                .map(|server| server.origin())
                .map_err(|_| WebError::Forbidden("Invalid request authority".into()))
        };
        let mut hosts = request.headers().get_all(header::HOST);
        let host = hosts
            .next()
            .map(|value| {
                parse_authority(
                    value
                        .to_str()
                        .map_err(|_| WebError::Forbidden("Invalid Host".into()))?,
                )
            })
            .transpose()?;
        if hosts.next().is_some() {
            return Err(WebError::Forbidden("Ambiguous Host".into()));
        }
        let target = match (request.version(), request.uri().authority()) {
            (Version::HTTP_2, Some(authority)) => {
                let target = parse_authority(authority.as_str())?;
                if host.is_some_and(|value| value != target) {
                    return Err(WebError::Forbidden(
                        "Conflicting request authorities".into(),
                    ));
                }
                target
            }
            _ => host.ok_or_else(|| WebError::Forbidden("Host is required".into()))?,
        };
        let same_origin = target == url.origin();
        if !same_origin
            && !self
                .limits
                .allowed_ws_origins
                .iter()
                .any(|allowed| allowed == origin)
        {
            return Err(WebError::Forbidden("Origin is not allowed".into()));
        }
        Ok(origin.into())
    }

    pub async fn issue(
        &self,
        principal: &AuthenticatedPrincipal,
        authority: &Arc<dyn AuthenticationAuthority>,
        endpoint: Endpoint,
        origin: String,
    ) -> Result<AuthTicketView, AuthError> {
        if self.cancel.is_cancelled() {
            return Err(AuthError::Unavailable("stream owner is stopping".into()));
        }
        if !authority
            .authorize(
                principal.user_id,
                principal.credential_generation,
                &endpoint.permission(),
            )
            .await?
            .allowed
        {
            return Err(AuthError::Forbidden);
        }
        // Retired tickets release their lease before a new session has to reserve a slot.
        {
            let mut tickets = self.tickets.lock().map_err(|_| unavailable())?;
            let now = Instant::now();
            tickets.retain(|_, ticket| ticket.is_pending(now));
        }
        let lease = authority.session_lease(principal).await?;
        let session_ms = principal
            .claims
            .exp
            .saturating_sub(Utc::now().timestamp())
            .saturating_mul(1000);
        let ttl = self
            .limits
            .ws_ticket_ttl_ms
            .min(u64::try_from(session_ms).map_err(|_| AuthError::InvalidSession)?);
        if ttl == 0 {
            return Err(AuthError::InvalidSession);
        }
        let mut bytes = [0; 32];
        SysRng
            .try_fill_bytes(&mut bytes)
            .map_err(|_| AuthError::Unavailable("ticket entropy is unavailable".into()))?;
        let token = URL_SAFE_NO_PAD.encode(bytes);
        let mut tickets = self.tickets.lock().map_err(|_| unavailable())?;
        if self.cancel.is_cancelled() {
            return Err(AuthError::Unavailable("stream owner is stopping".into()));
        }
        if lease.cancellation.is_cancelled() {
            return Err(AuthError::InvalidSession);
        }
        let now = Instant::now();
        tickets.retain(|_, ticket| ticket.is_pending(now));
        if tickets.len() >= self.limits.max_ws_tickets {
            record_refusal(&self.measured.total_ticket_refusals);
            return Err(AuthError::Capacity);
        }
        if tickets
            .values()
            .filter(|ticket| ticket.session.principal.claims.jti == principal.claims.jti)
            .count()
            >= self.limits.max_ws_tickets_per_session
        {
            record_refusal(&self.measured.session_ticket_refusals);
            return Err(AuthError::Capacity);
        }
        let digest = hash::sha256_hex(token.as_bytes());
        if tickets.contains_key(&digest) {
            return Err(unavailable());
        }
        tickets.insert(
            digest,
            Ticket {
                endpoint,
                origin,
                expires: Instant::now() + Duration::from_millis(ttl),
                session: lease,
            },
        );
        record_peak(&self.measured.ticket_peak, tickets.len());
        Ok(AuthTicketView {
            protocol: connection::STREAM_PROTOCOL.into(),
            ticket_protocol: format!("{TICKET_PREFIX}{token}"),
            expires_in_ms: ttl,
        })
    }

    pub async fn consume(
        &self,
        request: &HttpRequest,
        endpoint: Endpoint,
        authority: &Arc<dyn AuthenticationAuthority>,
    ) -> Result<StreamAdmission, WebError> {
        if self.cancel.is_cancelled() {
            return Err(WebError::ServiceUnavailable);
        }
        if !request.query_string().is_empty() {
            return Err(WebError::BadRequest(
                "WebSocket query credentials are not accepted".into(),
            ));
        }
        let origin = self.origin(request)?;
        let protocols = request
            .headers()
            .get(header::SEC_WEBSOCKET_PROTOCOL)
            .and_then(|value| value.to_str().ok())
            .ok_or(WebError::Unauthorized)?;
        if protocols.len() > 256 {
            return Err(WebError::Unauthorized);
        }
        let parts = protocols.split(',').map(str::trim).collect::<Vec<_>>();
        if parts.len() != 2 || !parts.contains(&connection::STREAM_PROTOCOL) {
            return Err(WebError::Unauthorized);
        }
        let token = parts
            .iter()
            .find_map(|part| part.strip_prefix(TICKET_PREFIX))
            .filter(|token| token.len() == 43)
            .ok_or(WebError::Unauthorized)?;
        let digest = hash::sha256_hex(token.as_bytes());
        // Consumption is atomic and irreversible, including failed endpoints/origins or quota.
        let ticket = self
            .tickets
            .lock()
            .map_err(|_| WebError::ServiceUnavailable)?
            .remove(&digest)
            .ok_or(WebError::Unauthorized)?;
        if ticket.endpoint != endpoint
            || ticket.origin != origin
            || !ticket.is_pending(Instant::now())
        {
            return Err(WebError::Unauthorized);
        }
        let principal = &ticket.session.principal;
        authority.session_lease(principal).await?;
        if !authority
            .authorize(
                principal.user_id,
                principal.credential_generation,
                &endpoint.permission(),
            )
            .await?
            .allowed
        {
            return Err(WebError::Forbidden("Stream permission was revoked".into()));
        }
        let connection = Arc::clone(&self.capacity)
            .try_acquire_owned()
            .inspect_err(|error| {
                if matches!(error, TryAcquireError::NoPermits) {
                    record_refusal(&self.measured.total_connection_refusals);
                }
            })
            .map_err(|_| WebError::TooManyRequests)?;
        record_peak(
            &self.measured.connection_peak,
            self.limits
                .max_ws_connections
                .saturating_sub(self.capacity.available_permits()),
        );
        let id = Uuid::parse_str(&principal.claims.jti).map_err(|_| WebError::Unauthorized)?;
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| WebError::ServiceUnavailable)?;
        sessions.retain(|_, value| value.strong_count() > 0);
        let semaphore = match sessions.get(&id).and_then(Weak::upgrade) {
            Some(semaphore) => semaphore,
            None => {
                let semaphore =
                    Arc::new(Semaphore::new(self.limits.max_ws_connections_per_session));
                sessions.insert(id, Arc::downgrade(&semaphore));
                semaphore
            }
        };
        let session_permit = semaphore
            .try_acquire_owned()
            .inspect_err(|error| {
                if matches!(error, TryAcquireError::NoPermits) {
                    record_refusal(&self.measured.session_connection_refusals);
                }
            })
            .map_err(|_| WebError::TooManyRequests)?;
        Ok(StreamAdmission {
            session: ticket.session,
            connection_permit: Some(connection),
            session_permit: Some(session_permit),
        })
    }

    pub async fn spawn(&self, task: impl Future<Output = ()> + 'static) -> Result<(), WebError> {
        let mut jobs = self.jobs.lock().await;
        if self.cancel.is_cancelled() {
            return Err(WebError::ServiceUnavailable);
        }
        while let Some(result) = jobs.try_join_next() {
            if let Err(error) = result {
                self.cancel.cancel();
                *self
                    .fault
                    .lock()
                    .map_err(|_| WebError::ServiceUnavailable)? = Some(error.to_string());
                return Err(WebError::ServiceUnavailable);
            }
        }
        jobs.spawn_local(task);
        Ok(())
    }

    /// Called after both the upgraded streams and the HTTP listener have
    /// joined. A still-owned lease cannot be recovered by clearing a counter.
    pub(crate) fn confirm_retirement(&self) -> NGResult<()> {
        let tickets = self
            .tickets
            .lock()
            .map_err(|_| NGError::ShutdownError("ticket registry is unavailable".into()))?
            .len();
        let available = self.capacity.available_permits();
        let pending = self
            .sample_websocket_traffic()
            .active_acknowledgements
            .used
            .0;
        if !self.capacity.is_closed()
            || available != self.limits.max_ws_connections
            || tickets != 0
            || pending != 0
        {
            return Err(NGError::ShutdownError(format!(
                "WebSocket shutdown incomplete: {tickets} tickets, {available}/{} connection permits returned, {pending} pending acknowledgements",
                self.limits.max_ws_connections
            )));
        }
        Ok(())
    }

    pub async fn stop(&self) -> NGResult<()> {
        self.cancel.cancel();
        self.capacity.close();
        self.tickets
            .lock()
            .map_err(|_| NGError::ShutdownError("ticket registry is unavailable".into()))?
            .clear();
        let mut jobs = self.jobs.lock().await;
        while let Some(result) = jobs.join_next().await {
            if let Err(error) = result {
                *self.fault.lock().map_err(|_| {
                    NGError::ShutdownError("stream fault registry is unavailable".into())
                })? = Some(error.to_string());
            }
        }
        if let Some(error) = self
            .fault
            .lock()
            .map_err(|_| NGError::ShutdownError("stream fault registry is unavailable".into()))?
            .as_ref()
        {
            return Err(NGError::ShutdownError(error.clone()));
        }
        Ok(())
    }
}

impl WebSocketQuotaSource for Streams {
    fn sample_websocket(&self) -> WebSocketAdmissionQuotaSnapshot {
        let usage = |used: usize, limit: usize, peak: &AtomicUsize| QuotaUsage {
            limit: limit.into(),
            used: used.into(),
            peak: peak.load(Ordering::Relaxed).max(used).into(),
            available: limit.saturating_sub(used).into(),
        };
        let connections = self.limits.max_ws_connections;
        let tickets = self.limits.max_ws_tickets;
        WebSocketAdmissionQuotaSnapshot {
            owner_id: self.owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: Utc::now(),
            accepting: !self.cancel.is_cancelled() && !self.capacity.is_closed(),
            tickets: self
                .tickets
                .try_lock()
                .ok()
                .map(|registry| usage(registry.len(), tickets, &self.measured.ticket_peak)),
            connections: usage(
                connections.saturating_sub(self.capacity.available_permits()),
                connections,
                &self.measured.connection_peak,
            ),
            max_tickets: tickets.into(),
            max_tickets_per_session: self.limits.max_ws_tickets_per_session.into(),
            ticket_ttl_ms: QuotaAmount(self.limits.ws_ticket_ttl_ms),
            max_connections_per_session: self.limits.max_ws_connections_per_session.into(),
            refused_total_tickets: QuotaAmount(
                self.measured.total_ticket_refusals.load(Ordering::Relaxed),
            ),
            refused_session_tickets: QuotaAmount(
                self.measured
                    .session_ticket_refusals
                    .load(Ordering::Relaxed),
            ),
            refused_total_connections: QuotaAmount(
                self.measured
                    .total_connection_refusals
                    .load(Ordering::Relaxed),
            ),
            refused_session_connections: QuotaAmount(
                self.measured
                    .session_connection_refusals
                    .load(Ordering::Relaxed),
            ),
        }
    }

    fn sample_websocket_traffic(&self) -> WebSocketTrafficQuotaSnapshot {
        self.traffic
            .sample(self.owner_id, !self.cancel.is_cancelled(), &self.limits)
    }
}
fn unavailable() -> AuthError {
    AuthError::Unavailable("stream registry is unavailable".into())
}

#[cfg(test)]
#[path = "../../tests/unit/websocket_origin.rs"]
mod origin_tests;
