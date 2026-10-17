use super::types::{AlarmSeverity, DropPolicy, TargetType};
use crate::{
    sample::PointSample,
    southward::types::{AccessMode, DataPointType, DataType},
    transform::Transform,
    value::NGValue,
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use sea_orm::FromJsonQueryResult;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fmt::Debug, sync::Arc};
use uuid::Uuid;

/// Exact method for a sub-device point write carried by an RPC transport.
pub const POINT_WRITE_RPC_METHOD: &str = "ng.point.write";

/// Command message received from platform
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Command {
    /// Monotonic receipt at the protocol ingress; serialization cannot transfer a local clock.
    #[serde(skip, default = "std::time::Instant::now")]
    pub received_at: std::time::Instant,
    /// Transport/platform response correlation only; never a durable business identity.
    pub correlation_id: String,
    /// Caller-owned business identity. Sub-device control without it must be rejected by the host.
    pub idempotency_key: Option<String>,
    /// Command type/name
    pub key: String,
    /// Target type
    pub target_type: TargetType,
    /// Device identifier
    pub device_id: Option<i32>,
    /// Device name
    pub device_name: Option<String>,
    /// Command parameters
    pub params: Option<serde_json::Value>,
    /// Command expiration time
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Timestamp when command was issued
    pub timestamp: DateTime<Utc>,
}

impl Command {
    /// Create new command
    pub fn new(
        correlation_id: String,
        idempotency_key: Option<String>,
        key: String,
        target_type: TargetType,
        device_id: i32,
        device_name: String,
        params: serde_json::Value,
    ) -> Self {
        Self {
            received_at: std::time::Instant::now(),
            correlation_id,
            idempotency_key,
            key,
            target_type,
            device_id: Some(device_id),
            device_name: Some(device_name),
            params: Some(params),
            timeout_ms: None,
            timestamp: Utc::now(),
        }
    }

    /// Set command timeout
    pub fn with_timeout(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    #[inline]
    /// Check if command has expired
    pub fn is_expired(&self) -> bool {
        self.timeout_ms.is_some_and(|timeout| {
            self.received_at.elapsed() >= std::time::Duration::from_millis(timeout)
        })
    }
}

/// Write-point request (control-plane): a northward plugin asks Gateway to write a single point.
///
/// # Notes
/// - `point_id` is the stable primary key in gateway runtime.
/// - `value` uses `NGValue` to avoid JSON allocations on the hot path.
/// - `timeout_ms` is an overall upper bound that gateway may split across queueing + driver I/O.
#[derive(Debug, Clone)]
pub struct WritePoint {
    /// Monotonic receipt retained through plugin and host queues, never accepted from JSON.
    pub received_at: std::time::Instant,
    /// Request identifier for correlating async response.
    pub request_id: String,
    /// Stable caller-owned business intent key, independent of the reply correlation identifier.
    pub idempotency_key: String,
    /// Target point identifier.
    pub point_id: i32,
    /// Native typed value; its declared type is mandatory on the JSON boundary.
    pub value: NGValue,
    /// Timestamp when the request was created at the plugin boundary.
    pub timestamp: DateTime<Utc>,
    /// Optional overall timeout in milliseconds.
    pub timeout_ms: Option<u64>,
}

impl Serialize for WritePoint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if matches!(&self.value, NGValue::Float32(value) if !value.is_finite())
            || matches!(&self.value, NGValue::Float64(value) if !value.is_finite())
        {
            return Err(serde::ser::Error::custom(
                "non-finite control value is forbidden",
            ));
        }
        let mut wire = serializer
            .serialize_struct("WritePoint", if self.timeout_ms.is_some() { 7 } else { 6 })?;
        serde::ser::SerializeStruct::serialize_field(&mut wire, "requestId", &self.request_id)?;
        serde::ser::SerializeStruct::serialize_field(
            &mut wire,
            "idempotencyKey",
            &self.idempotency_key,
        )?;
        serde::ser::SerializeStruct::serialize_field(&mut wire, "pointId", &self.point_id)?;
        serde::ser::SerializeStruct::serialize_field(
            &mut wire,
            "valueType",
            &self.value.data_type(),
        )?;
        serde::ser::SerializeStruct::serialize_field(&mut wire, "value", &self.value)?;
        serde::ser::SerializeStruct::serialize_field(&mut wire, "timestamp", &self.timestamp)?;
        if let Some(timeout) = self.timeout_ms {
            serde::ser::SerializeStruct::serialize_field(&mut wire, "timeoutMs", &timeout)?;
        }
        serde::ser::SerializeStruct::end(wire)
    }
}

