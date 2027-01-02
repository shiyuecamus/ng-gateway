use ng_gateway_northward_codec::{
    downlink::{DownlinkPayloadConfig, EventDownlink},
    mapping::MappingError,
    payload::{UplinkEventKind, UplinkPayloadConfig},
    template::compiled::CompiledRoutingTemplate,
};
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    northward::PluginConfig,
};
use pulsar::{ConsumerMessageLimits, RequestLimits};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    time::Duration,
};
use url::Url;

/// Pulsar plugin configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PulsarPluginConfig {
    pub connection: PulsarConnectionConfig,
    /// Uplink mappings (Gateway -> Pulsar), by `NorthwardData` kind.
    #[serde(default)]
    pub uplink: UplinkConfig,
    /// Downlink: Pulsar -> Gateway
    #[serde(default)]
    pub downlink: DownlinkConfig,
}

impl PluginConfig for PulsarPluginConfig {}

impl PulsarPluginConfig {
    /// Validate every stored mapping before commit, including disabled routes.
    pub(crate) fn validate(&self) -> NorthwardResult<()> {
        self.connection.validate()?;
        self.uplink.producer.validate()?;
        ConsumerMessageLimits::try_from(&self.downlink)?;
        SubscriptionLimits::try_from(&self.downlink)?;
        RequestLimits::try_from(&self.connection)?;
        if !(8..=u32::MAX as usize).contains(&self.connection.max_frame_bytes) {
            return Err(NorthwardError::ConfigurationError {
                message: "Pulsar maximum frame bytes must be between 8 and the protocol ceiling"
                    .into(),
            });
        }
        if self.connection.max_async_tasks == 0 || self.connection.max_blocking_tasks == 0 {
            return Err(NorthwardError::ConfigurationError {
                message: "Pulsar native task capacities must be positive".into(),
            });
        }
        let invalid_mapping = |error: MappingError| NorthwardError::ConfigurationError {
            message: error.to_string(),
        };
        for (mapping, kind) in [
            (
                &self.uplink.device_connected,
                UplinkEventKind::DeviceConnected,
            ),
            (
                &self.uplink.device_disconnected,
                UplinkEventKind::DeviceDisconnected,
            ),
            (&self.uplink.telemetry, UplinkEventKind::Telemetry),
            (&self.uplink.attributes, UplinkEventKind::Attributes),
        ] {
            if let UplinkPayloadConfig::MappedJson { config, limits, .. } = &mapping.payload {
                limits.validate_config(config).map_err(invalid_mapping)?;
            }
            if mapping.enabled {
                CompiledRoutingTemplate::compile(&mapping.topic, kind)?;
                CompiledRoutingTemplate::compile(&mapping.key, kind)?;
            }
        }
        for route in [
            &self.downlink.write_point,
            &self.downlink.command_received,
            &self.downlink.rpc_response_received,
        ] {
            if let DownlinkPayloadConfig::MappedJson { config, limits, .. } = &route.payload {
                limits.validate_config(config).map_err(invalid_mapping)?;
            }
        }
        Ok(())
    }
}

/// Pulsar transport configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PulsarConnectionConfig {
    /// `pulsar://host:6650` or `pulsar+ssl://host:6651`
    pub service_url: String,
    #[serde(default)]
    pub auth: PulsarAuthConfig,
    /// Optional local CA PEM bundle added to the native Mozilla trust roots; blank clears it.
    #[serde(default, deserialize_with = "deserialize_ca_cert_path")]
    pub ca_cert_path: Option<String>,
    /// Maximum bytes read from the additional CA bundle before native parsing.
    #[serde(default = "PulsarConnectionConfig::default_max_ca_bytes")]
    pub max_ca_bytes: usize,
    /// Maximum certificates accepted from the additional CA bundle.
    #[serde(default = "PulsarConnectionConfig::default_max_ca_certificates")]
    pub max_ca_certificates: usize,
    /// Maximum native async tasks per attempt, excluding its one blocking reaper.
    #[serde(default = "PulsarConnectionConfig::default_max_async_tasks")]
    pub max_async_tasks: usize,
    /// Maximum queued plus running blocking tasks (currently native DNS lookup).
    #[serde(default = "PulsarConnectionConfig::default_max_blocking_tasks")]
    pub max_blocking_tasks: usize,
    /// Complete native wire frame ceiling, including its four-byte size prefix.
    #[serde(default = "PulsarConnectionConfig::default_max_frame_bytes")]
    pub max_frame_bytes: usize,
    /// Outstanding native data correlations, including abandoned receipt observers.
    #[serde(default = "PulsarConnectionConfig::default_max_data_requests")]
    pub max_data_requests: usize,
    /// Independent control requests reserved from data pressure.
    #[serde(default = "PulsarConnectionConfig::default_max_control_requests")]
    pub max_control_requests: usize,
    /// Capacity of each prioritized control and authentication notification queue.
    #[serde(default = "PulsarConnectionConfig::default_max_control_messages")]
    pub max_control_messages: usize,
}

