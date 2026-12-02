use super::types::{AlarmSeverity, DropPolicy, TargetType};
use crate::{
    admission::{ByteBudget, DataLease},
    allocation::Shared,
    southward::types::{AccessMode, DataPointType},
    transform::Transform,
};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use ng_gateway_error::control::WritePointErrorKind;
use ng_gateway_models::{
    sample::PointSample,
    value::{data_type::DataType, NGValue},
};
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
    /// Original decoded-input work capacity; wire input cannot mint a local receipt.
    #[serde(skip)]
    pub receiving: Option<Shared<DataLease>>,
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
            receiving: None,
        }
    }

    /// Set command timeout
    pub fn with_timeout(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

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
            NGValue::Binary(ng_gateway_models::value::binary::BinaryValue::from(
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

/// Already received response identity, moved into one native reply without cloning.
#[derive(Debug)]
pub struct WritePointResponseTarget {
    /// Original caller correlation identifier.
    pub request_id: String,
    /// Target point identifier.
    pub point_id: i32,
    /// Resolved device identifier, or zero for a rejection before resolution.
    pub device_id: i32,
    /// Already admitted immutable device label.
    pub device_name: Arc<str>,
    /// Already admitted immutable point label.
    pub point_key: Arc<str>,
}

/// Write-point response (Gateway -> northward plugin).
#[derive(Debug, Serialize, Deserialize)]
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
    /// Actual native receiving responsibility retires after every response field.
    /// Wire deserialization yields None and cannot mint a local allocation owner.
    #[serde(skip)]
    receiving: Option<Shared<DataLease>>,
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
    /// Move complete admitted durable evidence into the final native response owner.
    pub fn operation(
        target: WritePointResponseTarget,
        receipt: crate::control_operation::ControlReceipt,
        completed_at: DateTime<Utc>,
        receiving: Shared<DataLease>,
    ) -> Self {
        Self {
            request_id: target.request_id,
            point_id: target.point_id,
            device_id: target.device_id,
            device_name: target.device_name,
            point_key: target.point_key,
            result: WritePointResult::Operation { receipt },
            completed_at,
            receiving: Some(receiving),
        }
    }

    /// Report an admitted failure without inventing an operation or successful field value.
    pub fn rejected(
        target: WritePointResponseTarget,
        error: WritePointError,
        completed_at: DateTime<Utc>,
        receiving: Shared<DataLease>,
    ) -> Self {
        Self {
            request_id: target.request_id,
            point_id: target.point_id,
            device_id: target.device_id,
            device_name: target.device_name,
            point_key: target.point_key,
            result: WritePointResult::Rejected { error },
            completed_at,
            receiving: Some(receiving),
        }
    }

    /// Borrow the native receipt; a wire-decoded value has no allocation authority.
    pub fn receiving(&self) -> Option<&Shared<DataLease>> {
        self.receiving.as_ref()
    }

    pub(crate) fn admit_receiving(&mut self, receiving: Shared<DataLease>) {
        self.receiving = Some(receiving);
    }

    /// Admit only responses carrying this actual host domain, never an equal numeric quota.
    pub fn is_admitted_by(&self, original: &ByteBudget) -> bool {
        self.receiving.as_ref().is_some_and(|owner| {
            owner.is_admitted_by(original) && DataLease::is_admitted_by(owner, original)
        })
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
    pub fn new(kind: WritePointErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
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
    /// Original command backing transferred through queueing and response ownership.
    #[serde(skip)]
    input_receiving: Option<Shared<DataLease>>,
    /// Independently admitted native result/error data, retained beyond submission.
    #[serde(skip)]
    output_receiving: Option<Shared<DataLease>>,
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
            input_receiving: None,
            output_receiving: None,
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
            input_receiving: None,
            output_receiving: None,
        }
    }

    /// Transfer original input and output responsibility into the actual queued response.
    /// Serialization omits both receipts; a wire-decoded response has no local authority.
    pub fn with_receiving(
        mut self,
        input: Option<Shared<DataLease>>,
        output: Option<Shared<DataLease>>,
    ) -> Self {
        self.input_receiving = input;
        self.output_receiving = output;
        self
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "queue_policy_wire::QueuePolicy")]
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
    /// Maximum ordinary latest/lifecycle/alarm deliveries awaiting final confirmation.
    pub delivery_max_in_flight: u32,
    /// Maximum encoded bytes in one delivery (including all fragments).
    pub delivery_max_payload_bytes: u64,
    /// Admission and completion share this overall time budget.
    pub delivery_timeout_ms: u64,
    /// Delay before retrying an unconfirmed latest state.
    pub delivery_retry_ms: u64,
    /// Maximum retained RPC/write replies across connected/disconnected queues and attempts.
    #[serde(default = "QueuePolicy::default_reply_capacity")]
    pub reply_capacity: u32,
    /// Independent reply byte budget including retained data and encoding headroom.
    #[serde(default = "QueuePolicy::default_reply_max_bytes")]
    pub reply_max_bytes: u64,
    /// Reply attempts added to, rather than taken from, the ordinary delivery window.
    #[serde(default = "QueuePolicy::default_reply_concurrency")]
    pub reply_max_in_flight: u32,
}

/// Wire-only native field decoder; its Rust type name preserves public serde diagnostics.
mod queue_policy_wire {
    use serde::Deserialize;
    /// Native policy field decoding, with explicit inheritance only for omitted reply settings.
    #[derive(Deserialize)]
    #[serde(rename = "QueuePolicy", rename_all = "camelCase")]
    pub(super) struct QueuePolicy {
        #[serde(default = "super::QueuePolicy::default_capacity")]
        pub(super) capacity: u32,
        #[serde(default = "super::QueuePolicy::default_drop_policy")]
        pub(super) drop_policy: super::DropPolicy,
        #[serde(default = "super::QueuePolicy::default_block_duration_ms")]
        pub(super) block_duration: u64,
        /// Enable buffer queue for unconnected state
        #[serde(default = "super::QueuePolicy::default_buffer_enabled")]
        pub(super) buffer_enabled: bool,
        /// Buffer queue capacity (max number of items to buffer)
        #[serde(default = "super::QueuePolicy::default_buffer_capacity")]
        pub(super) buffer_capacity: u32,
        /// Buffer expiration time in milliseconds (0 means no expiration)
        #[serde(default = "super::QueuePolicy::default_buffer_expire_ms")]
        pub(super) buffer_expire_ms: u64,
        /// Maximum point identities retained for this destination.
        pub(super) latest_capacity: u32,
        /// Maximum retained latest-state bytes for this destination.
        pub(super) latest_max_bytes: u64,
        /// Maximum ordinary latest/lifecycle/alarm deliveries awaiting final confirmation.
        pub(super) delivery_max_in_flight: u32,
        /// Maximum encoded bytes in one delivery (including all fragments).
        pub(super) delivery_max_payload_bytes: u64,
        /// Admission and completion share this overall time budget.
        pub(super) delivery_timeout_ms: u64,
        /// Delay before retrying an unconfirmed latest state.
        pub(super) delivery_retry_ms: u64,
        /// Maximum retained RPC/write replies across connected/disconnected queues and attempts.
        #[serde(default, deserialize_with = "super::explicit_reply_count")]
        pub(super) reply_capacity: Option<u32>,
        /// Independent reply byte budget including retained data and encoding headroom.
        #[serde(default, deserialize_with = "super::explicit_reply_bytes")]
        pub(super) reply_max_bytes: Option<u64>,
        /// Reply attempts added to, rather than taken from, the ordinary delivery window.
        #[serde(default, deserialize_with = "super::explicit_reply_count")]
        pub(super) reply_max_in_flight: Option<u32>,
    }
}

/// Missing reply values inherit policy; an explicit null keeps native u32 rejection semantics.
fn explicit_reply_count<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u32>, D::Error> {
    u32::deserialize(deserializer).map(Some)
}

/// Explicit byte limits must be native non-null u64 values.
fn explicit_reply_bytes<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    u64::deserialize(deserializer).map(Some)
}