/// JSON control values have one declared type; old untyped payloads are rejected.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WritePointWire {
    request_id: String,
    idempotency_key: String,
    point_id: i32,
    value_type: DataType,
    value: serde_json::Value,
    timestamp: DateTime<Utc>,
    timeout_ms: Option<u64>,
}

impl<'de> Deserialize<'de> for WritePoint {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let received_at = std::time::Instant::now();
        let wire = WritePointWire::deserialize(deserializer)?;
        if wire.idempotency_key.trim().is_empty()
            || wire.idempotency_key.len() > 256
            || wire.idempotency_key.chars().any(char::is_control)
        {
            return Err(serde::de::Error::custom(
                "idempotencyKey requires 1..=256 UTF-8 bytes without control characters",
            ));
        }
        let value = if wire.value_type == DataType::Binary {
            let encoded = wire.value.as_str().ok_or_else(|| {
                serde::de::Error::custom(
                    "binary write value must be its default hexadecimal JSON encoding",
                )
            })?;
            NGValue::Binary(Bytes::from(
                hex::decode(encoded).map_err(serde::de::Error::custom)?,
            ))
        } else {
            NGValue::try_from_json_scalar(wire.value_type, &wire.value).ok_or_else(|| {
                serde::de::Error::custom("write value does not match its declared valueType")
            })?
        };
        Ok(Self {
            received_at,
            request_id: wire.request_id,
            idempotency_key: wire.idempotency_key,
            point_id: wire.point_id,
            value,
            timestamp: wire.timestamp,
            timeout_ms: wire.timeout_ms,
        })
    }
}

/// Write-point response (Gateway -> northward plugin).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WritePointResponse {
    /// Correlates to `WritePoint.request_id`.
    pub request_id: String,
    /// Target point identifier.
    pub point_id: i32,
    /// Target device identifier (for routing/logging convenience).
    pub device_id: i32,
    /// Target device name (stable snapshot at response time).
    ///
    /// # Notes
    /// - This is provided for northward plugins so they can publish platform-facing
    ///   payloads without performing extra runtime lookups.
    /// - For hot paths, `Arc<str>` is used to keep clones cheap.
    #[serde(with = "arc_str_serde")]
    pub device_name: Arc<str>,
    /// Point key used for platform payload mapping (stable snapshot at response time).
    ///
    /// # Notes
    /// - `point_key` is the semantic identifier used by most northward protocols (e.g. MQTT JSON keys).
    /// - This is included to support best-practice "reported state" publishing without additional lookups.
    #[serde(with = "arc_str_serde")]
    pub point_key: Arc<str>,
    /// Durable execution evidence or a rejection before registration.
    pub result: WritePointResult,
    /// Time of the response snapshot, not a claim of field completion.
    pub completed_at: DateTime<Utc>,
}

/// Registration failures and protocol outcomes are disjoint representations.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum WritePointResult {
    Operation {
        receipt: crate::control_operation::ControlReceipt,
    },
    Rejected {
        error: WritePointError,
    },
}

