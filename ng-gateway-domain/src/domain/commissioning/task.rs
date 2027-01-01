//! User-initiated, non-resumable discovery work and its public progress.

use super::{limits::Capacity, DraftVersion};
use ng_gateway_models::commissioning::{Problem, Protocol};
use serde::Serialize;
use serde_json::Value;
use std::net::{IpAddr, SocketAddr};
use url::Url;
use uuid::Uuid;

/// The client can choose a target, but only deployment policy can authorize its route.
#[derive(Clone, Debug)]
pub enum Start {
    /// Observation of an existing association; there is no transport address.
    Observe {
        duration_secs: u32,
        device: Option<String>,
    },
    /// One known lab endpoint. All other session details are server-owned.
    Connect {
        endpoint: SocketAddr,
        duration_secs: u32,
    },
}

/// Additional operations on an accepted, non-production session.
#[derive(Clone, Debug)]
pub enum Operation {
    /// Discovery service at the original endpoint.
    Services,
    /// Immediate children of one selected native root.
    Browse { parent: String },
    /// Complete, independently replayable MMS capture for the selected logical devices.
    Mms { domains: Vec<String> },
    /// Qualified, explicitly requested IEC interrogation.
    Interrogate {
        ca: u16,
        qualifier: u8,
        counter: bool,
    },
}

/// A terminal outcome never implies that the station's entire engineering graph is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Waiting for the native issuer.
    Preparing,
    /// Resolving the configured association.
    Connecting,
    /// Lab association is available for another explicit operation.
    Connected,
    /// Receiving existing production traffic.
    Observing,
    /// Requested native work is in progress.
    Reading,
    /// Stop accepted. Cleanup has not yet completed.
    Stopping,
    /// Terminal and all resources are confirmed retired.
    Completed,
    /// Retired with an explicit gap or missing coverage.
    Partial,
    /// The user discarded an operation before completion.
    Cancelled,
    /// The original lease elapsed.
    Expired,
    /// A protocol, validation or storage step failed.
    Failed,
    /// An exclusive resource could not prove its retirement.
    CleanupUnconfirmed,
}

impl Phase {
    /// A lease with uncertain cleanup is still exclusive.
    pub fn released(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Partial | Self::Cancelled | Self::Expired | Self::Failed
        )
    }
}

/// Retained command result. Only persisted sources can be used for selection.
#[derive(Clone, Debug)]
pub struct Progress {
    /// Server-issued task identity.
    pub id: Uuid,
    /// Latest revision after this task's own writes.
    pub version: DraftVersion,
    /// Current lifecycle.
    pub phase: Phase,
    /// Exact monotonic incarnation of this native operation.
    pub generation: Option<String>,
    /// Wall-clock display of the original monotonic deadline.
    pub expires_ms: i64,
    /// Number of unique native candidates captured.
    pub entries: u32,
    /// Coverage gaps are never inferred from an empty result.
    pub gaps: u32,
    /// Most recently sealed source identity, if present.
    pub source_id: Option<Uuid>,
    /// Last bounded operation diagnostic.
    pub detail: Option<String>,
    /// Safe typed reason, independent of partner-provided diagnostic text.
    pub problem: Option<Problem>,
    /// True only after login and a successful directory service response on this task.
    pub browsed: bool,
    /// Whether to offer the corresponding commands.
    pub services: bool,
    pub directory: bool,
    pub interrogation: bool,
    /// Negotiated, isolated domain capture is available.
    pub mms: bool,
}

/// Installed channel facts for binding a task. No raw credentials are returned to a browser.
pub struct ChannelScope {
    /// Selected driver.
    pub driver_id: i32,
    /// Current desired revision.
    pub desired: i64,
    /// The requested installed state.
    pub enabled: bool,
    /// Present only for an explicitly authorized inactive lab target.
    pub configuration: Option<Value>,
    /// Actual device scope from the installed configuration.
    pub device: Option<Value>,
}

/// A production destination is compared without a resolver request. Unresolved
/// aliases cannot authorize an additional engineering connection on that service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StationAddress {
    /// Literal configured host and port.
    Literal(SocketAddr),
    /// Host name or malformed address. The port may still be known.
    Unknown(Option<u16>),
    /// Non-TCP transport with no eligible temporary connection.
    NonTcp,
}

impl StationAddress {
    /// Extract only the effective target. Never resolve, redirect, or retain credentials.
    pub fn read(protocol: Protocol, config: &Value) -> Self {
        let parse = |host: &str, port: u16| match host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
        {
            Ok(ip) if port != 0 => Self::Literal(SocketAddr::new(ip.to_canonical(), port)),
            _ => Self::Unknown((port != 0).then_some(port)),
        };
        let tcp = |data: &Value, default: Option<u16>| {
            let port = match data.get("port") {
                Some(v) => v.as_u64().and_then(|number| u16::try_from(number).ok()),
                None => default,
            };
            match (data.get("host").and_then(Value::as_str), port) {
                (Some(host), Some(port)) => parse(host, port),
                _ => Self::Unknown(port),
            }
        };
        match protocol {
            Protocol::Iec104 => tcp(config, Some(2404)),
            Protocol::Iec61850
                if config.get("protocol").and_then(Value::as_str) == Some("goose") =>
            {
                Self::NonTcp
            }
            Protocol::Iec61850 => config
                .get("transport")
                .map_or(Self::Unknown(None), |value| tcp(value, None)),
            Protocol::OpcUa => {
                let Some(url) = config
                    .get("url")
                    .and_then(Value::as_str)
                    .and_then(|s| Url::parse(s).ok())
                else {
                    return Self::Unknown(None);
                };
                if url.scheme() != "opc.tcp" {
                    return Self::Unknown(None);
                }
                parse(
                    url.host_str().unwrap_or_default(),
                    url.port().unwrap_or(4840),
                )
            }
        }
    }

    /// A different port does not prove a distinct physical device at the same address.
    pub fn overlaps(self, other: SocketAddr) -> bool {
        match self {
            Self::Literal(address) => address.ip() == other.ip().to_canonical(),
            Self::Unknown(port) => port.is_none_or(|value| value == other.port()),
            Self::NonTcp => false,
        }
    }
}

/// One verified, installed native image with a reviewed discovery protocol.
pub struct Driver {
    pub id: i32,
    pub name: String,
    pub protocol: Protocol,
    pub version: String,
    pub observe: bool,
    pub isolated: bool,
    pub services: bool,
    pub browse: bool,
    pub interrogate: bool,
    pub mms: bool,
    pub methods: bool,
}

/// Non-secret, read-only policy hints. Every actual command is authorized again.
pub struct Options {
    pub capacity: Capacity,
    pub edit: bool,
    pub publish: bool,
    pub controls: bool,
    pub verify: bool,
    pub observe: bool,
    pub isolated: bool,
    pub task_seconds: u32,
    pub max_candidates: usize,
    pub page: usize,
    pub max_input_bytes: usize,
    pub drivers: Vec<Driver>,
    pub targets: Vec<(Protocol, SocketAddr, bool)>,
}
