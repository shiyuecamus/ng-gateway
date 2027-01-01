use super::tls_transport::{IdentityFiles, TransportInput};
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    northward::PluginConfig,
};
use rumqttc::{tokio_rustls::rustls::pki_types::ServerName, QoS};
use serde::{Deserialize, Serialize};
use std::{
    fmt::Debug,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    path::PathBuf,
};
use tokio::sync::Semaphore;
fn invalid(reason: &'static str) -> IoError {
    IoError::new(StdErrorKind::InvalidData, reason)
}

/// Runtime values are explicit; there is no insecure certificate-verification mode.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TransportSettings {
    /// Enable server-authenticated TLS; X.509 modes always enable it.
    pub tls: bool,
    /// Exclusive CA PEM file for this app; absent uses the platform trust store.
    pub ca_path: Option<String>,
    /// Verified TLS identity, independent of the dial endpoint when specified.
    pub server_name: Option<String>,
    /// Maximum bytes in each local material file and in the platform trust collection.
    pub max_material_bytes: usize,
    /// Maximum certificates accepted from one local trust source.
    pub max_certificates: usize,
    /// Maximum unique socket candidates retained from system resolution.
    pub max_resolved_addresses: usize,
    /// Explicit rustls application-data buffering limit.
    pub tls_buffer_bytes: usize,
}

impl Default for TransportSettings {
    fn default() -> Self {
        Self {
            tls: false,
            ca_path: None,
            server_name: None,
            max_material_bytes: 1024 * 1024,
            max_certificates: 1024,
            max_resolved_addresses: 16,
            tls_buffer_bytes: 64 * 1024,
        }
    }
}

impl TransportSettings {
    pub(crate) fn validate(&self) -> StdResult<()> {
        if !(256..=16 * 1024 * 1024).contains(&self.max_material_bytes)
            || !(1..=8192).contains(&self.max_certificates)
            || !(1..=64).contains(&self.max_resolved_addresses)
            || !(16 * 1024..=1024 * 1024).contains(&self.tls_buffer_bytes)
            || self
                .ca_path
                .as_ref()
                .is_some_and(|path| path.is_empty() || path.len() > 4096)
        {
            return Err(invalid("invalid MQTT transport limits"));
        }
        if let Some(name) = &self.server_name {
            ServerName::try_from(name.as_str())
                .map_err(|_| invalid("invalid MQTT TLS server name"))?;
        }
        Ok(())
    }
}

/// ThingsBoard plugin configuration
///
/// This configuration supports multiple connection modes and communication settings.
/// It's designed to handle various authentication methods and provision scenarios.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThingsBoardPluginConfig {
    /// Connection configuration (authentication and provision)
    pub connection: ConnectionConfig,
    /// Communication configuration (MQTT settings)
    pub communication: CommunicationConfig,
}

impl PluginConfig for ThingsBoardPluginConfig {}

/// Connection configuration for ThingsBoard
///
/// Supports two main modes:
/// 1. **Direct Connection**: Use pre-configured credentials (None, UsernamePassword, Token, X509)
/// 2. **Provision**: Dynamically provision device and obtain credentials
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ConnectionConfig {
    /// Direct connection without authentication (not recommended for production)
    None {
        /// MQTT broker host
        host: String,
        /// MQTT broker port
        port: u16,
        /// Optional client ID (auto-generated if not provided)
        #[serde(skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
    },

    /// Direct connection with username/password authentication
    UsernamePassword {
        /// MQTT broker host
        host: String,
        /// MQTT broker port
        port: u16,
        /// Optional client ID (auto-generated if not provided)
        #[serde(skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
        /// MQTT username
        username: String,
        /// MQTT password
        password: String,
    },

    /// Direct connection with access token authentication
    Token {
        /// MQTT broker host
        host: String,
        /// MQTT broker port
        port: u16,
        /// Optional client ID (auto-generated if not provided)
        #[serde(skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
        /// ThingsBoard access token
        access_token: String,
    },

    /// Direct connection with X.509 certificate authentication
    X509Certificate {
        /// MQTT broker host
        host: String,
        /// MQTT broker TLS port
        tls_port: u16,
        /// Optional client ID (auto-generated if not provided)
        #[serde(skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
        /// Path to client certificate file (PEM format)
        cert_path: String,
        /// Path to client private key file (PEM format)
        private_key_path: String,
    },

    /// Provision mode - dynamically obtain credentials from ThingsBoard
    Provision {
        /// Provision server host
        host: String,
        /// Provision server port (for non-X509 methods)
        port: u16,
        /// Provision server TLS port (for X509 method)
        tls_port: u16,
        /// Absolute timeout for transport preparation and all provision retries.
        timeout_ms: u64,
        /// Maximum provision attempts (0 retries until the absolute timeout).
        max_retries: u32,
        /// Delay between provision retries in milliseconds
        retry_delay_ms: u64,
        /// Provision device key (from ThingsBoard device profile)
        provision_device_key: String,
        /// Provision device secret (from ThingsBoard device profile)
        provision_device_secret: String,
        /// Provision method (determines credential type to request)
        provision_method: ProvisionMethod,
        /// Local leaf certificate/chain for X.509 registration; private keys never come from responses.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cert_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        private_key_path: Option<String>,
    },
}

