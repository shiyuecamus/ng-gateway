use super::node_ref::OpcUaNodeRef;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::ConnectionPolicy,
        types::{AccessMode, CollectionType, DataPointType, DataType, ReportType, Status},
        DriverConfig, RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    transform::Transform,
};
use opcua_client::{IdentityToken, IssuedTokenWrapper};
use opcua_crypto::{rsa_key::PrivateKey, X509};
use opcua_types::{admission::DecodeScope, NodeId, StatusCode};
use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::{collections::HashMap, num::NonZeroUsize, sync::Arc};
use zeroize::Zeroizing;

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
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpcUaChannelConfig {
    /// Application name
    pub application_name: String,
    /// Application URI
    pub application_uri: String,
    /// OPC UA server endpoint URL
    pub url: String,
    /// Authentication configuration
    pub auth: OpcUaAuth,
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
    #[serde(default = "OpcUaChannelConfig::default_keep_alive_interval_ms")]
    pub keep_alive_interval: u32,
    /// Maximum number of failed keep alives before the client will be closed.
    #[serde(default = "OpcUaChannelConfig::default_max_failed_keep_alive_count")]
    pub max_failed_keep_alive_count: u32,
    /// Batch size for create/modify/delete monitored items
    #[serde(default = "OpcUaChannelConfig::default_subscribe_batch_size")]
    pub subscribe_batch_size: usize,
    /// Maximum native Read futures driven concurrently by one collection.
    #[serde(default = "OpcUaChannelConfig::default_max_concurrent_reads")]
    pub max_concurrent_reads: usize,
    /// Maximum ordinary native services retained by the current association.
    /// Publish and secure-channel maintenance have independent admission.
    #[serde(default = "OpcUaChannelConfig::default_max_pending_service_requests")]
    pub max_pending_service_requests: NonZeroUsize,
    /// Maximum native Publish futures retained by this channel's session.
    #[serde(default = "OpcUaChannelConfig::default_max_pending_publish_requests")]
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

    /// Bound ordinary services above one Read window and one Session KeepAlive.
    pub(crate) fn validate(&self) -> DriverResult<()> {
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

    fn default_max_pending_service_requests() -> NonZeroUsize {
        opcua_client::transport::admission::RequestSend::DEFAULT_SERVICE_LIMIT
    }

    fn default_max_pending_publish_requests() -> NonZeroUsize {
        opcua_client::services::subscriptions::PublishLimits::DEFAULT_MAX_PENDING_REQUESTS
    }

    fn default_max_concurrent_reads() -> usize {
        4
    }

    fn default_session_timeout_ms() -> u32 {
        30000
    }

    fn default_keep_alive_interval_ms() -> u32 {
        30000
    }

    fn default_max_failed_keep_alive_count() -> u32 {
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
    pub min_value: Option<f64>,
    pub max_value: Option<f64>,
    #[serde(default)]
    pub transform: Transform,
    pub node_id: OpcUaNodeRef,
}

impl RuntimePoint for OpcUaPoint {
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

    fn min_value(&self) -> Option<f64> {
        self.min_value
    }

    fn max_value(&self) -> Option<f64> {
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
    pub default_value: Option<serde_json::Value>,
    pub max_value: Option<f64>,
    pub min_value: Option<f64>,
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

    fn default_value(&self) -> Option<&serde_json::Value> {
        self.default_value.as_ref()
    }

    fn max_value(&self) -> Option<f64> {
        self.max_value
    }

    fn min_value(&self) -> Option<f64> {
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
}

impl RuntimeAction for OpcUaAction {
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

/// OPC UA authentication types
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum OpcUaAuth {
    Anonymous,
    UserPassword {
        username: String,
        password: String,
    },
    IssuedToken {
        token: String,
    },
    Certificate {
        /// Erase this configured PEM buffer when its owner is dropped.
        private_key: Zeroizing<String>,
        certificate: String,
    },
}

impl OpcUaAuth {
    /// Build an identity using the original connector allocation domain.
    pub fn identity_token(&self, scope: DecodeScope) -> DriverResult<IdentityToken> {
        match self {
            Self::Anonymous => Ok(IdentityToken::Anonymous),
            Self::UserPassword { username, password } => Ok(IdentityToken::new_user_name(
                username.as_str(),
                password.as_str(),
            )),
            Self::IssuedToken { token } => {
                let bytes =
                    opcua_crypto::secret::SecretBytes::from_base64(token, scope).map_err(|e| {
                        DriverError::ConfigurationError(format!("Invalid issued token: {e}"))
                    })?;
                Ok(IdentityToken::IssuedToken(IssuedTokenWrapper::new_source(
                    bytes,
                )))
            }
            Self::Certificate {
                private_key,
                certificate,
            } => {
                let certificate_scope = scope
                    .child()
                    .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
                let certificate = X509::from_pem(certificate.as_bytes(), certificate_scope)
                    .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
                let private_key = PrivateKey::from_pem(private_key.as_bytes(), scope)
                    .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
                if !certificate.matches_private_key(&private_key) {
                    return Err(DriverError::ConfigurationError(
                        "OPC UA user certificate and private key do not match".into(),
                    ));
                }
                Ok(IdentityToken::new_x509(certificate, private_key))
            }
        }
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

impl From<SecurityPolicy> for opcua_crypto::SecurityPolicy {
    fn from(policy: SecurityPolicy) -> Self {
        match policy {
            SecurityPolicy::None => opcua_crypto::SecurityPolicy::None,
            SecurityPolicy::Basic128Rsa15 => opcua_crypto::SecurityPolicy::Basic128Rsa15,
            SecurityPolicy::Basic256 => opcua_crypto::SecurityPolicy::Basic256,
            SecurityPolicy::Basic256Sha256 => opcua_crypto::SecurityPolicy::Basic256Sha256,
            SecurityPolicy::Aes128Sha256RsaOaep => {
                opcua_crypto::SecurityPolicy::Aes128Sha256RsaOaep
            }
            SecurityPolicy::Aes256Sha256RsaPss => opcua_crypto::SecurityPolicy::Aes256Sha256RsaPss,
            SecurityPolicy::Unknown => opcua_crypto::SecurityPolicy::Unknown,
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

impl From<SecurityMode> for opcua_types::MessageSecurityMode {
    fn from(mode: SecurityMode) -> Self {
        match mode {
            SecurityMode::Invalid => opcua_types::MessageSecurityMode::Invalid,
            SecurityMode::None => opcua_types::MessageSecurityMode::None,
            SecurityMode::Sign => opcua_types::MessageSecurityMode::Sign,
            SecurityMode::SignAndEncrypt => opcua_types::MessageSecurityMode::SignAndEncrypt,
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
    #[inline]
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
    #[inline]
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