/// An optional text input's empty value means no additional trust source.
fn deserialize_ca_cert_path<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(|path| path.filter(|value| !value.is_empty()))
}

impl TryFrom<&PulsarConnectionConfig> for RequestLimits {
    type Error = NorthwardError;
    fn try_from(config: &PulsarConnectionConfig) -> NorthwardResult<Self> {
        Self::new(
            config.max_data_requests,
            config.max_control_requests,
            config.max_control_messages,
        )
        .map_err(|error| NorthwardError::ConfigurationError {
            message: error.to_string(),
        })
    }
}

impl PulsarConnectionConfig {
    fn default_max_ca_bytes() -> usize {
        64 * 1024
    }
    fn default_max_ca_certificates() -> usize {
        64
    }

    /// Reject ambiguous endpoints and inactive TLS material before starting native work.
    fn validate(&self) -> NorthwardResult<()> {
        let invalid = |message: &str| NorthwardError::ConfigurationError {
            message: message.into(),
        };
        let url =
            Url::parse(&self.service_url).map_err(|_| invalid("invalid Pulsar service URL"))?;
        if !matches!(url.scheme(), "pulsar" | "pulsar+ssl")
            || url.host_str().is_none()
            || url.port() == Some(0)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !matches!(url.path(), "" | "/")
        {
            return Err(invalid("Pulsar service URL must identify a broker without credentials, path, query or fragment"));
        }
        if !(256..=1024 * 1024).contains(&self.max_ca_bytes)
            || !(1..=1024).contains(&self.max_ca_certificates)
        {
            return Err(invalid("invalid Pulsar additional CA material limits"));
        }
        if let Some(path) = &self.ca_cert_path {
            if url.scheme() != "pulsar+ssl" || path.is_empty() || path.len() > 4096 {
                return Err(invalid("Pulsar additional CA path requires a TLS service URL and a nonempty local path"));
            }
        }
        if matches!(&self.auth, PulsarAuthConfig::Token { token } if token.is_empty()) {
            return Err(invalid("Pulsar authentication token must not be empty"));
        }
        Ok(())
    }

    fn default_max_data_requests() -> usize {
        256
    }
    fn default_max_control_requests() -> usize {
        32
    }
    fn default_max_control_messages() -> usize {
        128
    }

    /// Independent protocol ceiling; encoded application payloads retain their own limits.
    pub(crate) fn default_max_frame_bytes() -> usize {
        8 * 1024 * 1024
    }
    /// Default native task count supports the bounded physical-producer cache.
    pub(crate) fn default_max_async_tasks() -> usize {
        4096
    }
    /// DNS work is bounded independently from the native async task registry.
    pub(crate) fn default_max_blocking_tasks() -> usize {
        8
    }
}

/// Broker credentials; token values are excluded from diagnostic formatting.
#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum PulsarAuthConfig {
    /// Connect without an authentication provider.
    #[default]
    None,
    /// Supply the persisted token to initial and broker-requested authentication.
    Token {
        /// Updated through the normal persisted configuration revision lifecycle.
        token: String,
    },
}