impl From<queue_policy_wire::QueuePolicy> for QueuePolicy {
    fn from(fields: queue_policy_wire::QueuePolicy) -> Self {
        let reply_max_in_flight = fields.reply_max_in_flight.unwrap_or_else(|| {
            Self::default_reply_concurrency().min(fields.delivery_max_in_flight)
        });
        Self {
            capacity: fields.capacity,
            drop_policy: fields.drop_policy,
            block_duration: fields.block_duration,
            buffer_enabled: fields.buffer_enabled,
            buffer_capacity: fields.buffer_capacity,
            buffer_expire_ms: fields.buffer_expire_ms,
            latest_capacity: fields.latest_capacity,
            latest_max_bytes: fields.latest_max_bytes,
            delivery_max_in_flight: fields.delivery_max_in_flight,
            delivery_max_payload_bytes: fields.delivery_max_payload_bytes,
            delivery_timeout_ms: fields.delivery_timeout_ms,
            delivery_retry_ms: fields.delivery_retry_ms,
            reply_capacity: fields
                .reply_capacity
                .unwrap_or_else(|| Self::default_reply_capacity().max(reply_max_in_flight)),
            reply_max_bytes: fields.reply_max_bytes.unwrap_or(fields.latest_max_bytes),
            reply_max_in_flight,
        }
    }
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
            reply_capacity: Self::default_reply_capacity(),
            reply_max_bytes: Self::default_reply_max_bytes(),
            reply_max_in_flight: Self::default_reply_concurrency(),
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
        let reply_flight_bytes = self
            .delivery_max_payload_bytes
            .checked_mul(u64::from(self.reply_max_in_flight))
            .and_then(|bytes| bytes.checked_mul(2));
        if self.reply_capacity == 0
            || self.reply_capacity > 1_000_000
            || self.reply_max_in_flight == 0
            || self.reply_max_in_flight > 1024
            || self.reply_max_in_flight > self.reply_capacity
            || self.reply_max_bytes == 0
            || self.reply_max_bytes > 1024 * 1024 * 1024
            || reply_flight_bytes.is_none_or(|bytes| bytes >= self.reply_max_bytes)
        {
            return Err(crate::error::NorthwardError::ConfigurationError {message:"invalid independent reply budget: positive retained counts and bytes, reply flight within count, and in-flight reply payloads within reply bytes are required".into()});
        }
        Ok(())
    }
    /// Keep a finite reply backlog independent of ordinary event saturation.
    fn default_reply_capacity() -> u32 {
        64
    }
    /// Reserve logical retained/encoded reply headroom independently of latest-state bytes.
    fn default_reply_max_bytes() -> u64 {
        32 * 1024 * 1024
    }
    /// Match the plugin's ordinary default reply concurrency while preserving data throughput.
    fn default_reply_concurrency() -> u32 {
        16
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
}

