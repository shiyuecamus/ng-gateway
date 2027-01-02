//! Configuration types for the Kafka northward plugin.
//!
//! Notes:
//! - All config structs are `Serialize`/`Deserialize` and compatible with the gateway UI schema.
//! - This module intentionally mirrors the shape of `ng-plugin-pulsar` for consistent UX.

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
use serde::{Deserialize, Serialize};

/// Kafka plugin configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KafkaPluginConfig {
    /// Transport-level connection and security configuration.
    pub connection: KafkaConnectionConfig,
    /// Uplink mappings (Gateway -> Kafka), by `NorthwardData` kind.
    #[serde(default)]
    pub uplink: UplinkConfig,
    /// Downlink mappings (Kafka -> Gateway).
    #[serde(default)]
    pub downlink: DownlinkConfig,
}

impl PluginConfig for KafkaPluginConfig {}

impl KafkaPluginConfig {
    /// Validate every stored mapping before commit, including disabled routes.
    pub(crate) fn validate(&self) -> NorthwardResult<()> {
        self.uplink.producer.validate()?;
        self.downlink.header_limits.validate()?;
        self.downlink.admission.validate()?;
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

#[cfg(test)]
mod ordering_tests {
    use super::{
        CompiledRoutingTemplate, KafkaPluginConfig, KafkaProducerConfig, NorthwardError,
        UplinkEventKind,
    };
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
                    "connection": {"bootstrapServers":"127.0.0.1:9092"},
                    (direction): {
                        "enabled": master,
                        (slot): {
                            "enabled": enabled,
                            "payload": {"mode":"mapped_json", "exprDialect":"jq_v1",
                                "config": {"value": ".values | length"}}
                        }
                    }
                });
                let valid: KafkaPluginConfig = serde_json::from_value(wire.clone())?;
                valid.validate()?;
                for expr in ["[", "def f: f; f", "range(2)", ".."] {
                    wire[direction][slot]["payload"]["config"]["value"] = serde_json::json!(expr);
                    let invalid: KafkaPluginConfig = serde_json::from_value(wire.clone())?;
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
            let mut wire = serde_json::json!({"connection": {"bootstrapServers":"127.0.0.1:9092"}});
            wire[direction][slot] = serde_json::json!({
                "enabled": true,
                "payload": {"mode": "mapped_json", "config": {"value": ".value"}}
            });
            assert!(serde_json::from_value::<KafkaPluginConfig>(wire.clone()).is_err());
            wire[direction][slot]["payload"]["exprDialect"] = serde_json::json!("unknown");
            assert!(serde_json::from_value::<KafkaPluginConfig>(wire.clone()).is_err());
            wire[direction][slot]["payload"]["exprDialect"] = serde_json::json!("jq_v1");
            let valid: KafkaPluginConfig = serde_json::from_value(wire.clone())?;
            valid.validate()?;
            wire[direction][slot]["payload"]["limits"] = serde_json::json!({"evalTimeoutMs": 0});
            let invalid: KafkaPluginConfig = serde_json::from_value(wire)?;
            assert!(matches!(
                invalid.validate(),
                Err(NorthwardError::ConfigurationError { .. })
            ));
        }
        Ok(())
    }

    #[test]
    fn time_dependent_or_ambiguous_stream_routing_is_rejected() {
        for template in [
            "",
            " ",
            "{{ts}}",
            "{{random}}",
            "{{default device_id ts}}",
            "{{#if device_id}}a{{/if}}",
            "{{{device_id}}}",
            "{{device_id",
        ] {
            assert!(
                CompiledRoutingTemplate::compile(template, UplinkEventKind::Telemetry).is_err(),
                "accepted {template:?}"
            );
        }
        for template in [
            "fixed-stream",
            "{{device_id}}",
            "ng.{{event_kind}}.{{device_name}}",
        ] {
            assert!(
                CompiledRoutingTemplate::compile(template, UplinkEventKind::Telemetry).is_ok(),
                "rejected {template:?}"
            );
        }
    }

    #[test]
    fn unsafe_native_ordering_settings_are_not_configurable() {
        for old in [
            serde_json::json!({"enableIdempotence":false}),
            serde_json::json!({"acks":"one"}),
        ] {
            assert!(serde_json::from_value::<KafkaProducerConfig>(old).is_err());
        }
        for max_inflight in [0, 6] {
            assert!(KafkaProducerConfig {
                max_inflight,
                ..KafkaProducerConfig::default()
            }
            .validate()
            .is_err());
        }
    }
}