impl Debug for PulsarAuthConfig {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        match self {
            Self::None => formatter.write_str("None"),
            Self::Token { .. } => formatter.write_str("Token { token: [REDACTED] }"),
        }
    }
}

/// Native producers are owned and closed explicitly; payload batching is host-owned.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PulsarProducerConfig {
    /// Native payload compression; no hidden SDK batching worker is enabled.
    #[serde(default)]
    pub compression: PulsarCompression,
    /// Maximum logical topic routes retained per connection attempt.
    #[serde(default = "PulsarProducerConfig::default_max_cached_topics")]
    pub max_cached_topics: usize,
    /// Maximum individually owned physical producers per connection attempt.
    #[serde(default = "PulsarProducerConfig::default_max_physical_producers")]
    pub max_physical_producers: usize,
    /// Combined route-key and physical-topic UTF-8 bytes, including native copies.
    #[serde(default = "PulsarProducerConfig::default_topic_cache_bytes")]
    pub max_cached_topic_bytes: usize,
    /// Total deadline for closing the producer cache; failure remains unconfirmed.
    #[serde(default = "PulsarProducerConfig::default_close_timeout_ms")]
    pub close_timeout_ms: u64,
}

impl PulsarProducerConfig {
    fn default_max_cached_topics() -> usize {
        256
    }
    fn default_max_physical_producers() -> usize {
        256
    }
    fn default_topic_cache_bytes() -> usize {
        256 * 1024
    }
    fn default_close_timeout_ms() -> u64 {
        10_000
    }

    /// Reject zero resource bounds before a network connection is attempted.
    pub fn validate(&self) -> Result<(), NorthwardError> {
        if self.max_cached_topics == 0
            || self.max_physical_producers == 0
            || self.max_cached_topic_bytes == 0
            || self.close_timeout_ms == 0
        {
            return Err(NorthwardError::ConfigurationError {
                message: "Pulsar producer cache and close budgets must be positive".into(),
            });
        }
        Ok(())
    }
}

