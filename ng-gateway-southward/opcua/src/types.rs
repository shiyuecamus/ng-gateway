use super::node_ref::OpcUaNodeRef;
use ng_gateway_models::{
    control::method::ActionTarget,
    sample::FeedbackBasis,
    value::{data_type::DataType, range::NumericBound},
};
use ng_gateway_sdk::{
    engineering::AssetDigest,
    error::{DriverError, DriverResult},
    southward::{
        model::ConnectionPolicy,
        opcua_client::Authentication,
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        DriverConfig, RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    transform::Transform,
};
use opcua_client::{services::subscriptions::PublishLimits, transport::admission::RequestSend};
use opcua_crypto::SecurityPolicy as OpcuaCryptoSecurityPolicy;
use opcua_types::{MessageSecurityMode, NodeId, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::{collections::HashMap, num::NonZeroUsize, sync::Arc};
use url::Url;

/// OPC UA channel
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpcUaChannel {
    pub id: i32,
    pub name: String,
    pub driver_id: i32,
    pub collection_type: CollectionType,
    pub report_type: ReportType,
    pub period: Option<u32>,
    pub status: Status,
    /// Connection policy
    pub connection_policy: ConnectionPolicy,
    /// Channel configuration
    pub config: OpcUaChannelConfig,
}

/// OPC UA channel configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpcUaChannelConfig {
    /// Application name
    pub application_name: String,
    /// Application URI
    pub application_uri: String,
    /// OPC UA server endpoint URL
    pub url: String,
    /// Bind discovery and activation to the selected server application URI.
    pub server_uri: Option<String>,
    /// Optional exact local application certificate accepted in the operator's review.
    pub client_certificate_sha256: Option<AssetDigest>,
    /// Authentication configuration
    pub auth: Authentication,
    /// Security policy
    pub security_policy: SecurityPolicy,
    /// Security mode
    pub security_mode: SecurityMode,
    /// Explicitly pinned server application certificates in PEM form.
    /// Each secure channel accepts only an exact certificate in this list.
    #[serde(default)]
    pub trusted_server_certs: Vec<String>,
    /// Session timeout
    #[serde(default = "OpcUaChannelConfig::default_session_timeout_ms")]
    pub session_timeout: u32,
    /// Keep alive interval
    #[serde(default = "OpcUaChannelConfig::default_keep_alive_ms")]
    pub keep_alive_interval: u32,
    /// Maximum number of failed keep alives before the client will be closed.
    #[serde(default = "OpcUaChannelConfig::default_keep_alive_failures")]
    pub max_failed_keep_alive_count: u32,
    /// Batch size for create/modify/delete monitored items
    #[serde(default = "OpcUaChannelConfig::default_subscribe_batch_size")]
    pub subscribe_batch_size: usize,
    /// Requested native monitored-item interval in milliseconds. Zero requests fastest.
    #[serde(default = "OpcUaChannelConfig::default_interval")]
    pub sampling_interval_ms: u32,
    /// Requested subscription publishing interval in milliseconds.
    #[serde(default = "OpcUaChannelConfig::default_interval")]
    pub publishing_interval_ms: u32,
    /// Number of queued DataValues requested per physical node.
    #[serde(default = "OpcUaChannelConfig::default_queue")]
    pub monitored_queue_size: u32,
    /// Drop the oldest queued item on server overflow.
    #[serde(default = "OpcUaChannelConfig::default_discard")]
    pub discard_oldest: bool,
    /// Maximum native Read futures driven concurrently by one collection.
    #[serde(default = "OpcUaChannelConfig::default_max_concurrent_reads")]
    pub max_concurrent_reads: usize,
    /// Maximum ordinary native services retained by the current association.
    /// Publish and secure-channel maintenance have independent admission.
    #[serde(default = "OpcUaChannelConfig::default_service_queue_limit")]
    pub max_pending_service_requests: NonZeroUsize,
    /// Maximum native Publish futures retained by this channel's session.
    #[serde(default = "OpcUaChannelConfig::default_publish_queue_limit")]
    pub max_pending_publish_requests: NonZeroUsize,
    /// Number of consecutive read timeouts before requesting a reconnect.
    ///
    /// A single timeout may be caused by the server processing a complex node;
    /// repeated timeouts strongly indicate a transport problem. Set to 1 for
    /// aggressive reconnect (legacy behaviour).
    #[serde(default = "OpcUaChannelConfig::default_max_timeouts")]
    pub max_timeouts: u64,
}

impl OpcUaChannelConfig {
    /// Finite adapter policy, independent of optional server operation limits.
    pub(crate) const MAX_PENDING_SERVICE_REQUESTS: usize = 256;

    /// Keep historical wire values readable, but reject them before preparing credentials.
    pub(super) fn validate_security(&self) -> DriverResult<()> {
        OpcuaCryptoSecurityPolicy::from(self.security_policy)
            .ensure_mode(self.security_mode.into())
            .map_err(|status| {
                DriverError::ConfigurationError(match status {
                    StatusCode::BadSecurityPolicyRejected => format!(
                        "deprecated or unsupported OPC UA security policy: {:?}",
                        self.security_policy
                    ),
                    _ if self.security_mode == SecurityMode::Invalid => {
                        "invalid OPC UA security mode".into()
                    }
                    _ => "OPC UA security policy and mode disagree".into(),
                })
            })
    }

    /// Bound ordinary services above one Read window and one Session KeepAlive.
    pub(crate) fn validate(&self) -> DriverResult<()> {
        self.validate_security()?;
        if self.application_name.is_empty()
            || self.application_name.len() > 256
            || self.application_uri.len() > 2048
            || Url::parse(&self.application_uri).is_err()
            || self.application_uri.chars().any(char::is_control)
        {
            return Err(DriverError::ConfigurationError(
                "invalid OPC UA client application identity".into(),
            ));
        }
        if self.client_certificate_sha256.is_some() && self.security_mode == SecurityMode::None {
            return Err(DriverError::ConfigurationError(
                "an unsecured OPC UA connection cannot bind a client certificate".into(),
            ));
        }
        let valid_url = Url::parse(&self.url).is_ok_and(|url| {
            url.scheme() == "opc.tcp"
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.port() != Some(0)
        });
        if !valid_url
            || self.url.len() > 2048
            || self
                .url
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(DriverError::ConfigurationError(
                "use a plain OPC TCP endpoint without credentials, query or fragment".into(),
            ));
        }
        if self.auth.reference().is_some()
            && (self.security_mode != SecurityMode::SignAndEncrypt
                || self.server_uri.is_none()
                || self.trusted_server_certs.len() != 1)
        {
            return Err(DriverError::ConfigurationError("local user identity requires SignAndEncrypt, one pinned server certificate and an explicit server URI".into()));
        }
        if self.server_uri.as_ref().is_some_and(|v| {
            v.len() > 2048 || v.chars().any(char::is_control) || Url::parse(v).is_err()
        }) {
            return Err(DriverError::ConfigurationError(
                "invalid server application URI".into(),
            ));
        }
        if self.sampling_interval_ms > 86_400_000
            || !(1..=86_400_000).contains(&self.publishing_interval_ms)
            || !(1..=65_535).contains(&self.monitored_queue_size)
            || !(1..=1024).contains(&self.subscribe_batch_size)
        {
            return Err(DriverError::ConfigurationError(
                "invalid OPC UA sampling, publishing or monitored queue limits".into(),
            ));
        }
        if !(1..=64).contains(&self.max_concurrent_reads) {
            return Err(DriverError::ConfigurationError(
                "OPC UA maxConcurrentReads must be between 1 and 64".into(),
            ));
        }
        let services = self.max_pending_service_requests.get();
        if !(2..=Self::MAX_PENDING_SERVICE_REQUESTS).contains(&services) {
            return Err(DriverError::ConfigurationError(format!(
                "OPC UA maxPendingServiceRequests must be between 2 and {}",
                Self::MAX_PENDING_SERVICE_REQUESTS,
            )));
        }
        if services <= self.max_concurrent_reads {
            return Err(DriverError::ConfigurationError(format!(
                "OPC UA maxPendingServiceRequests must exceed maxConcurrentReads ({}) to retain Session KeepAlive capacity",
                self.max_concurrent_reads,
            )));
        }
        if self.max_pending_publish_requests.get() > 64 {
            return Err(DriverError::ConfigurationError(
                "OPC UA maxPendingPublishRequests must be between 1 and 64".into(),
            ));
        }
        Ok(())
    }

    pub(crate) const fn default_interval() -> u32 {
        500
    }
    pub(crate) const fn default_queue() -> u32 {
        1
    }
    pub(crate) const fn default_discard() -> bool {
        true
    }

    fn default_service_queue_limit() -> NonZeroUsize {
        RequestSend::DEFAULT_SERVICE_LIMIT
    }

    fn default_publish_queue_limit() -> NonZeroUsize {
        PublishLimits::DEFAULT_MAX_PENDING_REQUESTS
    }

    fn default_max_concurrent_reads() -> usize {
        4
    }

    fn default_session_timeout_ms() -> u32 {
        30000
    }

    fn default_keep_alive_ms() -> u32 {
        30000
    }

    fn default_keep_alive_failures() -> u32 {
        3
    }

    fn default_subscribe_batch_size() -> usize {
        256
    }

    fn default_max_timeouts() -> u64 {
        3
    }
}