/// Provision method for ThingsBoard device provisioning
///
/// This determines what type of credentials will be requested and received.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ProvisionMethod {
    /// Request access token credentials
    AccessToken,
    /// Request MQTT basic auth credentials (username/password)
    MqttBasic,
    /// Request X.509 certificate credentials
    X509Certificate,
}

/// Communication configuration for MQTT
///
/// These settings control how the plugin communicates with ThingsBoard
/// after connection is established.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommunicationConfig {
    /// TLS, material, DNS and socket preparation policy. X.509 always requires TLS.
    #[serde(default)]
    pub transport: TransportSettings,
    /// Message format for telemetry and attributes
    #[serde(default = "CommunicationConfig::default_message_format")]
    pub message_format: MessageFormat,
    /// MQTT QoS level (0, 1, or 2)
    #[serde(default = "CommunicationConfig::default_qos")]
    pub qos: u8,
    /// Whether to retain messages
    #[serde(default = "CommunicationConfig::default_retain_messages")]
    pub retain_messages: bool,
    /// Maximum payload size (bytes) for a single MQTT publish.
    ///
    /// Some brokers (including common ThingsBoard deployments) enforce a strict
    /// maximum packet size. Rumqttc also validates this limit and will fail the
    /// session if we attempt to publish an oversized packet.
    ///
    /// This limit is applied after JSON serialization, so it reflects the real
    /// bytes sent on the wire (excluding MQTT framing overhead).
    #[serde(default = "CommunicationConfig::default_max_payload_bytes")]
    pub max_payload_bytes: usize,
    /// MQTT Remaining Length ceiling checked by the native decoder before body reservation.
    #[serde(default = "CommunicationConfig::default_incoming_packet_bytes")]
    pub max_incoming_packet_bytes: usize,
    /// MQTT keep-alive interval in seconds
    #[serde(default = "CommunicationConfig::default_keep_alive")]
    pub keep_alive: u16,
    /// MQTT clean session flag
    #[serde(default = "CommunicationConfig::default_clean_session")]
    pub clean_session: bool,
    /// Absolute ingress budget from the original receipt, including pre-SUBACK waiting.
    #[serde(default = "CommunicationConfig::default_registration_timeout")]
    pub control_registration_timeout_ms: u64,
    /// Maximum ordinary deliveries retained from encoding through native confirmation.
    ///
    /// Dropping a waiter does not return a slot while its native payload survives.
    #[serde(default = "CommunicationConfig::default_outbound_queue_capacity")]
    pub outbound_queue_capacity: usize,
    /// Independent maximum retained RPC replies; telemetry cannot borrow these slots.
    #[serde(default = "CommunicationConfig::default_reply_queue_capacity")]
    pub reply_queue_capacity: usize,
    /// Ordinary native publish/notice window; reply slots are added independently.
    #[serde(default = "CommunicationConfig::default_publish_inflight_capacity")]
    pub publish_inflight_capacity: u16,
}