impl Default for PulsarProducerConfig {
    fn default() -> Self {
        Self {
            compression: PulsarCompression::default(),
            max_cached_topics: Self::default_max_cached_topics(),
            max_physical_producers: Self::default_max_physical_producers(),
            max_cached_topic_bytes: Self::default_topic_cache_bytes(),
            close_timeout_ms: Self::default_close_timeout_ms(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PulsarCompression {
    None,
    #[default]
    Lz4,
    Zlib,
    Zstd,
    Snappy,
}

/// Default `true` helper for config toggles.
fn default_enabled_true() -> bool {
    true
}

// ===== mappings=====

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UplinkConfig {
    /// Master switch for uplink mappings.
    ///
    /// Enabled by default; each individual mapping controls actual admission.
    #[serde(default = "default_enabled_true")]
    pub enabled: bool,
    /// Producer settings for uplink publish.
    ///
    /// This config block always exists. Leave individual fields unset (null) to use plugin defaults.
    #[serde(default)]
    pub producer: PulsarProducerConfig,
    #[serde(default)]
    pub device_connected: EventUplink,
    #[serde(default)]
    pub device_disconnected: EventUplink,
    #[serde(default)]
    pub telemetry: EventUplink,
    #[serde(default)]
    pub attributes: EventUplink,
}

impl Default for UplinkConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            producer: PulsarProducerConfig::default(),
            device_connected: EventUplink::default(),
            device_disconnected: EventUplink::default(),
            telemetry: EventUplink::default(),
            attributes: EventUplink::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventUplink {
    #[serde(default)]
    pub enabled: bool,
    /// Topic template for uplink publish.
    #[serde(default = "EventUplink::default_uplink_topic")]
    pub topic: String,
    /// Message key template (Pulsar partition_key).
    #[serde(default = "EventUplink::default_uplink_key")]
    pub key: String,
    #[serde(default)]
    pub payload: UplinkPayloadConfig,
}

impl Default for EventUplink {
    fn default() -> Self {
        Self {
            enabled: false,
            topic: EventUplink::default_uplink_topic(),
            key: EventUplink::default_uplink_key(),
            payload: UplinkPayloadConfig::default(),
        }
    }
}

impl EventUplink {
    fn default_uplink_topic() -> String {
        // User-approved default
        "persistent://public/default/ng.uplink.{{event_kind}}.{{device_name}}".to_string()
    }

    fn default_uplink_key() -> String {
        "{{device_id}}".to_string()
    }
}

/// Configure Pulsar subscriptions and the routes used for inbound traffic.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownlinkConfig {
    /// Master switch for downlink subscription and mappings.
    ///
    /// Enabled by default; only enabled route mappings create subscriptions.
    #[serde(default = "default_enabled_true")]
    pub enabled: bool,
    /// Whole decoded native payload, including every member of one batch.
    #[serde(default = "DownlinkConfig::default_decoded_payload_bytes")]
    pub max_decoded_payload_bytes: usize,
    /// Maximum declared entries expanded from one native batch.
    #[serde(default = "DownlinkConfig::default_max_batch_messages")]
    pub max_batch_messages: usize,
    /// Maximum Zstd back-reference window, rounded down to a power of two.
    #[serde(default = "DownlinkConfig::default_zstd_window_bytes")]
    pub max_zstd_window_bytes: usize,
    /// Maximum frozen physical consumers across all enabled logical routes.
    #[serde(default = "DownlinkConfig::default_max_physical_consumers")]
    pub max_physical_consumers: usize,
    /// UTF-8 bytes in the complete frozen physical subscription topic set.
    #[serde(default = "DownlinkConfig::default_subscription_topic_bytes")]
    pub max_subscription_topic_bytes: usize,
    /// Existing native raw/event/decoded receive queue and flow window policy.
    #[serde(default = "DownlinkConfig::default_receiver_queue_size")]
    pub receiver_queue_size: usize,
    /// Deadline for queueing and durable Core control registration; expiry is unconfirmed.
    #[serde(default = "DownlinkConfig::default_control_register_ms")]
    pub control_registration_timeout_ms: u64,
    /// Delay before requesting redelivery of a rejected message on this ordered loop.
    #[serde(default = "DownlinkConfig::default_nack_redelivery_ms")]
    pub negative_ack_redelivery_delay_ms: u64,
    /// Downlink mappings (Pulsar -> Gateway), by `NorthwardEvent` kind.
    #[serde(default = "default_write_point")]
    pub write_point: EventDownlink,
    #[serde(default = "default_command_received")]
    pub command_received: EventDownlink,
    #[serde(default = "default_rpc_response_received")]
    pub rpc_response_received: EventDownlink,
}

/// Immutable discovery and queue policy copied from the validated original configuration.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SubscriptionLimits {
    pub(crate) max_consumers: usize,
    pub(crate) max_topic_bytes: usize,
    pub(crate) receiver_queue_size: u32,
    /// Original queue admission and durable-registration observation bound.
    pub(crate) control_registration_timeout: Duration,
    /// One rejected native owner is retained until this NACK delay expires.
    pub(crate) negative_ack_redelivery_delay: Duration,
}
impl TryFrom<&DownlinkConfig> for SubscriptionLimits {
    type Error = NorthwardError;
    fn try_from(config: &DownlinkConfig) -> NorthwardResult<Self> {
        if !(1..=120_000).contains(&config.control_registration_timeout_ms)
            || !(1..=300_000).contains(&config.negative_ack_redelivery_delay_ms)
        {
            return Err(NorthwardError::ConfigurationError {
                message: "invalid downlink control registration timeout or negative acknowledgement delay".into(),
            });
        }
        if [
            config.max_physical_consumers,
            config.max_subscription_topic_bytes,
            config.receiver_queue_size,
        ]
        .into_iter()
        .any(|limit| !(1..=u32::MAX as usize).contains(&limit))
        {
            return Err(NorthwardError::ConfigurationError {
                message: "invalid downlink subscription limits".into(),
            });
        }
        Ok(Self {
            max_consumers: config.max_physical_consumers,
            max_topic_bytes: config.max_subscription_topic_bytes,
            receiver_queue_size: u32::try_from(config.receiver_queue_size).map_err(|_| {
                NorthwardError::ConfigurationError {
                    message: "native receiver queue exceeds protocol count".into(),
                }
            })?,
            control_registration_timeout: Duration::from_millis(
                config.control_registration_timeout_ms,
            ),
            negative_ack_redelivery_delay: Duration::from_millis(
                config.negative_ack_redelivery_delay_ms,
            ),
        })
    }
}

impl DownlinkConfig {
    fn default_control_register_ms() -> u64 {
        120_000
    }
    fn default_nack_redelivery_ms() -> u64 {
        1000
    }
    fn default_max_physical_consumers() -> usize {
        256
    }
    fn default_subscription_topic_bytes() -> usize {
        256 * 1024
    }
    fn default_receiver_queue_size() -> usize {
        128
    }

    fn default_decoded_payload_bytes() -> usize {
        8 * 1024 * 1024
    }
    fn default_max_batch_messages() -> usize {
        4096
    }
    fn default_zstd_window_bytes() -> usize {
        8 * 1024 * 1024
    }
}

impl TryFrom<&DownlinkConfig> for ConsumerMessageLimits {
    type Error = NorthwardError;
    fn try_from(config: &DownlinkConfig) -> NorthwardResult<Self> {
        Self::new(
            config.max_decoded_payload_bytes,
            config.max_batch_messages,
            config.max_zstd_window_bytes,
        )
        .map_err(|error| NorthwardError::ConfigurationError {
            message: error.to_string(),
        })
    }
}

impl Default for DownlinkConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_decoded_payload_bytes: Self::default_decoded_payload_bytes(),
            max_batch_messages: Self::default_max_batch_messages(),
            max_zstd_window_bytes: Self::default_zstd_window_bytes(),
            max_physical_consumers: Self::default_max_physical_consumers(),
            max_subscription_topic_bytes: Self::default_subscription_topic_bytes(),
            receiver_queue_size: Self::default_receiver_queue_size(),
            control_registration_timeout_ms: Self::default_control_register_ms(),
            negative_ack_redelivery_delay_ms: Self::default_nack_redelivery_ms(),
            write_point: default_write_point(),
            command_received: default_command_received(),
            rpc_response_received: default_rpc_response_received(),
        }
    }
}