/// Kafka transport configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KafkaConnectionConfig {
    /// Comma-separated list of broker addresses.
    ///
    /// Example: `127.0.0.1:9092` or `kafka-1:9092,kafka-2:9092`.
    pub bootstrap_servers: String,
    /// Optional Kafka client.id.
    ///
    /// If not set, the plugin will generate a stable client id derived from `app_id`.
    #[serde(default)]
    pub client_id: Option<String>,
    /// Security options: plaintext/ssl/sasl_plaintext/sasl_ssl.
    #[serde(default)]
    pub security: KafkaSecurityConfig,
}

/// Kafka security configuration.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct KafkaSecurityConfig {
    /// Transport protocol.
    #[serde(default)]
    pub protocol: KafkaSecurityProtocol,
    /// TLS options (used when `protocol` is `ssl` or `sasl_ssl`).
    #[serde(default)]
    pub tls: Option<KafkaTlsConfig>,
    /// SASL options (used when `protocol` is `sasl_plaintext` or `sasl_ssl`).
    #[serde(default)]
    pub sasl: Option<KafkaSaslConfig>,
}

/// Supported Kafka security protocols.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KafkaSecurityProtocol {
    /// No transport security.
    #[default]
    Plaintext,
    /// TLS transport (SSL).
    Ssl,
    /// SASL authentication over plaintext.
    SaslPlaintext,
    /// SASL authentication over TLS.
    SaslSsl,
}

/// Kafka TLS configuration (mapped to librdkafka `ssl.*` options).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct KafkaTlsConfig {
    /// Path to CA certificate bundle.
    #[serde(default)]
    pub ca_location: Option<String>,
    /// Path to client certificate (PEM).
    #[serde(default)]
    pub certificate_location: Option<String>,
    /// Path to client private key (PEM).
    #[serde(default)]
    pub key_location: Option<String>,
    /// Password for private key (if encrypted).
    #[serde(default)]
    pub key_password: Option<String>,
    /// TLS hostname verification algorithm (librdkafka: `ssl.endpoint.identification.algorithm`).
    ///
    /// Typical values: `https` (enable) or empty string (disable).
    #[serde(default)]
    pub endpoint_identification_algorithm: Option<String>,
}

/// Kafka SASL configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KafkaSaslConfig {
    /// SASL mechanism.
    #[serde(default)]
    pub mechanism: KafkaSaslMechanism,
    /// SASL username.
    pub username: String,
    /// SASL password.
    pub password: String,
}

/// Supported SASL mechanisms.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KafkaSaslMechanism {
    /// SASL/PLAIN.
    #[default]
    Plain,
    /// SASL/SCRAM-SHA-256.
    ScramSha256,
    /// SASL/SCRAM-SHA-512.
    ScramSha512,
}

/// Producer configuration (mapped to librdkafka producer options).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KafkaProducerConfig {
    /// Compression algorithm.
    #[serde(default)]
    pub compression: KafkaCompression,
    /// Linger time for batching (ms).
    #[serde(default = "KafkaProducerConfig::default_linger_ms")]
    pub linger_ms: u32,
    /// Maximum number of messages in a batch (`batch.num.messages`).
    #[serde(default = "KafkaProducerConfig::default_batch_num_messages")]
    pub batch_num_messages: u32,
    /// Maximum batch size in bytes (`batch.size`).
    #[serde(default = "KafkaProducerConfig::default_batch_size_bytes")]
    pub batch_size_bytes: u32,
    /// Message timeout (ms) (`message.timeout.ms`).
    #[serde(default = "KafkaProducerConfig::default_message_timeout_ms")]
    pub message_timeout_ms: u32,
    /// Request timeout (ms) (`request.timeout.ms`).
    #[serde(default = "KafkaProducerConfig::default_request_timeout_ms")]
    pub request_timeout_ms: u32,
    /// Max in-flight requests per connection (`max.in.flight.requests.per.connection`).
    ///
    /// This can affect ordering guarantees when retries happen.
    #[serde(default = "KafkaProducerConfig::default_max_inflight")]
    pub max_inflight: u32,
    /// Maximum time allowed to clear native queued/in-flight sends during shutdown.
    #[serde(default = "KafkaProducerConfig::default_close_timeout_ms")]
    pub close_timeout_ms: u64,
}