impl DriverConfig for OpcUaChannelConfig {}

impl RuntimeChannel for OpcUaChannel {
    fn id(&self) -> i32 {
        self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn driver_id(&self) -> i32 {
        self.driver_id
    }

    fn collection_type(&self) -> CollectionType {
        self.collection_type
    }

    fn report_type(&self) -> ReportType {
        self.report_type
    }

    fn period(&self) -> Option<u32> {
        self.period
    }

    fn status(&self) -> Status {
        self.status
    }

    fn connection_policy(&self) -> &ConnectionPolicy {
        &self.connection_policy
    }

    fn config(&self) -> &dyn DriverConfig {
        &self.config
    }
}

/// OpcUa-specific device
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpcUaDevice {
    pub id: i32,
    /// Channel ID
    pub channel_id: i32,
    /// Device Name
    pub device_name: String,
    /// Device Type
    pub device_type: String,
    /// Status
    pub status: Status,
}

impl RuntimeDevice for OpcUaDevice {
    fn id(&self) -> i32 {
        self.id
    }

    fn device_name(&self) -> &str {
        &self.device_name
    }

    fn device_type(&self) -> &str {
        &self.device_type
    }

    fn channel_id(&self) -> i32 {
        self.channel_id
    }

    fn status(&self) -> Status {
        self.status
    }
}

/// OpcUa-specific point
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpcUaPoint {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub key: String,
    pub r#type: DataPointType,
    pub data_type: DataType,
    pub access_mode: AccessMode,
    pub unit: Option<String>,
    pub min_value: Option<NumericBound>,
    pub max_value: Option<NumericBound>,
    #[serde(default)]
    pub transform: Transform,
    pub node_id: OpcUaNodeRef,
}

impl RuntimePoint for OpcUaPoint {
    fn feedback_basis(&self) -> Option<FeedbackBasis> {
        self.readable().then_some(FeedbackBasis::SourceGood)
    }