/// Validated host and native capacities for the two actual ThingsBoard publish lanes.
pub(crate) struct PublishLimits {
    /// Combined bounded host mailbox; each lane also has lifetime admission slots.
    pub host_queue: usize,
    /// Native ordinary publish/notice maximum.
    pub data_inflight: usize,
    /// Native reply publish/notice reserve unavailable to ordinary data.
    pub reply_inflight: usize,
    /// Full native request-channel/protocol in-flight bound.
    pub native_inflight: u16,
}

impl TryFrom<&CommunicationConfig> for PublishLimits {
    type Error = NorthwardError;
    fn try_from(config: &CommunicationConfig) -> NorthwardResult<Self> {
        let host_queue = config
            .outbound_queue_capacity
            .checked_add(config.reply_queue_capacity)
            .filter(|value| *value <= Semaphore::MAX_PERMITS)
            .ok_or_else(|| NorthwardError::ConfigurationError {
                message: "ThingsBoard combined delivery capacity exceeds the supported count bound"
                    .into(),
            })?;
        if config.outbound_queue_capacity == 0
            || config.reply_queue_capacity == 0
            || config.publish_inflight_capacity == 0
            || config.publish_inflight_capacity == u16::MAX
        {
            return Err(NorthwardError::ConfigurationError {message: "ThingsBoard data/reply capacities must be positive and ordinary native publish capacity must be between one and 65534".into()});
        }
        let data = usize::from(config.publish_inflight_capacity);
        let replies = config
            .reply_queue_capacity
            .min(usize::from(u16::MAX) - data);
        let native_inflight =
            u16::try_from(data + replies).map_err(|_| NorthwardError::ConfigurationError {
                message: "ThingsBoard total native window exceeds MQTT packet identifiers".into(),
            })?;
        Ok(Self {
            host_queue,
            data_inflight: data,
            reply_inflight: replies,
            native_inflight,
        })
    }
}

impl CommunicationConfig {
    /// Reject malformed count and wire policy before constructing channels or connecting.
    pub fn validate(&self) -> NorthwardResult<()> {
        self.transport
            .validate()
            .map_err(|error| NorthwardError::ConfigurationError {
                message: error.to_string(),
            })?;
        PublishLimits::try_from(self)?;
        if self.max_incoming_packet_bytes == 0 || self.max_incoming_packet_bytes > 268_435_455 {
            return Err(NorthwardError::ConfigurationError {
                message:
                    "ThingsBoard incoming MQTT Remaining Length limit must be 1..268435455 bytes"
                        .into(),
            });
        }
        if !(1..=120_000).contains(&self.control_registration_timeout_ms) {
            return Err(NorthwardError::ConfigurationError {
                message: "control registration timeout must be 1..120000 ms".into(),
            });
        }
        if self.qos > 2
            || !(256..=1024 * 1024).contains(&self.max_payload_bytes)
            || !(5..=3600).contains(&self.keep_alive)
        {
            return Err(NorthwardError::ConfigurationError {message: "ThingsBoard requires QoS 0..2, payload 256..1048576 bytes and keep-alive 5..3600 seconds".into()});
        }
        Ok(())
    }

    /// Bound the complete native PUBLISH frame, including its largest legal topic.
    pub(crate) fn outgoing_packet_bytes(&self) -> NorthwardResult<usize> {
        self.max_payload_bytes
            .checked_add(usize::from(u16::MAX) + 9)
            .ok_or_else(|| NorthwardError::ConfigurationError {
                message: "ThingsBoard outgoing packet limit overflow".into(),
            })
    }

    /// Translate the validated wire QoS policy; all production constructors validate first.
    pub fn qos(&self) -> QoS {
        match self.qos {
            0 => QoS::AtMostOnce,
            1 => QoS::AtLeastOnce,
            2 => QoS::ExactlyOnce,
            _ => QoS::AtLeastOnce,
        }
    }
}

/// Message format for data encoding
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MessageFormat {
    /// JSON format (human-readable, larger size)
    Json,
    /// Protocol Buffers format (binary, smaller size, faster)
    Protobuf,
}

impl CommunicationConfig {
    // Default value functions for serde
    fn default_message_format() -> MessageFormat {
        MessageFormat::Json
    }

    fn default_qos() -> u8 {
        1
    }

    fn default_retain_messages() -> bool {
        false
    }

    fn default_max_payload_bytes() -> usize {
        // Default to 9KB to stay under common 10KB broker limits with headroom.
        9 * 1024
    }

