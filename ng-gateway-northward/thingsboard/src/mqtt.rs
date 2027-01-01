use super::{
    config::{PublishLimits, ThingsBoardPluginConfig},
    identity::ActiveIdentity,
    protocol_store::live::checkpoint_error,
    provision::ProvisionCredentials,
    tls_transport::{PreparedTransport, TransportPurpose},
};
use crate::config::ConnectionConfig;
use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
use ng_gateway_sdk::error::{NorthwardError, NorthwardResult};
use rumqttc::{AckMode, AsyncClient, ConnectionError, EventLoop, MqttOptions, SessionStore};
use sha2::{Digest, Sha256};
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    sync::Arc,
};

pub(super) const MAX_READY_PUBLISHES: usize = 8;

/// Create MQTT client with credentials
///
/// This function encapsulates MQTT connection logic, including:
/// - Client creation with various authentication methods
/// - TLS configuration for X509 certificates
/// - Client ID generation
///
/// # Arguments
/// * `config` - ThingsBoard plugin configuration
/// * `credentials` - Provision credentials (token, username/password, X509, etc.)
///
/// # Returns
/// * `Ok((AsyncClient, EventLoop))` - Client and event loop ready for use
/// * `Err(...)` - Configuration or connection error
pub(super) fn connect_mqtt_client(
    config: &Arc<ThingsBoardPluginConfig>,
    credentials: &ProvisionCredentials,
    identity: &ActiveIdentity,
    transport: &Arc<PreparedTransport>,
) -> NorthwardResult<(AsyncClient, EventLoop)> {
    config.validate()?;
    if let ConnectionConfig::Provision {
        provision_method, ..
    } = &config.connection
    {
        credentials.validate_for(provision_method)?;
    }
    // Build MQTT options
    let mut client_id = String::new();
    client_id
        .try_reserve_exact(identity.as_ref().len())
        .map_err(|_| NorthwardError::MemoryAdmission {
            kind: StdErrorKind::OutOfMemory,
        })?;
    client_id.push_str(identity.as_ref());
    let mut mqtt_options = MqttOptions::new(client_id, (config.host(), config.port()));
    let mut digest = Sha256::new();
    serde_json::to_writer(ScopeDigest(&mut digest), &config.connection).map_err(|_| {
        NorthwardError::ConfigurationError {
            message: "MQTT connection scope encoding failed".into(),
        }
    })?;
    digest.update([0]);
    serde_json::to_writer(ScopeDigest(&mut digest), credentials).map_err(|_| {
        NorthwardError::ConfigurationError {
            message: "MQTT credential scope encoding failed".into(),
        }
    })?;
    serde_json::to_writer(ScopeDigest(&mut digest), &config.communication.transport).map_err(
        |_| NorthwardError::ConfigurationError {
            message: "MQTT transport scope encoding failed".into(),
        },
    )?;
    digest.update(transport.fingerprint);
    mqtt_options.set_session_store_scope(STANDARD_NO_PAD.encode(digest.finalize()));
    let protocol = Arc::clone(&identity.protocol);
    let native_store: Arc<dyn SessionStore> = protocol;
    mqtt_options.set_session_store_arc(native_store);

    transport
        .authenticate(&mut mqtt_options, credentials)
        .map_err(checkpoint_error)?;
    transport.apply(&mut mqtt_options, TransportPurpose::Normal);

    // Set MQTT options from communication config
    mqtt_options.set_keep_alive(config.communication.keep_alive);
    mqtt_options.set_clean_session(config.communication.clean_session);
    mqtt_options.set_ack_mode(AckMode::Manual);

    config.communication.validate()?;
    let limits = PublishLimits::try_from(&config.communication)?;
    mqtt_options
        .try_set_inflight(limits.native_inflight)
        .map_err(|error| NorthwardError::ConfigurationError {
            message: error.to_string(),
        })?;
    // A persistent checkpoint conservatively marks accepted publishes for replay before a feed can write.
    mqtt_options
        .set_max_request_batch(usize::from(limits.native_inflight).min(MAX_READY_PUBLISHES));
    // Incoming uses Remaining Length; outgoing checks the full serialized packet.
    // Two topic-length bytes, optional packet id and the complete fixed header fit this bound.
    let outgoing_packet_bytes = config.communication.outgoing_packet_bytes()?;
    mqtt_options.set_max_packet_size(
        config.communication.max_incoming_packet_bytes,
        outgoing_packet_bytes,
    );
    // Native queued plus in-flight notices never exceed the explicit two-lane window.
    let capacity = usize::from(limits.native_inflight);
    AsyncClient::builder(mqtt_options)
        .capacity(capacity)
        .try_build()
        .map_err(|error| NorthwardError::ConfigurationError {
            message: error.to_string(),
        })
}

/// Hash borrowed configuration without constructing or logging a credentials JSON tree.
pub(crate) struct ScopeDigest<'a>(pub(crate) &'a mut Sha256);
impl Write for ScopeDigest<'_> {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

pub(crate) fn poll_error(error: ConnectionError) -> NorthwardError {
    if matches!(&error, ConnectionError::SessionRestore(_)) {
        return NorthwardError::ConfigurationError {message:"persistent MQTT checkpoint is incompatible with current native options; explicit clean-session reset required".into()};
    }
    if let ConnectionError::SessionStore(source) = &error {
        if let Some(source) = source.downcast_ref::<IoError>() {
            match source.kind() {
                StdErrorKind::OutOfMemory => {
                    return NorthwardError::MemoryAdmission {
                        kind: source.kind(),
                    }
                }
                StdErrorKind::PermissionDenied | StdErrorKind::InvalidData => {
                    return NorthwardError::ConfigurationError {
                        message: source.to_string(),
                    }
                }
                _ => {}
            }
        }
    }
    NorthwardError::MqttError {
        reason: error.to_string(),
    }
}
