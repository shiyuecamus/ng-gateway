//! Startup policy and runtime readback of the original WebSocket admission owner.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::{
    domain::resource_quota::websocket_traffic::WebSocketTrafficQuotaSnapshot,
    error::{NGError, NGResult},
    settings::{Authentication, Settings, WebSocketAdmissionQuotaLimits},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The original ticket and connection policy keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSocketAdmissionQuotaKey {
    /// Pending tickets on the original stream owner.
    MaxWsTickets,
    /// Pending tickets for one authenticated session.
    MaxWsTicketsPerSession,
    /// Configured maximum pending ticket lifetime.
    WsTicketTtlMs,
    /// Outstanding global WebSocket connection reservations.
    MaxWsConnections,
    /// Outstanding reservations for one session.
    MaxWsConnectionsPerSession,
}

impl WebSocketAdmissionQuotaKey {
    /// Exact value installed by the original stream owner.
    pub fn running(self, sample: &WebSocketAdmissionQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::MaxWsTickets => sample.max_tickets,
            Self::MaxWsTicketsPerSession => sample.max_tickets_per_session,
            Self::WsTicketTtlMs => sample.ticket_ttl_ms,
            Self::MaxWsConnections => sample.connections.limit,
            Self::MaxWsConnectionsPerSession => sample.max_connections_per_session,
        }
    }
}

impl GlobalQuotaKey for WebSocketAdmissionQuotaKey {
    type Values = WebSocketAdmissionQuotaLimits;
    const ALL: &'static [Self] = &[
        Self::MaxWsTickets,
        Self::MaxWsTicketsPerSession,
        Self::WsTicketTtlMs,
        Self::MaxWsConnections,
        Self::MaxWsConnectionsPerSession,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::MaxWsTickets => "max_ws_tickets",
            Self::MaxWsTicketsPerSession => "max_ws_tickets_per_session",
            Self::WsTicketTtlMs => "ws_ticket_ttl_ms",
            Self::MaxWsConnections => "max_ws_connections",
            Self::MaxWsConnectionsPerSession => "max_ws_connections_per_session",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::WsTicketTtlMs => QuotaUnit::Milliseconds,
            _ => QuotaUnit::Count,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let max = match self {
            Self::MaxWsConnections | Self::MaxWsConnectionsPerSession => {
                WebSocketAdmissionQuotaLimits::MAX_CONNECTIONS as u64
            }
            Self::MaxWsTickets | Self::MaxWsTicketsPerSession => {
                (usize::MAX as u64).min(i64::MAX as u64)
            }
            Self::WsTicketTtlMs => i64::MAX as u64,
        };
        (QuotaAmount(1), QuotaAmount(max))
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::MaxWsTickets => policy.max_ws_tickets.into(),
            Self::MaxWsTicketsPerSession => policy.max_ws_tickets_per_session.into(),
            Self::WsTicketTtlMs => QuotaAmount(policy.ws_ticket_ttl_ms),
            Self::MaxWsConnections => policy.max_ws_connections.into(),
            Self::MaxWsConnectionsPerSession => policy.max_ws_connections_per_session.into(),
        }
    }
}

/// Desired change to the original startup admission table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebSocketAdmissionQuotaPatch {
    /// Maximum pending tickets in the owner.
    pub max_ws_tickets: Option<QuotaAmount>,
    /// Maximum pending tickets in one session.
    pub max_ws_tickets_per_session: Option<QuotaAmount>,
    /// Maximum pending ticket lifetime in milliseconds.
    pub ws_ticket_ttl_ms: Option<QuotaAmount>,
    /// Maximum global admitted connections.
    pub max_ws_connections: Option<QuotaAmount>,
    /// Maximum admitted connections within one authenticated session.
    pub max_ws_connections_per_session: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for WebSocketAdmissionQuotaPatch {
    type Values = WebSocketAdmissionQuotaLimits;
    type Key = WebSocketAdmissionQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["web", "authentication"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::WebSocketAdmission;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        (&settings.web.authentication).into()
    }

    fn defaults() -> Self::Values {
        (&Authentication::default()).into()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy
            .validate()
            .map_err(|error| NGError::ConfigurationError(error.to_string()))
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.max_ws_tickets,
            self.max_ws_tickets_per_session,
            self.ws_ticket_ttl_ms,
            self.max_ws_connections,
            self.max_ws_connections_per_session,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            match key {
                WebSocketAdmissionQuotaKey::MaxWsTickets => {
                    policy.max_ws_tickets = usize::try_from(amount.0)?;
                }
                WebSocketAdmissionQuotaKey::MaxWsTicketsPerSession => {
                    policy.max_ws_tickets_per_session = usize::try_from(amount.0)?;
                }
                WebSocketAdmissionQuotaKey::WsTicketTtlMs => policy.ws_ticket_ttl_ms = amount.0,
                WebSocketAdmissionQuotaKey::MaxWsConnections => {
                    policy.max_ws_connections = usize::try_from(amount.0)?;
                }
                WebSocketAdmissionQuotaKey::MaxWsConnectionsPerSession => {
                    policy.max_ws_connections_per_session = usize::try_from(amount.0)?;
                }
            }
        }
        Self::validate(&policy)?;
        Ok(policy)
    }
}

/// Readback of the original owner without ticket or session identities.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSocketAdmissionQuotaSnapshot {
    /// Actual stream owner for this Web server activation.
    pub owner_id: Uuid,
    /// Revision of its immutable ticket and connection policy.
    pub policy_revision: QuotaAmount,
    /// UTC time of the readback.
    pub sampled_at: DateTime<Utc>,
    /// Whether the stream owner is accepting requests.
    pub accepting: bool,
    /// Entries held by the original upgrade ticket registry when sampleable.
    pub tickets: Option<QuotaUsage>,
    /// Global reservations and their observed peak, including transports awaiting retirement.
    pub connections: QuotaUsage,
    /// Installed ticket capacity even if the registry is locked.
    pub max_tickets: QuotaAmount,
    /// Installed ticket bound per authenticated session.
    pub max_tickets_per_session: QuotaAmount,
    /// Maximum ticket age, also subject to the parent session's expiry.
    pub ticket_ttl_ms: QuotaAmount,
    /// Connection permit bound per authenticated session.
    pub max_connections_per_session: QuotaAmount,
    /// Original global ticket count refusals.
    pub refused_total_tickets: QuotaAmount,
    /// Original per-session ticket refusals.
    pub refused_session_tickets: QuotaAmount,
    /// Original global connection permit refusals.
    pub refused_total_connections: QuotaAmount,
    /// Original per-session connection permit refusals.
    pub refused_session_connections: QuotaAmount,
}

impl WebSocketAdmissionQuotaSnapshot {
    /// Compare the actual activation to the desired startup fields.
    pub fn has_policy(&self, policy: &WebSocketAdmissionQuotaLimits) -> bool {
        WebSocketAdmissionQuotaKey::ALL
            .iter()
            .all(|&key| key.running(self) == key.configured(policy))
    }
}

/// Read the live original stream registry without retaining the whole Web server.
pub trait WebSocketQuotaSource: Send + Sync {
    /// Read installed ticket and connection quota state.
    fn sample_websocket(&self) -> WebSocketAdmissionQuotaSnapshot;

    /// Read the existing owner's actual traffic and acknowledgement state.
    fn sample_websocket_traffic(&self) -> WebSocketTrafficQuotaSnapshot;
}