    /// Preserve the original native 10 KiB incoming frame default as an explicit operator policy.
    fn default_incoming_packet_bytes() -> usize {
        10 * 1024
    }

    fn default_keep_alive() -> u16 {
        60
    }

    fn default_registration_timeout() -> u64 {
        5000
    }

    fn default_clean_session() -> bool {
        false
    }

    /// Reserve an independent bounded reply backlog by default.
    fn default_reply_queue_capacity() -> usize {
        16
    }

    /// Preserve the prior native MQTT default window while splitting its ownership.
    fn default_publish_inflight_capacity() -> u16 {
        100
    }

    fn default_outbound_queue_capacity() -> usize {
        1024
    }
}

impl Default for CommunicationConfig {
    fn default() -> Self {
        Self {
            transport: TransportSettings::default(),
            message_format: CommunicationConfig::default_message_format(),
            qos: CommunicationConfig::default_qos(),
            retain_messages: CommunicationConfig::default_retain_messages(),
            max_payload_bytes: CommunicationConfig::default_max_payload_bytes(),
            max_incoming_packet_bytes: CommunicationConfig::default_incoming_packet_bytes(),
            keep_alive: CommunicationConfig::default_keep_alive(),
            clean_session: CommunicationConfig::default_clean_session(),
            control_registration_timeout_ms: Self::default_registration_timeout(),
            outbound_queue_capacity: CommunicationConfig::default_outbound_queue_capacity(),
            reply_queue_capacity: CommunicationConfig::default_reply_queue_capacity(),
            publish_inflight_capacity: CommunicationConfig::default_publish_inflight_capacity(),
        }
    }
}

impl ThingsBoardPluginConfig {
    /// Validate the complete credential/transport policy before files, workers or sockets.
    pub fn validate(&self) -> NorthwardResult<()> {
        self.communication.validate()?;
        let error = || NorthwardError::ConfigurationError {
            message: "invalid ThingsBoard endpoint, credentials or local X.509 identity".into(),
        };
        if self.host().is_empty() || self.host().len() > 253 || self.port() == 0 {
            return Err(error());
        }
        let text = |value: &str| {
            !value.is_empty() && value.len() <= usize::from(u16::MAX) && !value.contains('\0')
        };
        match &self.connection {
            ConnectionConfig::UsernamePassword {
                username, password, ..
            } if !text(username) || password.len() > usize::from(u16::MAX) => return Err(error()),
            ConnectionConfig::Token { access_token, .. } if !text(access_token) => {
                return Err(error())
            }
            ConnectionConfig::Provision {
                timeout_ms,
                retry_delay_ms,
                max_retries,
                provision_device_key,
                provision_device_secret,
                ..
            } if !(1..=600000).contains(timeout_ms)
                || *retry_delay_ms > 600000
                || *max_retries > 1000
                || !text(provision_device_key)
                || !text(provision_device_secret) =>
            {
                return Err(error())
            }
            _ => {}
        }
        if !self.uses_tls()
            && (self.communication.transport.ca_path.is_some()
                || self.communication.transport.server_name.is_some())
        {
            return Err(error());
        }
        let _ = self.transport_input(true)?;
        Ok(())
    }

    /// Normal X.509 owns a local key; provisioning bootstrap verifies only the server.
    pub(crate) fn transport_input(&self, client_identity: bool) -> NorthwardResult<TransportInput> {
        let identity = match &self.connection {
            ConnectionConfig::X509Certificate {
                cert_path,
                private_key_path,
                ..
            } => Some((cert_path.as_str(), private_key_path.as_str())),
            ConnectionConfig::Provision {
                provision_method: ProvisionMethod::X509Certificate,
                cert_path,
                private_key_path,
                ..
            } => Some((
                cert_path
                    .as_deref()
                    .ok_or_else(|| NorthwardError::ConfigurationError {
                        message: "X.509 provisioning requires a local certificate".into(),
                    })?,
                private_key_path
                    .as_deref()
                    .ok_or_else(|| NorthwardError::ConfigurationError {
                        message: "X.509 provisioning requires a local private key".into(),
                    })?,
            )),
            _ => None,
        };
        if identity.is_some_and(|(certificate, key)| {
            certificate.is_empty() || key.is_empty() || certificate.len() > 4096 || key.len() > 4096
        }) {
            return Err(NorthwardError::ConfigurationError {
                message: "invalid local X.509 material path".into(),
            });
        }
        let mut settings = self.communication.transport.clone();
        settings.tls = self.uses_tls();
        let ca_file = settings.ca_path.take().map(PathBuf::from);
        Ok(TransportInput {
            ca_file,
            host: self.host().into(),
            port: self.port(),
            settings,
            identity: if client_identity {
                identity.map(|(certificate, key)| IdentityFiles {
                    certificate: certificate.into(),
                    private_key: key.into(),
                })
            } else {
                None
            },
        })
    }