/// A point label retained in the image that originally owns its storage.
#[derive(Clone)]
pub enum MetadataText {
    /// An existing local metadata label.
    Local(Arc<str>),
    /// Text received into admitted native backing.
    Admitted(Shared<str>),
}

impl std::ops::Deref for MetadataText {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Local(text) => text,
            Self::Admitted(text) => text,
        }
    }
}

impl AsRef<str> for MetadataText {
    fn as_ref(&self) -> &str {
        self
    }
}

impl PartialEq for MetadataText {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref() == other.as_ref()
    }
}

impl Eq for MetadataText {}

impl Debug for MetadataText {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Debug::fmt(self.as_ref(), formatter)
    }
}

impl std::fmt::Display for MetadataText {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self.as_ref(), formatter)
    }
}

impl From<Arc<str>> for MetadataText {
    fn from(value: Arc<str>) -> Self {
        Self::Local(value)
    }
}

impl From<Shared<str>> for MetadataText {
    fn from(value: Shared<str>) -> Self {
        Self::Admitted(value)
    }
}

impl From<&str> for MetadataText {
    fn from(value: &str) -> Self {
        Self::Local(Arc::<str>::from(value))
    }
}

impl From<MetadataText> for Arc<str> {
    fn from(value: MetadataText) -> Self {
        match value {
            MetadataText::Local(text) => text,
            MetadataText::Admitted(text) => Arc::<str>::from(&*text),
        }
    }
}

impl Serialize for MetadataText {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self)
    }
}

impl<'de> Deserialize<'de> for MetadataText {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|text| Self::Local(Arc::<str>::from(text)))
    }
}

/// Immutable runtime metadata retained in the local index or admitted receiving image.
#[derive(Clone, Debug)]
pub enum PointSnapshot {
    /// A local host index entry.
    Local(Arc<PointMeta>),
    /// A metadata projection admitted in the receiving image.
    Native(Shared<PointMeta>),
}

impl std::ops::Deref for PointSnapshot {
    type Target = PointMeta;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Local(point) => point,
            Self::Native(point) => point,
        }
    }
}

impl AsRef<PointMeta> for PointSnapshot {
    fn as_ref(&self) -> &PointMeta {
        self
    }
}

/// Point metadata snapshot for northward consumption.
///
/// This struct is intended to be:
/// - **Read-only** for plugins
/// - **Cheap to retain** through its owning snapshot
/// - **Stable** across core internal refactors
///
/// Every text field retains its original local or admitted native backing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PointMeta {
    /// Point identifier (primary key).
    pub point_id: i32,
    /// Channel identifier.
    pub channel_id: i32,
    /// Channel name.
    pub channel_name: MetadataText,
    /// Device identifier.
    pub device_id: i32,
    /// Device name.
    pub device_name: MetadataText,
    /// Point display name.
    pub point_name: MetadataText,
    /// Point key used for protocol encoding and UI display.
    pub point_key: MetadataText,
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
    #[serde(default)]
    pub unit: Option<MetadataText>,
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
    #[serde(default)]
    pub description: Option<MetadataText>,
}

impl PointMeta {
    /// Get the wire data type (protocol-level, memory-layout semantics).
    ///
    /// For `PointMeta`, this is the configured `data_type` persisted in the gateway.
    pub fn wire_data_type(&self) -> DataType {
        self.data_type
    }

    /// Get the logical data type (northward-facing semantics).
    ///
    /// This is derived from `transform.transform_data_type` and falls back to the
    /// wire data type when not configured.
    pub fn logical_data_type(&self) -> DataType {
        self.transform.resolve_logical_datatype(self.data_type)
    }

    pub fn readable(&self) -> bool {
        matches!(self.access_mode, AccessMode::Read | AccessMode::ReadWrite)
    }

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
            NGValue::Binary(ng_gateway_models::value::binary::BinaryValue::from(&[
                0, 1, 255,
            ])),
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
