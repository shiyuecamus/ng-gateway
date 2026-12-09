//! The public northward JSON envelope.

use serde::{Deserialize, Serialize};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    sync::Arc,
};

/// Stable JSON envelope used by northward plugins for interop.
///
/// # Design
/// - **Exact**: the top-level shape declares the boot contract.
/// - **Routable**: `event.kind` is a stable string discriminator for mixed-topic scenarios.
/// - **Extensible**: `envelope` metadata is optional to allow minimal downlink inputs.
///
/// # JSON shape
/// ```json
/// {
///   "boot_contract": "boot",
///   "event": { "kind": "telemetry" },
///   "envelope": {
///     "ts_ms": 1734870900000,
///     "app": { "id": 1, "name": "my-app", "plugin_type": "pulsar" },
///     "device": { "id": 1001, "name": "dev-1", "type": null }
///   },
///   "payload": { "data": {} }
/// }
/// ```
///
/// # Important
/// The payload is intentionally stored under `payload.data` **without enum tagging**.
/// The discriminator is always `event.kind`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireEnvelope<T> {
    /// Exact boot contract.
    pub boot_contract: String,
    /// Event discriminator used for routing/matching.
    pub event: EnvelopeEvent,
    /// Optional metadata envelope (uplink typically includes it; downlink may omit it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub envelope: Option<EnvelopeMeta>,
    /// Payload wrapper.
    pub payload: WirePayload<T>,
}

/// Serialize the wire envelope while borrowing protocol and metadata values.
#[derive(Debug, Serialize)]
pub struct WireEnvelopeRef<'a, T> {
    /// Protocol contract identifier selected by the caller's codec.
    pub boot_contract: &'a str,
    /// Event discriminator used for routing.
    pub event: EnvelopeEvent,
    /// Metadata from the current application and device observation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub envelope: Option<&'a EnvelopeMeta>,
    /// Payload view whose data stays under the wire wrapper.
    pub payload: WirePayload<T>,
}

/// Zero-allocation borrowed wire envelope whose metadata strings are borrowed slices.
#[derive(Debug, Serialize)]
pub struct BorrowedWireEnvelope<'a, T> {
    /// Protocol contract identifier selected by the caller's codec.
    pub boot_contract: &'a str,
    /// Event discriminator used for routing.
    pub event: EnvelopeEvent,
    /// Borrowed metadata from the current application and device observation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub envelope: Option<EnvelopeMetaRef<'a>>,
    /// Payload view whose data stays under the wire wrapper.
    pub payload: WirePayload<T>,
}

/// Zero-allocation borrowed metadata envelope.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct EnvelopeMetaRef<'a> {
    /// Timestamp (unix ms).
    pub ts_ms: i64,
    /// Borrowed application identity.
    pub app: EnvelopeAppRef<'a>,
    /// Borrowed device identity.
    pub device: EnvelopeDeviceRef<'a>,
}

/// Zero-allocation borrowed application metadata.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct EnvelopeAppRef<'a> {
    /// App id in gateway.
    pub id: i32,
    /// App name.
    pub name: &'a str,
    /// Plugin type string (e.g. "pulsar").
    pub plugin_type: &'a str,
}

/// Zero-allocation borrowed device metadata.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct EnvelopeDeviceRef<'a> {
    /// Device id in gateway.
    pub id: i32,
    /// Device name.
    pub name: &'a str,
    /// Optional device type.
    pub r#type: Option<&'a str>,
}

/// Envelope event discriminator.
#[derive(Debug, Clone, Serialize, Deserialize, Copy)]
#[serde(deny_unknown_fields)]
pub struct EnvelopeEvent {
    /// Stable event kind string (snake_case).
    pub kind: EnvelopeKind,
}

/// Stable envelope kind discriminator.
///
/// Unknown kinds are rejected. This protocol does not expose a pass-through compatibility mode.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvelopeKind {
    /// A device connected to the gateway.
    DeviceConnected,
    /// A device disconnected from the gateway.
    DeviceDisconnected,
    /// Observed telemetry values.
    Telemetry,
    /// Device attributes supplied by the gateway.
    Attributes,
    /// A reported alarm event.
    Alarm,
    /// A gateway reply to an RPC request.
    RpcResponse,
    /// The reported result of a point write.
    WritePointResponse,
    /// An incoming point-write request.
    WritePoint,
    /// An incoming command request.
    CommandReceived,
    /// An incoming reply to an RPC request.
    RpcResponseReceived,
}

impl Display for EnvelopeKind {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter.write_str(self.as_str())
    }
}

impl EnvelopeKind {
    /// Return the stable string representation (snake_case).
    pub const fn as_str(&self) -> &'static str {
        match self {
            EnvelopeKind::DeviceConnected => "device_connected",
            EnvelopeKind::DeviceDisconnected => "device_disconnected",
            EnvelopeKind::Telemetry => "telemetry",
            EnvelopeKind::Attributes => "attributes",
            EnvelopeKind::Alarm => "alarm",
            EnvelopeKind::RpcResponse => "rpc_response",
            EnvelopeKind::WritePointResponse => "write_point_response",
            EnvelopeKind::WritePoint => "write_point",
            EnvelopeKind::CommandReceived => "command_received",
            EnvelopeKind::RpcResponseReceived => "rpc_response_received",
        }
    }
}

/// Envelope payload wrapper.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WirePayload<T> {
    /// Event payload data.
    pub data: T,
}

/// Metadata envelope for observability and templating.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvelopeMeta {
    /// Timestamp (unix ms).
    pub ts_ms: i64,
    /// Application identity.
    pub app: EnvelopeApp,
    /// Device identity.
    pub device: EnvelopeDevice,
}

/// Application metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvelopeApp {
    /// App id in gateway.
    pub id: i32,
    /// App name.
    pub name: Arc<str>,
    /// Plugin type string (e.g. "pulsar").
    pub plugin_type: Arc<str>,
}

/// Device metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvelopeDevice {
    /// Device id in gateway.
    pub id: i32,
    /// Device name.
    pub name: Arc<str>,
    /// Optional device type.
    #[serde(default)]
    pub r#type: Option<Arc<str>>,
}