    fn retained_backing_bytes(&self) -> Option<usize> {
        self.name
            .capacity()
            .checked_add(self.key.capacity())?
            .checked_add(self.node_id.retained_bytes())?
            .checked_add(self.unit.as_ref().map_or(0, String::capacity))
    }

    fn id(&self) -> i32 {
        self.id
    }

    fn device_id(&self) -> i32 {
        self.device_id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn key(&self) -> &str {
        &self.key
    }

    fn r#type(&self) -> DataPointType {
        self.r#type
    }

    fn data_type(&self) -> DataType {
        self.data_type
    }

    fn access_mode(&self) -> AccessMode {
        self.access_mode
    }

    fn unit(&self) -> Option<&str> {
        self.unit.as_deref()
    }

    fn min_value(&self) -> Option<NumericBound> {
        self.min_value
    }

    fn max_value(&self) -> Option<NumericBound> {
        self.max_value
    }

    fn transform(&self) -> &Transform {
        &self.transform
    }
}

/// OpcUa-specific parameter
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpcUaParameter {
    pub name: String,
    pub key: String,
    pub data_type: DataType,
    pub required: bool,
    pub default_value: Option<Value>,
    pub max_value: Option<NumericBound>,
    pub min_value: Option<NumericBound>,
    #[serde(default)]
    pub transform: Transform,
    pub node_id: OpcUaNodeRef,
}

impl RuntimeParameter for OpcUaParameter {
    fn name(&self) -> &str {
        &self.name
    }

    fn key(&self) -> &str {
        &self.key
    }

    fn data_type(&self) -> DataType {
        self.data_type
    }

    fn required(&self) -> bool {
        self.required
    }

    fn default_value(&self) -> Option<&Value> {
        self.default_value.as_ref()
    }

    fn max_value(&self) -> Option<NumericBound> {
        self.max_value
    }

    fn min_value(&self) -> Option<NumericBound> {
        self.min_value
    }

    fn transform(&self) -> &Transform {
        &self.transform
    }
}

/// OpcUa-specific action
#[derive(Debug, Clone)]
pub struct OpcUaAction {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub command: String,
    pub input_parameters: Vec<Arc<dyn RuntimeParameter>>,
    /// Native object-bound operation, independent of parameter targets.
    pub target: ActionTarget,
}

impl RuntimeAction for OpcUaAction {
    fn target(&self) -> &ActionTarget {
        &self.target
    }