fn default_write_point() -> EventDownlink {
    EventDownlink {
        topic: "persistent://public/default/ng.downlink".to_string(),
        ..Default::default()
    }
}

fn default_command_received() -> EventDownlink {
    EventDownlink {
        topic: "persistent://public/default/ng.downlink".to_string(),
        ..Default::default()
    }
}

fn default_rpc_response_received() -> EventDownlink {
    EventDownlink {
        topic: "persistent://public/default/ng.downlink".to_string(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::error::Error as StdError;

    /// Invalid expressions must fail before activation can replace an existing producer.
    #[test]
    fn mapped_routes_validate_jq_before_save_even_when_disabled() -> Result<(), Box<dyn StdError>> {
        for (direction, slot) in [
            ("uplink", "deviceConnected"),
            ("uplink", "deviceDisconnected"),
            ("uplink", "telemetry"),
            ("uplink", "attributes"),
            ("downlink", "writePoint"),
            ("downlink", "commandReceived"),
            ("downlink", "rpcResponseReceived"),
        ] {
            for (master, enabled) in [(true, true), (true, false), (false, true), (false, false)] {
                let mut wire = serde_json::json!({
                    "connection": {"serviceUrl":"pulsar://localhost:6650"},
                    (direction): {
                        "enabled": master,
                        (slot): {
                            "enabled": enabled,
                            "payload": {"mode":"mapped_json", "exprDialect":"jq_v1",
                                "config": {"value": ".values | length"}}
                        }
                    }
                });
                let valid: PulsarPluginConfig = serde_json::from_value(wire.clone())?;
                valid.validate()?;
                for expr in ["[", "def f: f; f", "range(2)", ".."] {
                    wire[direction][slot]["payload"]["config"]["value"] = serde_json::json!(expr);
                    let invalid: PulsarPluginConfig = serde_json::from_value(wire.clone())?;
                    assert!(
                        matches!(
                            invalid.validate(),
                            Err(NorthwardError::ConfigurationError { .. })
                        ),
                        "{direction}.{slot} master={master} enabled={enabled} expr={expr}"
                    );
                }
            }
        }
        Ok(())
    }

    /// Neither route direction may silently inherit a dialect or disable its event deadline.
    #[test]
    fn mapped_routes_require_dialect_and_positive_timeout() -> Result<(), Box<dyn StdError>> {
        for (direction, slot) in [("uplink", "telemetry"), ("downlink", "writePoint")] {
            let mut wire =
                serde_json::json!({"connection": {"serviceUrl":"pulsar://localhost:6650"}});
            wire[direction][slot] = serde_json::json!({
                "enabled": true,
                "payload": {"mode": "mapped_json", "config": {"value": ".value"}}
            });
            assert!(serde_json::from_value::<PulsarPluginConfig>(wire.clone()).is_err());
            wire[direction][slot]["payload"]["exprDialect"] = serde_json::json!("unknown");
            assert!(serde_json::from_value::<PulsarPluginConfig>(wire.clone()).is_err());
            wire[direction][slot]["payload"]["exprDialect"] = serde_json::json!("jq_v1");
            let valid: PulsarPluginConfig = serde_json::from_value(wire.clone())?;
            valid.validate()?;
            wire[direction][slot]["payload"]["limits"] = serde_json::json!({"evalTimeoutMs": 0});
            let invalid: PulsarPluginConfig = serde_json::from_value(wire)?;
            assert!(matches!(
                invalid.validate(),
                Err(NorthwardError::ConfigurationError { .. })
            ));
        }
        Ok(())
    }

    /// TLS material cannot be silently ignored and endpoint credentials cannot escape validation.
    #[test]
    fn connection_trust_endpoint_and_token_policy_validate_before_native_work(
    ) -> Result<(), Box<dyn StdError>> {
        let mut config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
            "connection": {"serviceUrl": "pulsar+ssl://localhost:6651", "caCertPath": "/owned/ca.pem", "auth": {"mode": "token", "token": "secret-fixture"}}
        }))?;
        config.validate()?;
        assert!(!format!("{config:?}").contains("secret-fixture"));
        let restored: PulsarPluginConfig = serde_json::from_value(serde_json::to_value(&config)?)?;
        assert_eq!(
            restored.connection.ca_cert_path.as_deref(),
            Some("/owned/ca.pem")
        );
        assert_eq!(restored.connection.max_ca_bytes, 65536);
        assert_eq!(restored.connection.max_ca_certificates, 64);
        for value in [Value::Null, serde_json::json!("")] {
            let cleared: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
                "connection": {"serviceUrl": "pulsar+ssl://localhost:6651", "caCertPath": value}
            }))?;
            cleared.validate()?;
            assert!(cleared.connection.ca_cert_path.is_none());
        }
        for endpoint in [
            "pulsar://localhost:6650",
            "http://localhost",
            "pulsar+ssl://name:0",
            "pulsar+ssl://user:secret@localhost:6651",
            "pulsar+ssl://localhost/topic",
            "pulsar+ssl://localhost?token=secret",
            "pulsar+ssl://localhost#fragment",
        ] {
            config.connection.service_url = endpoint.into();
            assert!(matches!(
                config.validate(),
                Err(NorthwardError::ConfigurationError { .. })
            ));
        }
        config.connection.service_url = "pulsar+ssl://localhost:6651".into();
        config.connection.auth = PulsarAuthConfig::Token {
            token: String::new(),
        };
        assert!(matches!(
            config.validate(),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        config.connection.auth = PulsarAuthConfig::None;
        for (bytes, count) in [(255, 1), (1048577, 1), (65536, 0), (65536, 1025)] {
            config.connection.max_ca_bytes = bytes;
            config.connection.max_ca_certificates = count;
            assert!(matches!(
                config.validate(),
                Err(NorthwardError::ConfigurationError { .. })
            ));
        }
        Ok(())
    }

    /// Existing configurations receive task bounds; explicit zero remains invalid.
    #[test]
    fn native_work_capacities_deserialize_and_validate_before_connect(
    ) -> Result<(), Box<dyn StdError>> {
        let mut config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
            "connection": {"serviceUrl": "pulsar://127.0.0.1:6650"}
        }))?;
        config.validate()?;
        config.connection.max_async_tasks = 0;
        assert!(matches!(
            config.validate(),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        config.connection.max_async_tasks = 1;
        config.connection.max_blocking_tasks = 0;
        assert!(matches!(
            config.validate(),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        config.connection.max_blocking_tasks = 1;
        config.validate()?;
        Ok(())
    }

    /// Configured framing is independently validated before actual transport construction.
    #[test]
    fn native_frame_ceiling_defaults_roundtrips_and_validates_before_connect(
    ) -> Result<(), Box<dyn StdError>> {
        let mut config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
            "connection": {"serviceUrl": "pulsar://127.0.0.1:6650"},
            "downlink": {"enabled": false}
        }))?;
        assert_eq!(config.connection.max_frame_bytes, 8 * 1024 * 1024);
        config.connection.max_frame_bytes = 4096;
        let roundtrip: PulsarPluginConfig = serde_json::from_value(serde_json::to_value(&config)?)?;
        assert_eq!(roundtrip.connection.max_frame_bytes, 4096);
        roundtrip.validate()?;
        for limit in [0, 7] {
            config.connection.max_frame_bytes = limit;
            assert!(matches!(
                config.validate(),
                Err(NorthwardError::ConfigurationError { .. })
            ));
        }
        if let Some(limit) = (u32::MAX as usize).checked_add(1) {
            config.connection.max_frame_bytes = limit;
            assert!(matches!(
                config.validate(),
                Err(NorthwardError::ConfigurationError { .. })
            ));
        }
        config.connection.max_frame_bytes = 8;
        config.validate()?;
        Ok(())
    }

    /// The numeric consumer policy is validated before a connection and survives persistence.
    #[test]
    fn native_downlink_limits_default_roundtrip_and_refuse_invalid_policy(
    ) -> Result<(), Box<dyn StdError>> {
        let mut config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
            "connection": {"serviceUrl": "pulsar://127.0.0.1:6650"}
        }))?;
        assert_eq!(config.downlink.max_decoded_payload_bytes, 8 * 1024 * 1024);
        assert_eq!(config.downlink.max_batch_messages, 4096);
        assert_eq!(config.downlink.max_zstd_window_bytes, 8 * 1024 * 1024);
        config.downlink.max_decoded_payload_bytes = 1024;
        config.downlink.max_batch_messages = 8;
        config.downlink.max_zstd_window_bytes = 2048;
        let roundtrip: PulsarPluginConfig = serde_json::from_value(serde_json::to_value(&config)?)?;
        assert_eq!(roundtrip.downlink.max_decoded_payload_bytes, 1024);
        assert_eq!(roundtrip.downlink.max_batch_messages, 8);
        assert_eq!(roundtrip.downlink.max_zstd_window_bytes, 2048);
        roundtrip.validate()?;
        config.downlink.max_decoded_payload_bytes = 0;
        assert!(matches!(
            config.validate(),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        config.downlink.max_decoded_payload_bytes = 1024;
        config.downlink.max_batch_messages = 0;
        assert!(matches!(
            config.validate(),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        config.downlink.max_batch_messages = 8;
        config.downlink.max_zstd_window_bytes = 1023;
        assert!(matches!(
            config.validate(),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        Ok(())
    }

    /// Request policy is positive, serialized and validated before network construction.
    #[test]
    fn native_request_limits_default_roundtrip_and_validate() -> Result<(), Box<dyn StdError>> {
        let mut config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
            "connection": {"serviceUrl": "pulsar://127.0.0.1:6650"}
        }))?;
        assert_eq!(config.connection.max_data_requests, 256);
        assert_eq!(config.connection.max_control_requests, 32);
        assert_eq!(config.connection.max_control_messages, 128);
        config.connection.max_data_requests = 1;
        config.connection.max_control_requests = 2;
        config.connection.max_control_messages = 3;
        let roundtrip: PulsarPluginConfig = serde_json::from_value(serde_json::to_value(&config)?)?;
        assert_eq!(roundtrip.connection.max_data_requests, 1);
        assert_eq!(roundtrip.connection.max_control_requests, 2);
        assert_eq!(roundtrip.connection.max_control_messages, 3);
        roundtrip.validate()?;
        config.connection.max_data_requests = 0;
        assert!(matches!(
            config.validate(),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        config.connection.max_data_requests = 1;
        config.connection.max_control_requests = 0;
        assert!(matches!(
            config.validate(),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        config.connection.max_control_requests = 1;
        config.connection.max_control_messages = 0;
        assert!(matches!(
            config.validate(),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        Ok(())
    }

    /// Discovery and pipeline policy is roundtripped and rejected before network work.
    #[test]
    fn subscription_policy_defaults_roundtrip_and_refuses_zero() -> Result<(), Box<dyn StdError>> {
        let mut config: PulsarPluginConfig = serde_json::from_value(
            serde_json::json!({"connection": {"serviceUrl": "pulsar://127.0.0.1:6650"}}),
        )?;
        assert_eq!(config.downlink.max_physical_consumers, 256);
        assert_eq!(config.downlink.max_subscription_topic_bytes, 256 * 1024);
        assert_eq!(config.downlink.receiver_queue_size, 128);
        config.downlink.max_physical_consumers = 2;
        config.downlink.max_subscription_topic_bytes = 4096;
        config.downlink.receiver_queue_size = 4;
        let roundtrip: PulsarPluginConfig = serde_json::from_value(serde_json::to_value(&config)?)?;
        assert_eq!(roundtrip.downlink.max_physical_consumers, 2);
        assert_eq!(roundtrip.downlink.max_subscription_topic_bytes, 4096);
        assert_eq!(roundtrip.downlink.receiver_queue_size, 4);
        roundtrip.validate()?;
        config.downlink.max_physical_consumers = 0;
        assert!(matches!(
            config.validate(),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        config.downlink.max_physical_consumers = 2;
        config.downlink.max_subscription_topic_bytes = 0;
        assert!(matches!(
            config.validate(),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        config.downlink.max_subscription_topic_bytes = 4096;
        config.downlink.receiver_queue_size = 0;
        assert!(matches!(
            config.validate(),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        Ok(())
    }
    /// Persisted policy must preserve bounded registration waits and reject tight-loop NACK settings.
    #[test]
    fn durable_registration_and_redelivery_policy_roundtrips_and_rejects_invalid_bounds(
    ) -> Result<(), Box<dyn StdError>> {
        let mut config: PulsarPluginConfig = serde_json::from_value(serde_json::json!({
            "connection": {"serviceUrl": "pulsar://127.0.0.1:6650"},
            "downlink": {"controlRegistrationTimeoutMs": 5000, "negativeAckRedeliveryDelayMs": 250}
        }))?;
        let persisted: PulsarPluginConfig = serde_json::from_value(serde_json::to_value(&config)?)?;
        let policy = SubscriptionLimits::try_from(&persisted.downlink)?;
        assert_eq!(policy.control_registration_timeout, Duration::from_secs(5));
        assert_eq!(
            policy.negative_ack_redelivery_delay,
            Duration::from_millis(250)
        );
        for value in [0, 120_001] {
            config.downlink.control_registration_timeout_ms = value;
            assert!(matches!(
                config.validate(),
                Err(NorthwardError::ConfigurationError { .. })
            ));
        }
        config.downlink.control_registration_timeout_ms = 5000;
        for value in [0, 300_001] {
            config.downlink.negative_ack_redelivery_delay_ms = value;
            assert!(matches!(
                config.validate(),
                Err(NorthwardError::ConfigurationError { .. })
            ));
        }
        config.downlink.negative_ack_redelivery_delay_ms = 250;
        config.validate()?;
        Ok(())
    }
}