    /// Get the MQTT broker host from connection config
    pub fn host(&self) -> &str {
        match &self.connection {
            ConnectionConfig::None { host, .. }
            | ConnectionConfig::UsernamePassword { host, .. }
            | ConnectionConfig::Token { host, .. }
            | ConnectionConfig::X509Certificate { host, .. }
            | ConnectionConfig::Provision { host, .. } => host,
        }
    }

    /// Get the MQTT broker port from connection config
    pub fn port(&self) -> u16 {
        match &self.connection {
            ConnectionConfig::None { port, .. }
            | ConnectionConfig::UsernamePassword { port, .. }
            | ConnectionConfig::Token { port, .. } => *port,
            ConnectionConfig::Provision {
                port,
                provision_method,
                tls_port,
                ..
            } => match *provision_method {
                ProvisionMethod::AccessToken => *port,
                ProvisionMethod::MqttBasic => *port,
                ProvisionMethod::X509Certificate => *tls_port,
            },
            ConnectionConfig::X509Certificate { tls_port, .. } => *tls_port,
        }
    }

    /// Check if this configuration requires provision
    pub fn requires_provision(&self) -> bool {
        matches!(&self.connection, ConnectionConfig::Provision { .. })
    }

    /// Check if this configuration uses TLS
    pub fn uses_tls(&self) -> bool {
        self.communication.transport.tls
            || matches!(
                &self.connection,
                ConnectionConfig::X509Certificate { .. }
                    | ConnectionConfig::Provision {
                        provision_method: ProvisionMethod::X509Certificate,
                        ..
                    }
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as StdError;

    /// Stored legacy fields receive explicit new defaults and round-trip the actual native policy.
    #[test]
    fn communication_capacity_defaults_and_nondefault_wire_values_round_trip(
    ) -> Result<(), Box<dyn StdError>> {
        let legacy = serde_json::json!({"qos":2,"clean_session":false,"outbound_queue_capacity":3});
        let config: CommunicationConfig = serde_json::from_value(legacy)?;
        config.validate()?;
        let encoded = serde_json::to_value(&config)?;
        assert_eq!(encoded["reply_queue_capacity"], config.reply_queue_capacity);
        assert_eq!(
            encoded["publish_inflight_capacity"],
            config.publish_inflight_capacity
        );
        let configured: CommunicationConfig = serde_json::from_value(
            serde_json::json!({"qos":1,"outbound_queue_capacity":23,"reply_queue_capacity":4,"publish_inflight_capacity":7,"clean_session":true}),
        )?;
        configured.validate()?;
        let limits = PublishLimits::try_from(&configured)?;
        assert_eq!(limits.host_queue, 27);
        assert_eq!(limits.data_inflight, 7);
        assert_eq!(limits.reply_inflight, 4);
        assert_eq!(limits.native_inflight, 11);
        assert_eq!(
            serde_json::to_value(serde_json::from_value::<CommunicationConfig>(
                serde_json::to_value(&configured)?
            )?)?,
            serde_json::to_value(configured)?
        );
        Ok(())
    }

    /// Invalid capacities are rejected before Tokio/native constructors can panic or overflow.
    #[test]
    fn malformed_capacities_and_wire_settings_are_configuration_errors() {
        for config in [
            CommunicationConfig {
                max_incoming_packet_bytes: 0,
                ..CommunicationConfig::default()
            },
            CommunicationConfig {
                max_incoming_packet_bytes: 268_435_456,
                ..CommunicationConfig::default()
            },
            CommunicationConfig {
                outbound_queue_capacity: 0,
                ..CommunicationConfig::default()
            },
            CommunicationConfig {
                reply_queue_capacity: 0,
                ..CommunicationConfig::default()
            },
            CommunicationConfig {
                publish_inflight_capacity: 0,
                ..CommunicationConfig::default()
            },
            CommunicationConfig {
                outbound_queue_capacity: usize::MAX,
                ..CommunicationConfig::default()
            },
            CommunicationConfig {
                qos: 3,
                ..CommunicationConfig::default()
            },
            CommunicationConfig {
                max_payload_bytes: 255,
                ..CommunicationConfig::default()
            },
            CommunicationConfig {
                max_payload_bytes: 1024 * 1024 + 1,
                ..CommunicationConfig::default()
            },
            CommunicationConfig {
                keep_alive: 0,
                ..CommunicationConfig::default()
            },
        ] {
            assert!(matches!(
                config.validate(),
                Err(NorthwardError::ConfigurationError { .. })
            ));
        }
    }
}

#[cfg(test)]
mod transport_policy_tests {
    use crate::config::{
        CommunicationConfig, ConnectionConfig, ThingsBoardPluginConfig, TransportSettings,
    };
    use std::error::Error as StdError;

    #[test]
    fn legacy_transport_defaults_and_explicit_tls_policy_round_trip_and_reject_ambiguity(
    ) -> Result<(), Box<dyn StdError>> {
        let legacy: ThingsBoardPluginConfig = serde_json::from_value(
            serde_json::json!({"connection":{"mode":"token","host":"localhost","port":8883,"access_token":"token"},"communication":{}}),
        )?;
        legacy.validate()?;
        assert!(!legacy.uses_tls());
        assert!(legacy.communication.transport.ca_path.is_none());
        let mut configured = legacy.clone();
        configured.communication.transport = TransportSettings {
            tls: true,
            ca_path: Some("/local/ca.pem".into()),
            server_name: Some("mqtt.fixture".into()),
            max_material_bytes: 2048,
            max_certificates: 3,
            max_resolved_addresses: 2,
            tls_buffer_bytes: 32768,
        };
        configured.validate()?;
        let encoded = serde_json::to_value(&configured)?;
        let decoded: ThingsBoardPluginConfig = serde_json::from_value(encoded.clone())?;
        decoded.validate()?;
        assert_eq!(serde_json::to_value(decoded)?, encoded);
        for invalid in [
            serde_json::json!({"tls":false,"ca_path":"/local/ca.pem"}),
            serde_json::json!({"tls":true,"max_material_bytes":255}),
            serde_json::json!({"tls":true,"max_certificates":0}),
            serde_json::json!({"tls":true,"max_resolved_addresses":65}),
            serde_json::json!({"tls":true,"tls_buffer_bytes":16383}),
            serde_json::json!({"tls":true,"server_name":"bad name"}),
            serde_json::json!({"tls":true,"ca_path":""}),
        ] {
            let mut config = legacy.clone();
            config.communication.transport = serde_json::from_value(invalid)?;
            assert!(config.validate().is_err());
        }
        let local = ThingsBoardPluginConfig {
            connection: ConnectionConfig::X509Certificate {
                host: "127.0.0.1".into(),
                tls_port: 8883,
                client_id: None,
                cert_path: "/local/cert.pem".into(),
                private_key_path: "/local/key.pem".into(),
            },
            communication: CommunicationConfig::default(),
        };
        local.validate()?;
        assert!(local.uses_tls());
        assert!(local.transport_input(true)?.identity.is_some());
        assert!(local.transport_input(false)?.identity.is_none());
        let provision: ThingsBoardPluginConfig = serde_json::from_value(
            serde_json::json!({"connection":{"mode":"provision","host":"localhost","port":1883,"tls_port":8883,"timeout_ms":1000,"max_retries":1,"retry_delay_ms":0,"provision_device_key":"key","provision_device_secret":"secret","provision_method":"X509_CERTIFICATE"},"communication":{}}),
        )?;
        assert!(
            provision.validate().is_err(),
            "X509 never accepts a remotely returned private key in place of a local identity"
        );
        Ok(())
    }
}