    fn id(&self) -> i32 {
        self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn device_id(&self) -> i32 {
        self.device_id
    }

    fn command(&self) -> &str {
        &self.command
    }

    fn input_parameters(&self) -> &[Arc<dyn RuntimeParameter>] {
        &self.input_parameters
    }
}

/// OPC UA security policies
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum SecurityPolicy {
    None = 0,
    Basic128Rsa15 = 1,
    Basic256 = 2,
    Basic256Sha256 = 3,
    Aes128Sha256RsaOaep = 4,
    Aes256Sha256RsaPss = 5,
    Unknown = 6,
}

impl From<SecurityPolicy> for OpcuaCryptoSecurityPolicy {
    fn from(policy: SecurityPolicy) -> Self {
        match policy {
            SecurityPolicy::None => OpcuaCryptoSecurityPolicy::None,
            SecurityPolicy::Basic128Rsa15 => OpcuaCryptoSecurityPolicy::Basic128Rsa15,
            SecurityPolicy::Basic256 => OpcuaCryptoSecurityPolicy::Basic256,
            SecurityPolicy::Basic256Sha256 => OpcuaCryptoSecurityPolicy::Basic256Sha256,
            SecurityPolicy::Aes128Sha256RsaOaep => OpcuaCryptoSecurityPolicy::Aes128Sha256RsaOaep,
            SecurityPolicy::Aes256Sha256RsaPss => OpcuaCryptoSecurityPolicy::Aes256Sha256RsaPss,
            SecurityPolicy::Unknown => OpcuaCryptoSecurityPolicy::Unknown,
        }
    }
}

/// OPC UA security modes
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum SecurityMode {
    Invalid = 0,
    None = 1,
    Sign = 2,
    SignAndEncrypt = 3,
}

impl From<SecurityMode> for MessageSecurityMode {
    fn from(mode: SecurityMode) -> Self {
        match mode {
            SecurityMode::Invalid => MessageSecurityMode::Invalid,
            SecurityMode::None => MessageSecurityMode::None,
            SecurityMode::Sign => MessageSecurityMode::Sign,
            SecurityMode::SignAndEncrypt => MessageSecurityMode::SignAndEncrypt,
        }
    }
}

/// Metadata for a monitored point used in subscription callbacks.
#[derive(Debug, Clone)]
pub(super) struct PointMeta {
    /// Device id of the point
    pub device_id: i32,
    /// Full point definition for consistent behavior
    pub point: Arc<OpcUaPoint>,
}

#[derive(Debug, Clone)]
pub(super) struct DeviceMeta {
    pub name: String,
    pub status: Status,
}

/// Immutable snapshot for zero-lock publishing path
#[derive(Debug, Clone, Default)]
pub(super) struct PointSnapshot {
    pub node_to_meta: HashMap<NodeId, Vec<PointMeta>>,
    /// Device metadata mapping for dynamic lookup at publish time
    pub devices: HashMap<i32, DeviceMeta>,
}

/// Classification for OPC UA monitored item creation failures.
///
/// This type groups low-level `StatusCode` values into a small number of
/// meaningful categories that can be used consistently in logging and metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MonitoredItemFailureKind {
    /// Capacity or resource related limits (too many items, server too busy, etc.).
    CapacityOrResources,
    /// Configuration problems (invalid/unknown NodeId, bad attribute, etc.).
    Configuration,
    /// Authentication / authorization / access control problems.
    PermissionOrAuth,
    /// Any other error code that does not fit the above categories.
    Other,
}

impl MonitoredItemFailureKind {
    /// Return a stable string label for use in structured logging and metrics.
    pub(super) fn as_str(self) -> &'static str {
        match self {
            MonitoredItemFailureKind::CapacityOrResources => "capacity_or_resources",
            MonitoredItemFailureKind::Configuration => "configuration",
            MonitoredItemFailureKind::PermissionOrAuth => "permission_or_auth",
            MonitoredItemFailureKind::Other => "other",
        }
    }
}

impl From<StatusCode> for MonitoredItemFailureKind {
    fn from(status: StatusCode) -> Self {
        if status == StatusCode::BadTooManyMonitoredItems
            || status == StatusCode::BadTooManyOperations
            || status == StatusCode::BadOutOfMemory
            || status == StatusCode::BadResourceUnavailable
            || status == StatusCode::BadServerTooBusy
        {
            MonitoredItemFailureKind::CapacityOrResources
        } else if status == StatusCode::BadNodeIdInvalid
            || status == StatusCode::BadNodeIdUnknown
            || status == StatusCode::BadAttributeIdInvalid
        {
            MonitoredItemFailureKind::Configuration
        } else if status == StatusCode::BadUserAccessDenied
            || status == StatusCode::BadIdentityTokenInvalid
            || status == StatusCode::BadIdentityTokenRejected
        {
            MonitoredItemFailureKind::PermissionOrAuth
        } else {
            MonitoredItemFailureKind::Other
        }
    }
}