impl KafkaProducerConfig {
    pub(crate) fn validate(&self) -> NorthwardResult<()> {
        if !(1..=5).contains(&self.max_inflight) || self.close_timeout_ms == 0 {
            return Err(NorthwardError::ConfigurationError {
                message: "Kafka maxInflight must be 1..=5 and closeTimeoutMs must be positive"
                    .into(),
            });
        }
        Ok(())
    }

    fn default_close_timeout_ms() -> u64 {
        10_000
    }

    fn default_linger_ms() -> u32 {
        5
    }

    fn default_batch_num_messages() -> u32 {
        1000
    }

    fn default_batch_size_bytes() -> u32 {
        // 128 KiB
        128 * 1024
    }

    fn default_message_timeout_ms() -> u32 {
        30_000
    }

    fn default_request_timeout_ms() -> u32 {
        10_000
    }

    fn default_max_inflight() -> u32 {
        5
    }
}

impl Default for KafkaProducerConfig {
    fn default() -> Self {
        Self {
            compression: KafkaCompression::default(),
            linger_ms: KafkaProducerConfig::default_linger_ms(),
            batch_num_messages: KafkaProducerConfig::default_batch_num_messages(),
            batch_size_bytes: KafkaProducerConfig::default_batch_size_bytes(),
            message_timeout_ms: KafkaProducerConfig::default_message_timeout_ms(),
            request_timeout_ms: KafkaProducerConfig::default_request_timeout_ms(),
            max_inflight: KafkaProducerConfig::default_max_inflight(),
            close_timeout_ms: KafkaProducerConfig::default_close_timeout_ms(),
        }
    }
}

/// Compression for Kafka producer.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KafkaCompression {
    None,
    Gzip,
    Snappy,
    #[default]
    Lz4,
    Zstd,
}

/// Default `true` helper for config toggles.
fn default_enabled_true() -> bool {
    true
}

// ===== mappings =====

/// Uplink mapping configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UplinkConfig {
    /// Master switch for uplink mappings.
    ///
    /// NOTE: Defaults to `true` for backward compatibility.
    #[serde(default = "default_enabled_true")]
    pub enabled: bool,
    /// Capacity of the internal outbound publish queue (handle -> publisher task).
    ///
    /// # Why this exists
    /// The gateway core already applies backpressure on the "Gateway -> Plugin" queue
    /// via `QueuePolicy.capacity`, but the Kafka plugin has its own internal queue to keep
    /// `submit_delivery()` CPU-only and non-blocking.
    ///
    /// If this value is too small, high-throughput uplink may hit `try_send` failures and report
    /// `outbound queue rejected`.
    ///
    /// # Notes
    /// - This queue is **bounded** and intended as a short burst buffer only.
    /// - Values `<= 0` are treated as `1` by the connector.
    #[serde(default = "UplinkConfig::default_outbound_queue_capacity")]
    pub outbound_queue_capacity: u32,
    /// Producer settings for uplink publish.
    #[serde(default)]
    pub producer: KafkaProducerConfig,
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
            outbound_queue_capacity: UplinkConfig::default_outbound_queue_capacity(),
            producer: KafkaProducerConfig::default(),
            device_connected: EventUplink::default(),
            device_disconnected: EventUplink::default(),
            telemetry: EventUplink::default(),
            attributes: EventUplink::default(),
        }
    }
}

impl UplinkConfig {
    /// Default outbound queue capacity for the Kafka plugin.
    ///
    /// NOTE: This is a reasonable default for gateway workloads. Tune via config when:
    /// - you have many dynamic topics, or
    /// - the platform is temporarily slow and you want to absorb short bursts.
    fn default_outbound_queue_capacity() -> u32 {
        1024
    }
}

/// Uplink mapping slot for one `NorthwardData` kind.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventUplink {
    #[serde(default)]
    pub enabled: bool,
    /// Topic template for uplink publish.
    #[serde(default = "EventUplink::default_uplink_topic")]
    pub topic: String,
    /// Message key template (Kafka record key).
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
        "ng.uplink.{{event_kind}}.{{device_name}}".to_string()
    }

    fn default_uplink_key() -> String {
        "{{device_id}}".to_string()
    }
}