impl WritePointResponse {
    /// Report an admission failure; no operation or successful field value is invented.
    pub fn rejected(
        request_id: String,
        point_id: i32,
        device_id: i32,
        device_name: Arc<str>,
        point_key: Arc<str>,
        error: WritePointError,
        completed_at: DateTime<Utc>,
    ) -> Self {
        Self {
            request_id,
            point_id,
            device_id,
            device_name,
            point_key,
            result: WritePointResult::Rejected { error },
            completed_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WritePointError {
    pub kind: WritePointErrorKind,
    pub message: String,
}

impl WritePointError {
    /// Create a [`WritePointError`] with a kind and a human-readable message.
    ///
    /// This helper is designed for hot-path code where we want to construct errors
    /// without introducing additional allocation patterns beyond the final `String`.
    #[inline]
    pub fn new(kind: WritePointErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum WritePointErrorKind {
    // ===== Gateway validation =====
    NotFound,
    NotWriteable,
    TypeMismatch,
    OutOfRange,
    NotConnected,
    // ===== Queueing/serialization =====
    QueueTimeout,
    /// Rejected before execution because an admission budget is exhausted.
    ResourceExhausted,
    /// Rejected because the payload is invalid or exceeds a single-request limit.
    InvalidRequest,
    // ===== Driver execution =====
    DriverError,
}

/// Device connected data message
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceConnectedData {
    /// Device identifier
    pub device_id: i32,
    /// Device name
    pub device_name: String,
    /// Device type
    pub device_type: String,
}

/// Device disconnected data message
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceDisconnectedData {
    /// Device identifier
    pub device_id: i32,
    /// Device name
    pub device_name: String,
    /// Device type
    pub device_type: String,
}

/// Telemetry data message
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryData {
    /// Device identifier
    pub device_id: i32,
    /// Device name
    pub device_name: String,
    /// Timestamp of the data
    pub timestamp: DateTime<Utc>,
    /// Telemetry values as point-id keyed updates.
    ///
    /// `point_id` is the primary key for all hot-path operations.
    pub values: Vec<PointSample>,
    /// Additional metadata
    #[serde(default)]
    pub metadata: HashMap<String, serde_json::Value>,
}

impl TelemetryData {
    /// Create new telemetry data with `Utc::now()` as the batch timestamp.
    pub fn new(device_id: i32, device_name: impl Into<String>, values: Vec<PointSample>) -> Self {
        Self {
            device_id,
            device_name: device_name.into(),
            timestamp: Utc::now(),
            values,
            metadata: HashMap::new(),
        }
    }

    /// Create new telemetry data with an explicit batch timestamp.
    ///
    /// Use this when the caller already holds a meaningful timestamp (e.g. derived
    /// from per-point source timestamps) to avoid an extra `Utc::now()` call.
    pub fn new_with_ts(
        device_id: i32,
        device_name: impl Into<String>,
        timestamp: DateTime<Utc>,
        values: Vec<PointSample>,
    ) -> Self {
        Self {
            device_id,
            device_name: device_name.into(),
            timestamp,
            values,
            metadata: HashMap::new(),
        }
    }

    /// Add metadata to the telemetry data
    pub fn with_metadata(mut self, metadata: HashMap<String, serde_json::Value>) -> Self {
        self.metadata = metadata;
        self
    }

    /// Serialize to JSON bytes with zero-copy optimization
    pub fn to_json_bytes(&self) -> Result<Bytes, serde_json::Error> {
        let json = serde_json::to_vec(self)?;
        Ok(Bytes::from(json))
    }
}

/// Attribute data message
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttributeData {
    /// Device identifier
    pub device_id: i32,
    /// Device name
    pub device_name: String,
    /// Timestamp of the attributes
    pub timestamp: DateTime<Utc>,
    /// Client-side attributes (point-id keyed updates).
    #[serde(default)]
    pub client_attributes: Vec<PointSample>,
    /// Shared attributes (point-id keyed updates).
    #[serde(default)]
    pub shared_attributes: Vec<PointSample>,
    /// Server-side attributes (point-id keyed updates).
    #[serde(default)]
    pub server_attributes: Vec<PointSample>,
}

impl AttributeData {
    /// Create new attribute data with client attributes.
    pub fn new_client_attributes(
        device_id: i32,
        device_name: impl Into<String>,
        attributes: Vec<PointSample>,
    ) -> Self {
        Self {
            device_id,
            device_name: device_name.into(),
            timestamp: Utc::now(),
            client_attributes: attributes,
            shared_attributes: Vec::new(),
            server_attributes: Vec::new(),
        }
    }

    /// Create new attribute data with client attributes and an explicit batch timestamp.
    ///
    /// Use this when the caller already holds a meaningful timestamp (e.g. derived
    /// from per-point source timestamps) to avoid an extra `Utc::now()` call.
    pub fn new_client_attributes_with_ts(
        device_id: i32,
        device_name: impl Into<String>,
        timestamp: DateTime<Utc>,
        attributes: Vec<PointSample>,
    ) -> Self {
        Self {
            device_id,
            device_name: device_name.into(),
            timestamp,
            client_attributes: attributes,
            shared_attributes: Vec::new(),
            server_attributes: Vec::new(),
        }
    }

    /// Create new attribute data with shared attributes.
    pub fn new_shared_attributes(
        device_id: i32,
        device_name: impl Into<String>,
        attributes: Vec<PointSample>,
    ) -> Self {
        Self {
            device_id,
            device_name: device_name.into(),
            timestamp: Utc::now(),
            client_attributes: Vec::new(),
            shared_attributes: attributes,
            server_attributes: Vec::new(),
        }
    }

    /// Serialize to JSON bytes
    pub fn to_json_bytes(&self) -> Result<Bytes, serde_json::Error> {
        let json = serde_json::to_vec(self)?;
        Ok(Bytes::from(json))
    }
}

/// RPC request message
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    /// Target type
    pub target_type: TargetType,
    /// Request identifier
    pub request_id: Uuid,
    /// Device identifier
    pub device_id: i32,
    /// Device name
    pub device_name: String,
    /// Request method
    pub method: String,
    /// Request parameters
    pub params: Option<serde_json::Value>,
}

/// Server RPC response message
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerRpcResponse {
    /// Request identifier this response corresponds to
    /// NOTE: Use String to align with platform-specific request id formats (e.g. ThingsBoard numeric ids)
    pub request_id: String,
    /// Target type
    pub target_type: TargetType,
    /// Response result (success)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// Error information (failure)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Timestamp of the response
    pub timestamp: DateTime<Utc>,
}

/// Client RPC response message
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientRpcResponse {
    /// Device identifier
    pub device_id: i32,
    /// Device name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    /// Request identifier this response corresponds to
    /// NOTE: Use String to align with platform-specific request id formats (e.g. ThingsBoard numeric ids)
    pub request_id: String,
    /// Target type
    pub target_type: TargetType,
    /// Response result (success)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// Error information (failure)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Timestamp of the response
    pub timestamp: DateTime<Utc>,
}

impl ClientRpcResponse {
    /// Create successful RPC response
    pub fn success(
        request_id: String,
        target_type: TargetType,
        device_id: i32,
        device_name: Option<String>,
        result: serde_json::Value,
    ) -> Self {
        Self {
            request_id,
            target_type,
            device_id,
            device_name,
            result: Some(result),
            error: None,
            timestamp: Utc::now(),
        }
    }

    /// Create error RPC response
    pub fn error(
        request_id: String,
        target_type: TargetType,
        device_id: i32,
        device_name: Option<String>,
        error: String,
    ) -> Self {
        Self {
            request_id,
            target_type,
            device_id,
            device_name,
            result: None,
            error: Some(error),
            timestamp: Utc::now(),
        }
    }

    pub fn is_success(&self) -> bool {
        self.error.is_none()
    }

    /// Serialize to JSON bytes
    pub fn to_json_bytes(&self) -> Result<Bytes, serde_json::Error> {
        let json = serde_json::to_vec(self)?;
        Ok(Bytes::from(json))
    }
}

/// Alarm data message
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlarmData {
    /// Device identifier
    pub device_id: i32,
    /// Device name
    pub device_name: String,
    /// Alarm type identifier
    pub alarm_type: String,
    /// Alarm severity level
    pub severity: AlarmSeverity,
    /// Human-readable alarm message
    pub message: String,
    /// Additional alarm details
    pub details: HashMap<String, serde_json::Value>,
    /// Timestamp when alarm was triggered
    pub timestamp: DateTime<Utc>,
    /// Whether the alarm has been cleared
    pub cleared: bool,
}

impl AlarmData {
    /// Create new alarm
    pub fn new(
        device_id: i32,
        device_name: String,
        alarm_type: String,
        severity: AlarmSeverity,
        message: String,
    ) -> Self {
        Self {
            device_id,
            device_name,
            alarm_type,
            severity,
            message,
            details: HashMap::new(),
            timestamp: Utc::now(),
            cleared: false,
        }
    }

    /// Mark alarm as cleared
    pub fn clear(mut self) -> Self {
        self.cleared = true;
        self
    }

    /// Add details to the alarm
    pub fn with_details(mut self, details: HashMap<String, serde_json::Value>) -> Self {
        self.details = details;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, FromJsonQueryResult)]
#[serde(rename_all = "camelCase")]
pub struct QueuePolicy {
    #[serde(default = "QueuePolicy::default_capacity")]
    pub capacity: u32,
    #[serde(default = "QueuePolicy::default_drop_policy")]
    pub drop_policy: DropPolicy,
    #[serde(default = "QueuePolicy::default_block_duration_ms")]
    pub block_duration: u64,
    /// Enable buffer queue for unconnected state
    #[serde(default = "QueuePolicy::default_buffer_enabled")]
    pub buffer_enabled: bool,
    /// Buffer queue capacity (max number of items to buffer)
    #[serde(default = "QueuePolicy::default_buffer_capacity")]
    pub buffer_capacity: u32,
    /// Buffer expiration time in milliseconds (0 means no expiration)
    #[serde(default = "QueuePolicy::default_buffer_expire_ms")]
    pub buffer_expire_ms: u64,
    /// Maximum point identities retained for this destination.
    pub latest_capacity: u32,
    /// Maximum retained latest-state bytes for this destination.
    pub latest_max_bytes: u64,
    /// Maximum deliveries awaiting final confirmation.
    pub delivery_max_in_flight: u32,
    /// Maximum encoded bytes in one delivery (including all fragments).
    pub delivery_max_payload_bytes: u64,
    /// Admission and completion share this overall time budget.
    pub delivery_timeout_ms: u64,
    /// Delay before retrying an unconfirmed latest state.
    pub delivery_retry_ms: u64,
}

impl Default for QueuePolicy {
    fn default() -> Self {
        Self {
            capacity: Self::default_capacity(),
            drop_policy: Self::default_drop_policy(),
            block_duration: Self::default_block_duration_ms(),
            buffer_enabled: Self::default_buffer_enabled(),
            buffer_capacity: Self::default_buffer_capacity(),
            buffer_expire_ms: Self::default_buffer_expire_ms(),
            latest_capacity: 10_000,
            latest_max_bytes: 32 * 1024 * 1024,
            delivery_max_in_flight: 16,
            delivery_max_payload_bytes: 256 * 1024,
            delivery_timeout_ms: 30_000,
            delivery_retry_ms: 1000,
        }
    }
}

impl QueuePolicy {
    /// Reject invalid resource budgets before starting any destination workers.
    pub fn validate(&self) -> crate::error::NorthwardResult<()> {
        let in_flight_bytes = self
            .delivery_max_payload_bytes
            .checked_mul(u64::from(self.delivery_max_in_flight))
            .and_then(|bytes| bytes.checked_mul(2));
        if self.capacity == 0
            || self.latest_capacity == 0
            || self.latest_capacity > 1_000_000
            || self.latest_max_bytes == 0
            || self.latest_max_bytes > 1024 * 1024 * 1024
            || self.delivery_max_in_flight < 2
            || self.delivery_max_in_flight > 1024
            || self.delivery_max_payload_bytes == 0
            || in_flight_bytes.is_none_or(|bytes| bytes >= self.latest_max_bytes)
            || self.delivery_timeout_ms == 0
            || self.delivery_timeout_ms > 300_000
            || self.delivery_retry_ms == 0
            || self.delivery_retry_ms > 300_000
        {
            return Err(crate::error::NorthwardError::ConfigurationError {
                message: "invalid latest-state delivery budget: positive limits, at least two delivery slots, and in-flight payloads within the byte budget are required".into(),
            });
        }
        Ok(())
    }
    fn default_capacity() -> u32 {
        1000
    }

    fn default_drop_policy() -> DropPolicy {
        DropPolicy::Discard
    }

    fn default_block_duration_ms() -> u64 {
        1000
    }

    fn default_buffer_enabled() -> bool {
        true
    }

    fn default_buffer_capacity() -> u32 {
        1000
    }

    fn default_buffer_expire_ms() -> u64 {
        300_000 // 5 minutes
    }
}

impl sea_orm::IntoActiveValue<QueuePolicy> for QueuePolicy {
    fn into_active_value(self) -> sea_orm::ActiveValue<QueuePolicy> {
        sea_orm::ActiveValue::Set(self)
    }
}

/// Serde adapter for `Arc<str>` fields.
///
/// `Arc<str>` does not implement serde traits by default, but we want the type for
/// low-allocation clones on hot paths. This adapter serializes it as a normal string.
mod arc_str_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::sync::Arc;

    pub fn serialize<S>(v: &Arc<str>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(v.as_ref())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Arc<str>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(Arc::<str>::from(s))
    }

    pub mod option {
        use super::*;
        use serde::Deserialize;

        pub fn serialize<S>(v: &Option<Arc<str>>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            match v {
                Some(s) => serializer.serialize_some(s.as_ref()),
                None => serializer.serialize_none(),
            }
        }

        pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Arc<str>>, D::Error>
        where
            D: Deserializer<'de>,
        {
            let opt = Option::<String>::deserialize(deserializer)?;
            Ok(opt.map(Arc::<str>::from))
        }
    }
}

/// Point metadata snapshot for northward consumption.
///
/// This struct is intended to be:
/// - **Read-only** for plugins
/// - **Cheap to clone** via `Arc<PointMeta>`
/// - **Stable** across core internal refactors
///
/// All strings are stored as `Arc<str>` to reduce cloning cost.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PointMeta {
    /// Point identifier (primary key).
    pub point_id: i32,
    /// Channel identifier.
    pub channel_id: i32,
    /// Channel name.
    #[serde(with = "arc_str_serde")]
    pub channel_name: Arc<str>,
    /// Device identifier.
    pub device_id: i32,
    /// Device name.
    #[serde(with = "arc_str_serde")]
    pub device_name: Arc<str>,
    /// Point display name.
    #[serde(with = "arc_str_serde")]
    pub point_name: Arc<str>,
    /// Point key used for protocol encoding and UI display.
    #[serde(with = "arc_str_serde")]
    pub point_key: Arc<str>,
    /// Strong data type definition for this point.
    pub data_type: DataType,
    /// Semantic point category (telemetry vs attribute).
    ///
    /// # Notes
    /// This mirrors the southward `RuntimePoint::r#type()` discriminant so
    /// northward plugins can reason about a point's role without performing
    /// trait-object lookups on the hot path.
    pub point_type: DataPointType,
    /// Access mode for read/write validation.
    pub access_mode: AccessMode,
    /// Unit of measurement (optional).
    #[serde(default, with = "arc_str_serde::option")]
    pub unit: Option<Arc<str>>,
    /// Minimum allowed engineering value (optional).
    pub min_value: Option<f64>,
    /// Maximum allowed engineering value (optional).
    pub max_value: Option<f64>,
    /// Logical-layer transform rules for this point.
    ///
    /// This is always present; identity semantics are defined by `Transform`.
    #[serde(default)]
    pub transform: Transform,
    /// Human-readable description (optional).
    #[serde(default, with = "arc_str_serde::option")]
    pub description: Option<Arc<str>>,
}

impl PointMeta {
    /// Get the wire data type (protocol-level, memory-layout semantics).
    ///
    /// For `PointMeta`, this is the configured `data_type` persisted in the gateway.
    #[inline]
    pub fn wire_data_type(&self) -> DataType {
        self.data_type
    }

    /// Get the logical data type (northward-facing semantics).
    ///
    /// This is derived from `transform.transform_data_type` and falls back to the
    /// wire data type when not configured.
    #[inline]
    pub fn logical_data_type(&self) -> DataType {
        self.transform.resolve_logical_datatype(self.data_type)
    }

    #[inline]
    pub fn readable(&self) -> bool {
        matches!(self.access_mode, AccessMode::Read | AccessMode::ReadWrite)
    }

    #[inline]
    pub fn writable(&self) -> bool {
        matches!(self.access_mode, AccessMode::Write | AccessMode::ReadWrite)
    }
}

#[cfg(test)]
mod control_json_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn write_point_wire_requires_exact_type_and_keeps_local_receipt_time_local(
    ) -> Result<(), serde_json::Error> {
        for value in [
            NGValue::Int64(i64::MIN),
            NGValue::UInt64(u64::MAX),
            NGValue::Int128(i128::MAX),
            NGValue::String(Arc::from("18446744073709551615")),
            NGValue::Int16(-7),
            NGValue::Binary(Bytes::from_static(&[0, 1, 255])),
            NGValue::Float32(1.25),
            NGValue::Timestamp(1_700_000_000_000),
        ] {
            let request = WritePoint {
                received_at: std::time::Instant::now(),
                request_id: "correlation-1".into(),
                idempotency_key: "business-request-1".into(),
                point_id: 7,
                value: value.clone(),
                timestamp: Utc::now(),
                timeout_ms: Some(5000),
            };
            let json = serde_json::to_value(&request)?;
            assert_eq!(json["valueType"], serde_json::to_value(value.data_type())?);
            assert!(json.get("received_at").is_none());
            let before_decode = std::time::Instant::now();
            let decoded: WritePoint = serde_json::from_value(json.clone())?;
            assert_eq!(decoded.value, value);
            assert_eq!(decoded.request_id, request.request_id);
            assert!(decoded.received_at >= before_decode);
            let mut unknown = json.clone();
            unknown
                .as_object_mut()
                .expect("serialized request object")
                .remove("valueType");
            assert!(serde_json::from_value::<WritePoint>(unknown).is_err());
            let mut forged = json;
            forged["received_at"] = json!("forged monotonic receipt");
            assert!(serde_json::from_value::<WritePoint>(forged).is_err());
        }
        Ok(())
    }

    #[test]
    fn write_point_requires_an_independent_business_identity() -> Result<(), serde_json::Error> {
        let base = json!({"requestId":"1","idempotencyKey":"intent-A","pointId":7,"valueType":DataType::Boolean,"value":true,"timestamp":Utc::now()});
        let decoded: WritePoint = serde_json::from_value(base.clone())?;
        assert_eq!(decoded.request_id, "1");
        assert_eq!(decoded.idempotency_key, "intent-A");
        for invalid in [
            serde_json::Value::Null,
            json!(""),
            json!(" "),
            json!("a\nb"),
            json!("x".repeat(257)),
            json!(1),
        ] {
            let mut wire = base.clone();
            wire["idempotencyKey"] = invalid;
            assert!(serde_json::from_value::<WritePoint>(wire).is_err());
        }
        let mut missing = base;
        missing
            .as_object_mut()
            .expect("request object")
            .remove("idempotencyKey");
        assert!(serde_json::from_value::<WritePoint>(missing).is_err());
        Ok(())
    }

    #[test]
    fn numeric_json_cannot_be_relabelled_as_a_wide_control_integer() {
        for kind in [DataType::Int64, DataType::UInt64, DataType::Int128] {
            let json = json!({"requestId":"request","idempotencyKey":"business-request","pointId":7,"valueType":kind,"value":9007199254740993_u64,"timestamp":Utc::now()});
            assert!(serde_json::from_value::<WritePoint>(json).is_err());
        }
    }
}