/// Downlink (Kafka -> Gateway).
///
/// We wrap the SDK downlink config to customize default topics for Kafka.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownlinkConfig {
    /// Master switch for downlink subscription and mappings.
    #[serde(default = "default_enabled_true")]
    pub enabled: bool,
    /// Cumulative native header limits before any SDK routing work.
    #[serde(default)]
    pub header_limits: KafkaHeaderLimits,
    /// Original host receipt waiters and transport byte capacity.
    #[serde(default)]
    pub admission: ConsumerLimits,
    /// Downlink mappings (Kafka -> Gateway), by `NorthwardEvent` kind.
    #[serde(default = "DownlinkConfig::default_write_point")]
    pub write_point: EventDownlink,
    #[serde(default = "DownlinkConfig::default_command_received")]
    pub command_received: EventDownlink,
    #[serde(default = "DownlinkConfig::default_rpc_response_received")]
    pub rpc_response_received: EventDownlink,
}

impl Default for DownlinkConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            header_limits: KafkaHeaderLimits::default(),
            admission: ConsumerLimits::default(),
            write_point: DownlinkConfig::default_write_point(),
            command_received: DownlinkConfig::default_command_received(),
            rpc_response_received: DownlinkConfig::default_rpc_response_received(),
        }
    }
}

/// One assigned partition may own one control waiter. The aggregate limits
/// are independent of the outbound producer and its callback queue.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct ConsumerLimits {
    pub max_records: usize,
    pub max_bytes: usize,
    pub registration_ms: usize,
    pub assignment_ms: usize,
}

impl Default for ConsumerLimits {
    fn default() -> Self {
        Self {
            max_records: 32,
            max_bytes: 16 * 1024 * 1024,
            registration_ms: 120_000,
            assignment_ms: 30_000,
        }
    }
}

impl ConsumerLimits {
    pub(crate) const MAX_RECORDS: usize = 4096;
    pub(crate) const MAX_BYTES: usize = 256 * 1024 * 1024;
    pub(crate) const MAX_WAIT_MS: usize = 240_000;
    fn validate(self) -> NorthwardResult<()> {
        if !(1..=Self::MAX_RECORDS).contains(&self.max_records)
            || !(1024..=Self::MAX_BYTES).contains(&self.max_bytes)
            || !(1..=Self::MAX_WAIT_MS).contains(&self.registration_ms)
            || !(1..=Self::MAX_WAIT_MS).contains(&self.assignment_ms)
        {
            return Err(NorthwardError::ConfigurationError {
                message: "invalid consumer receipt or assignment limits".into(),
            });
        }
        Ok(())
    }
}

/// Bound the work of inspecting original native Kafka headers.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct KafkaHeaderLimits {
    /// Maximum native header count, including headers without values.
    pub max_count: usize,
    /// Maximum sum of UTF-8 key bytes and original optional value bytes.
    pub max_bytes: usize,
}

impl KafkaHeaderLimits {
    /// Absolute inspection count ceiling for one native record.
    pub(crate) const MAX_COUNT: usize = 4096;
    /// Absolute inspection byte ceiling for one native record.
    pub(crate) const MAX_BYTES: usize = 4 * 1024 * 1024;

    fn validate(self) -> NorthwardResult<()> {
        if !(1..=Self::MAX_COUNT).contains(&self.max_count)
            || !(1..=Self::MAX_BYTES).contains(&self.max_bytes)
        {
            return Err(NorthwardError::ConfigurationError {
                message: format!(
                    "Kafka downlink header limits must be within 1..={} headers and 1..={} bytes",
                    Self::MAX_COUNT,
                    Self::MAX_BYTES
                ),
            });
        }
        Ok(())
    }
}

impl Default for KafkaHeaderLimits {
    fn default() -> Self {
        Self {
            max_count: 128,
            max_bytes: 64 * 1024,
        }
    }
}

impl DownlinkConfig {
    fn default_write_point() -> EventDownlink {
        EventDownlink {
            topic: "ng.downlink".to_string(),
            ..Default::default()
        }
    }

    fn default_command_received() -> EventDownlink {
        EventDownlink {
            topic: "ng.downlink".to_string(),
            ..Default::default()
        }
    }

    fn default_rpc_response_received() -> EventDownlink {
        EventDownlink {
            topic: "ng.downlink".to_string(),
            ..Default::default()
        }
    }
}
