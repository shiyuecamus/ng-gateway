//! OPC UA supervision connector.
//!
//! Final-form integration:
//! - `OpcUaConnector`: implements SDK `Connector` and is constructed via `Connector::new(ctx)`.
//! - `connect()`: establishes an OPC UA session and returns an attempt-scoped `OpcUaSession`.

use super::{
    credential::{self, Policy},
    handle::OpcUaHandle,
    session::OpcUaSession,
    trust,
    types::{OpcUaChannel, OpcUaChannelConfig, SecurityMode},
};
use crate::commissioning::Station;
use base64::{display::Base64Display, engine::general_purpose};
use bytes::Bytes;
use chrono::Utc;
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    capability::{Context, Definition, Reply},
    error::{DriverError, DriverResult},
    installation::InstallationRoot,
    southward::{
        commissioning::{
            Context as CommissioningContext, Features, IsolatedTarget,
            Session as CommissioningSession,
        },
        model::SouthwardInitContext,
        opcua_client::{
            Authentication, ClientIdentity, CAPABILITY_PUBLIC_CERTIFICATE_BOOT,
            PUBLIC_CERTIFICATE_CAPABILITIES,
        },
        preparation::{Context as MaterialContext, Prepared, Resources},
        transport::{stream::MeteredStream, SouthwardTransportMeter},
        RuntimeChannel,
    },
    supervision::{
        protocol::{Connector as NgConnector, Session, SessionContext},
        state::{FailureKind, FailurePhase},
    },
};
use opcua_client::{
    transport::{
        admission::RequestRecv, Connector as UaConnector, SecureChannelState, StreamConnection,
        StreamConnector, StreamTransport, TransportConfiguration,
    },
    Client, ClientBuilder, ConnectionSource, Session as UaSession, SessionEventLoop,
};
use opcua_core::{
    comms::{
        frame_reader::FrameReader,
        tcp_codec::{FrameSizeLimit, TcpCodec},
        url::{hostname_port_from_url, EndpointUrl},
    },
    constants::DEFAULT_OPC_UA_SERVER_PORT,
};
use opcua_crypto::{
    rsa_key::RsaSignatureAlgorithm, CertificateStore, SecurityPolicy as UaSecurityPolicy,
};
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope, Decoded},
    DecodingOptions, EndpointDescription, Error as UaError, MessageSecurityMode, StatusCode,
};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs::{self, Permissions},
    path::{Path, PathBuf},
    str as std_str,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{self, ReadHalf, WriteHalf},
    net::{self, TcpStream},
    runtime::{Handle, RuntimeFlavor},
    sync::Semaphore,
    task,
    time::{self, timeout, Duration as TokioDuration},
};
use url::Url;

type MeteredReadHalf = ReadHalf<MeteredStream<TcpStream>>;
type MeteredWriteHalf = WriteHalf<MeteredStream<TcpStream>>;
pub(crate) static TRUST_PREPARATION: Semaphore = Semaphore::const_new(1);
const MAX_PUBLIC_CERTIFICATE_READS: usize = 4;

fn select_endpoint(
    endpoints: Decoded<Vec<EndpointDescription>>,
    desired_policy: UaSecurityPolicy,
    desired_mode: MessageSecurityMode,
    auth: Authentication,
    configured_url: &str,
    server_uri: Option<&str>,
) -> DriverResult<Decoded<EndpointDescription>> {
    let selected = endpoints.try_map(|endpoints| {
        endpoints.into_iter().filter(|endpoint| {
            server_uri.is_none_or(|uri|endpoint.server.application_uri.as_ref()==uri) && endpoint.security_mode == desired_mode
                && UaSecurityPolicy::from_uri(endpoint.security_policy_uri.as_ref()) == desired_policy
                && credential::offered(endpoint,auth)
                && (server_uri.is_none()||endpoint.endpoint_url.as_ref()==configured_url)
        }).reduce(|best, candidate| {
            if candidate.security_level > best.security_level
                || (candidate.security_level == best.security_level
                    && candidate.endpoint_url.as_ref() < best.endpoint_url.as_ref())
            { candidate } else { best }
        }).ok_or(StatusCode::BadTcpEndpointUrlInvalid)
    }).map_err(|status| DriverError::SessionError(format!(
        "No OPC UA endpoint matches policy {desired_policy:?}, mode {desired_mode:?} and identity for {configured_url}: {status}"
    )))?;
    let url = configured_endpoint_url(selected.endpoint_url.as_ref(), configured_url)?;
    Ok(selected.map(|mut selected| {
        tracing::info!(endpoint_url = %url, original_endpoint_url = %selected.endpoint_url,
            security_policy_uri = %selected.security_policy_uri, security_mode = ?selected.security_mode,
            security_level = selected.security_level, "OPC UA selected endpoint for connection");
        selected.endpoint_url = url.into();
        selected
    }))
}

/// Keep the server-advertised path and use the configured host and port for
/// both transport and application certificate hostname validation.
fn configured_endpoint_url(advertised_url: &str, configured_url: &str) -> DriverResult<String> {
    let cfg_uri = Url::parse(configured_url.trim()).map_err(|error| {
        DriverError::ConfigurationError(format!("Invalid configured OPC UA URL: {error}"))
    })?;
    if cfg_uri.scheme() != "opc.tcp" {
        return Err(DriverError::ConfigurationError(
            "OPC UA channel URL must use opc.tcp".into(),
        ));
    }
    let host = cfg_uri
        .host_str()
        .ok_or_else(|| DriverError::ConfigurationError("OPC UA channel URL has no host".into()))?;
    let mut ep_uri = Url::parse(advertised_url).map_err(|error| {
        DriverError::SessionError(format!("Server advertised an invalid OPC UA URL: {error}"))
    })?;
    if ep_uri.scheme() != "opc.tcp"
        || !ep_uri.username().is_empty()
        || ep_uri.password().is_some()
        || ep_uri.fragment().is_some()
        || ep_uri.query().is_some()
    {
        return Err(DriverError::SessionError(
            "Server advertised an endpoint with a non-OPC UA scheme".into(),
        ));
    }
    ep_uri.set_host(Some(host)).map_err(|error| {
        DriverError::ConfigurationError(format!("OPC UA URL host cannot be applied: {error}"))
    })?;
    ep_uri
        .set_port(Some(cfg_uri.port().unwrap_or(DEFAULT_OPC_UA_SERVER_PORT)))
        .map_err(|_| DriverError::ConfigurationError("OPC UA URL port cannot be applied".into()))?;
    Ok(ep_uri.to_string())
}

/// Read exact instance-bound material synchronously inside the admitted runtime poll.
pub(crate) fn read_public_identity(
    pki_dir: &Path,
    expected_sha256: Option<[u8; 32]>,
    budget: &ByteBudget,
) -> DriverResult<Decoded<ClientIdentity>> {
    let output_scope = DecodeScope::new(budget);
    let Some(expected) = expected_sha256 else {
        return Ok(output_scope.finish(ClientIdentity::None));
    };
    let certificate = CertificateStore::read_cert(
        &pki_dir.join("own/cert.der"),
        output_scope.child().map_err(certificate_read_error)?,
    )
    .map_err(certificate_read_error)?;
    let der = certificate.as_der();
    if Sha256::digest(der).as_slice() != expected.as_slice() {
        return Err(DriverError::InvalidStateError(
            "OPC UA client certificate changed outside the active instance".into(),
        ));
    }
    let der_base64 = output_scope
        .format(format_args!(
            "{}",
            Base64Display::new(der, &general_purpose::STANDARD,)
        ))
        .map_err(certificate_read_error)?;
    let mut digest_text = [0u8; 64];
    hex::encode_to_slice(expected, &mut digest_text)
        .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
    let digest_text = std_str::from_utf8(&digest_text)
        .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
    let sha256_hex = output_scope
        .format(format_args!("{digest_text}"))
        .map_err(certificate_read_error)?;
    Ok(output_scope.finish(ClientIdentity::Secure {
        der_base64,
        sha256_hex,
    }))
}

/// Preserve original allocation refusal separately from invalid certificate material.
fn certificate_read_error(error: UaError) -> DriverError {
    match error.status() {
        StatusCode::BadEncodingLimitsExceeded | StatusCode::BadOutOfMemory => {
            DriverError::ResourceExhausted {
                resource: "OPC UA public certificate work".into(),
            }
        }
        _ => DriverError::ConfigurationError(format!("OPC UA certificate cannot be read: {error}")),
    }
}

async fn make_metered_stream_connection(
    endpoint_url: EndpointUrl,
    decoding_options: DecodingOptions<'static>,
    frame_limit: FrameSizeLimit,
    budget: ByteBudget,
    meter: Arc<dyn SouthwardTransportMeter>,
    connect_timeout_ms: u64,
) -> Result<StreamConnection<MeteredReadHalf, MeteredWriteHalf>, UaError> {
    let connect_timeout_ms = connect_timeout_ms.max(1);
    let connect_timeout = TokioDuration::from_millis(connect_timeout_ms);

    let connect_fut = async {
        let (host, port) =
            hostname_port_from_url(endpoint_url.as_ref(), DEFAULT_OPC_UA_SERVER_PORT)
                .map_err(|e| UaError::new(e, "Failed to resolve URL to hostname and port"))?;

        let mut addrs = net::lookup_host(format!("{host}:{port}"))
            .await
            .map_err(|err| {
                UaError::new(
                    StatusCode::BadTcpEndpointUrlInvalid,
                    format!(
                        "Invalid address {}, cannot be parsed: {}",
                        endpoint_url, err
                    ),
                )
            })?;

        let addr = addrs.next().ok_or(UaError::new(
            StatusCode::BadTcpEndpointUrlInvalid,
            format!(
                "Invalid address {}, does not resolve to any socket",
                endpoint_url
            ),
        ))?;

        let socket = TcpStream::connect(addr).await.map_err(|err| {
            UaError::new(
                StatusCode::BadCommunicationError,
                format!("Could not connect to host {}, {}", addr, err),
            )
        })?;

        Ok::<TcpStream, UaError>(socket)
    };

    let socket = match timeout(connect_timeout, connect_fut).await {
        Ok(r) => r?,
        Err(_) => {
            return Err(UaError::new(
                StatusCode::BadTimeout,
                format!(
                    "TCP connect timeout after {}ms (endpoint_url={})",
                    connect_timeout_ms, endpoint_url
                ),
            ));
        }
    };

    let metered = MeteredStream::new(socket, meter);
    let (reader, writer) = io::split(metered);

    Ok(StreamConnection::new(
        FrameReader::new(reader, TcpCodec::new(decoding_options, frame_limit, budget)),
        writer,
        endpoint_url,
    ))
}

/// TCP connector for OPC-UA that wraps the underlying stream with `MeteredStream`.
///
/// This implements the async-opcua client transport `Connector` trait so it can be used
/// for both:
/// - discovery calls (`GetEndpoints`, etc.)
/// - the actual session/event-loop connection
#[derive(Debug, Clone)]
pub(super) struct MeteredTcpConnector {
    endpoint_url: EndpointUrl,
    transport_meter: Arc<dyn SouthwardTransportMeter>,
    connect_timeout_ms: u64,
}

impl MeteredTcpConnector {
    pub fn new(
        endpoint_url: EndpointUrl,
        transport_meter: Arc<dyn SouthwardTransportMeter>,
        connect_timeout_ms: u64,
    ) -> Self {
        Self {
            endpoint_url,
            transport_meter,
            connect_timeout_ms,
        }
    }
}

impl UaConnector for MeteredTcpConnector {
    type Transport = StreamTransport<MeteredReadHalf, MeteredWriteHalf>;

    async fn connect(
        &self,
        channel: Arc<SecureChannelState>,
        outgoing_recv: RequestRecv,
        config: TransportConfiguration,
    ) -> Result<Self::Transport, UaError> {
        let meter = Arc::clone(&self.transport_meter);
        let connect_timeout_ms = self.connect_timeout_ms;
        let inner = StreamConnector::new(
            move |endpoint_url: EndpointUrl,
                  decoding_options: DecodingOptions<'static>,
                  frame_limit: FrameSizeLimit,
                  budget: ByteBudget| {
                let meter = Arc::clone(&meter);
                async move {
                    make_metered_stream_connection(
                        endpoint_url,
                        decoding_options,
                        frame_limit,
                        budget,
                        meter,
                        connect_timeout_ms,
                    )
                    .await
                }
            },
            self.endpoint_url.clone(),
        );
        inner.connect(channel, outgoing_recv, config).await
    }

    fn default_endpoint(
        &self,
        budget: &ByteBudget,
    ) -> Result<Decoded<EndpointDescription>, UaError> {
        if !self.endpoint_url.is_admitted_by(budget) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        EndpointDescription::unsecured(self.endpoint_url.as_ref(), DecodeScope::new(budget))
    }
}

#[derive(Debug, Clone)]
struct MeteredTcpConnectionSource {
    transport_meter: Arc<dyn SouthwardTransportMeter>,
    connect_timeout_ms: u64,
}

impl ConnectionSource for MeteredTcpConnectionSource {
    type Builder = MeteredTcpConnector;

    fn get_connector(
        &self,
        endpoint: &SharedDecoded<EndpointDescription>,
    ) -> Result<Self::Builder, UaError> {
        Ok(MeteredTcpConnector::new(
            EndpointUrl::from(endpoint.clone()),
            Arc::clone(&self.transport_meter),
            self.connect_timeout_ms,
        ))
    }
}

/// OPC UA connector built from `SouthwardInitContext` (no I/O).
#[derive(Clone)]
pub struct OpcUaConnector {
    channel: Arc<OpcUaChannel>,
    handle: Arc<OpcUaHandle>,
    transport_meter: Arc<dyn SouthwardTransportMeter>,
    pki_dir: PathBuf,
    installation: InstallationRoot,
    identity_dir: PathBuf,
    _policy: Option<Prepared>,
    client_certificate_sha256: Option<[u8; 32]>,
    certificate_reads: Arc<Semaphore>,
    allocation_budget: ByteBudget,
}

impl OpcUaConnector {
    pub(crate) fn build_client(
        cfg: &OpcUaChannelConfig,
        pki_dir: &Path,
        budget: &ByteBudget,
    ) -> ClientBuilder {
        ClientBuilder::new(pki_dir, budget.clone())
            .application_name(&cfg.application_name)
            .application_uri(&cfg.application_uri)
            .trust_server_certs(false)
            .verify_server_certs(true)
            .create_sample_keypair(false)
            .session_retry_limit(0)
            .max_pending_service_requests(cfg.max_pending_service_requests)
            .max_pending_publish_requests(cfg.max_pending_publish_requests)
            .session_timeout(cfg.session_timeout)
            .max_failed_keep_alive_count(cfg.max_failed_keep_alive_count as u64)
            .keep_alive_interval(Duration::from_millis(cfg.keep_alive_interval as u64))
    }

    /// Use the stable client application key with the caller's own scoped trust directory.
    pub(crate) fn session_client(
        cfg: &OpcUaChannelConfig,
        trust: &Path,
        identity: &Path,
        budget: &ByteBudget,
        expected: Option<[u8; 32]>,
        timeout: Option<Duration>,
    ) -> DriverResult<Client> {
        let mut builder = Self::build_client(cfg, trust, budget);
        if let Some(limit) = timeout {
            builder = builder.request_timeout(limit);
        }
        if expected.is_some() {
            builder = builder
                .certificate_path(identity.join("own/cert.der"))
                .private_key_path(identity.join("private/private.pem"));
        }
        let client = builder.client().map_err(|_| {
            DriverError::ConfigurationError("cannot construct the OPC UA client".into())
        })?;
        if let Some(digest) = expected {
            let store = client.certificate_store().read();
            let cert = store.read_own_cert().map_err(|_| {
                DriverError::ConfigurationError("client application certificate unavailable".into())
            })?;
            if <[u8; 32]>::from(Sha256::digest(cert.as_der())) != digest {
                return Err(DriverError::ConfigurationError(
                    "local client certificate changed; review the new identity".into(),
                ));
            }
        }
        Ok(client)
    }

    pub(crate) fn materialize_client_certificate(
        cfg: &OpcUaChannelConfig,
        pki_dir: &Path,
        budget: &ByteBudget,
    ) -> DriverResult<Option<[u8; 32]>> {
        if matches!(cfg.security_mode, SecurityMode::None) {
            return Ok(None);
        }
        let client = Self::build_client(cfg, pki_dir, budget)
            .create_sample_keypair(cfg.client_certificate_sha256.is_none())
            .client()
            .map_err(|errors| {
                DriverError::ConfigurationError(format!(
                    "OPC UA client identity cannot be constructed: {}",
                    errors.join("; ")
                ))
            })?;
        let store = client.certificate_store().read();
        let cert = store.read_own_cert().map_err(|error| {
            DriverError::ConfigurationError(format!(
                "OPC UA client certificate is missing: {error}"
            ))
        })?;
        cert.validate_application_uri(&cfg.application_uri)
            .map_err(|error| {
                DriverError::ConfigurationError(format!(
                    "OPC UA client certificate ApplicationUri differs from channel: {error}"
                ))
            })?;
        let now = Utc::now();
        let not_before = cert.not_before().map_err(|error| {
            DriverError::ConfigurationError(format!(
                "OPC UA client certificate validity cannot be read: {error}"
            ))
        })?;
        let not_after = cert.not_after().map_err(|error| {
            DriverError::ConfigurationError(format!(
                "OPC UA client certificate validity cannot be read: {error}"
            ))
        })?;
        if now < not_before || now >= not_after {
            tracing::warn!(%not_before, %not_after, "OPC UA client identity is outside its validity period; renewal is required");
        }
        let key = store
            .read_own_private_key()
            .map_err(|error| match error.status() {
                StatusCode::BadEncodingLimitsExceeded | StatusCode::BadOutOfMemory => {
                    DriverError::ResourceExhausted {
                        resource: "OPC UA client private-key work".into(),
                    }
                }
                _ => DriverError::ConfigurationError(format!(
                    "OPC UA client private key cannot be read: {error}"
                )),
            })?;
        #[cfg(unix)]
        {
            for directory in [pki_dir.join("own"), pki_dir.join("private")] {
                fs::set_permissions(&directory, Permissions::from_mode(0o700)).map_err(
                    |error| {
                        DriverError::ConfigurationError(format!(
                            "OPC UA client PKI directory cannot be restricted: {error}"
                        ))
                    },
                )?;
            }
            fs::set_permissions(
                pki_dir.join("private/private.pem"),
                Permissions::from_mode(0o600),
            )
            .map_err(|error| {
                DriverError::ConfigurationError(format!(
                    "OPC UA client private key cannot be restricted: {error}"
                ))
            })?;
        }
        let cert_bits = cert.key_length().map_err(|error| {
            DriverError::ConfigurationError(format!("OPC UA client key length is invalid: {error}"))
        })?;
        let key_bits = key.bit_length();
        if cert_bits != key_bits || !(2048..=8192).contains(&key_bits) || key_bits % 8 != 0 {
            return Err(DriverError::ConfigurationError(
                "OPC UA client key length is outside the supported range".into(),
            ));
        }
        let proof_scope = DecodeScope::new(budget);
        let mut signature =
            proof_scope
                .vector::<u8>(key.size())
                .map_err(|_| DriverError::ResourceExhausted {
                    resource: "OPC UA client identity signature backing".into(),
                })?;
        signature.resize(key.size(), 0);
        let signed = key
            .sign(
                RsaSignatureAlgorithm::Pkcs1Sha256,
                b"ng-gateway-opcua-client-identity-proof-boot",
                &mut signature,
            )
            .map_err(|error| {
                DriverError::ConfigurationError(format!("OPC UA client key proof failed: {error}"))
            })?;
        let public_key = cert
            .public_key(DecodeScope::new(budget))
            .map_err(|error| match error.status() {
                StatusCode::BadEncodingLimitsExceeded | StatusCode::BadOutOfMemory => {
                    DriverError::ResourceExhausted {
                        resource: "OPC UA client public-key proof material".into(),
                    }
                }
                _ => DriverError::ConfigurationError(format!(
                    "OPC UA client public key is invalid: {error}"
                )),
            })?;
        let verified = signed == signature.len()
            && public_key.verify(
                RsaSignatureAlgorithm::Pkcs1Sha256,
                b"ng-gateway-opcua-client-identity-proof-boot",
                &signature,
            );
        if !verified {
            return Err(DriverError::ConfigurationError(
                "OPC UA client certificate and private key do not match".into(),
            ));
        }
        let on_disk =
            CertificateStore::read_cert(&pki_dir.join("own/cert.der"), DecodeScope::new(budget))
                .map_err(|error| {
                    DriverError::ConfigurationError(format!(
                        "OPC UA client certificate file cannot be read: {error}"
                    ))
                })?;
        if on_disk.as_der() != cert.as_der() {
            return Err(DriverError::ConfigurationError(
                "OPC UA client certificate file differs from its parsed identity".into(),
            ));
        }
        let digest = <[u8; 32]>::from(Sha256::digest(on_disk.as_der()));
        if cfg
            .client_certificate_sha256
            .is_some_and(|expected| <[u8; 32]>::from(expected) != digest)
        {
            return Err(DriverError::ConfigurationError(
                "local client certificate differs from the accepted identity".into(),
            ));
        }
        Ok(Some(digest))
    }

    async fn connect_once(
        &self,
        cfg: &OpcUaChannelConfig,
    ) -> DriverResult<(
        SharedDecoded<UaSession>,
        SessionEventLoop<MeteredTcpConnector>,
    )> {
        let client = {
            let _lane = TRUST_PREPARATION
                .acquire()
                .await
                .map_err(|_| DriverError::ServiceUnavailable)?;
            task::block_in_place(|| {
                Self::session_client(
                    cfg,
                    &self.pki_dir,
                    &self.identity_dir,
                    &self.allocation_budget,
                    self.client_certificate_sha256,
                    None,
                )
            })?
        };
        let url = cfg.url.trim();
        let connect_timeout_ms = self.channel.connection_policy.connect_timeout_ms.max(1);
        let discovery_connector = MeteredTcpConnector::new(
            EndpointUrl::new(url, DecodeScope::new(&self.allocation_budget)).map_err(|error| {
                DriverError::ConfigurationError(format!(
                    "OPC UA discovery endpoint admission failed: {error}"
                ))
            })?,
            Arc::clone(&self.transport_meter),
            connect_timeout_ms,
        );
        let endpoints = client
            .get_endpoints(discovery_connector, &[], &[])
            .await
            .map_err(|err| {
                DriverError::SessionError(format!("OPC UA get endpoints error from {url}: {err}"))
            })?;

        let desired_policy = UaSecurityPolicy::from(cfg.security_policy);
        let desired_mode: MessageSecurityMode = cfg.security_mode.into();
        let selected = select_endpoint(
            endpoints,
            desired_policy,
            desired_mode,
            cfg.auth,
            url,
            cfg.server_uri.as_deref(),
        )?;

        let identity = {
            let _lane = TRUST_PREPARATION
                .acquire()
                .await
                .map_err(|_| DriverError::ServiceUnavailable)?;
            task::block_in_place(|| {
                credential::load(&self.installation, cfg, &self.allocation_budget)
            })?
        };
        let connection_source = MeteredTcpConnectionSource {
            transport_meter: Arc::clone(&self.transport_meter),
            connect_timeout_ms,
        };
        let (session, ev) = client
            .session_builder()
            .with_connector(connection_source)
            .connect_to_endpoint_directly(selected)
            .map_err(|e| DriverError::SessionError(format!("OPC UA connect-direct error: {e}")))?
            .user_identity_token(identity)
            .build(client.certificate_store().clone())
            .map_err(|e| DriverError::SessionError(format!("OPC UA build session error: {e}")))?;

        Ok((session, ev))
    }
}

#[async_trait::async_trait]
impl NgConnector for OpcUaConnector {
    type InitContext = SouthwardInitContext;
    type Handle = OpcUaHandle;
    type Session = OpcUaSession;

    async fn new(ctx: Self::InitContext) -> Result<Self, <Self::Session as Session>::Error>
    where
        Self: Sized,
    {
        let channel = Arc::clone(&ctx.runtime_channel)
            .downcast_arc::<OpcUaChannel>()
            .map_err(|_| DriverError::ConfigurationError("Invalid OpcUaChannel".to_string()))?;
        if Policy::required(&channel.config)
            && ctx
                .prepared
                .as_ref()
                .is_none_or(|material| !material.resources().accepts(channel.as_ref()))
        {
            return Err(DriverError::ConfigurationError(
                "OPC UA identity material has not been verified for this channel".into(),
            ));
        }
        let trust_permit = TRUST_PREPARATION.acquire().await.map_err(|error| {
            DriverError::ExecutionError(format!("OPC UA trust preparation unavailable: {error}"))
        })?;
        let runtime = Handle::try_current().map_err(|error| {
            DriverError::ExecutionError(format!(
                "OPC UA trust preparation requires the driver runtime: {error}"
            ))
        })?;
        if !matches!(runtime.runtime_flavor(), RuntimeFlavor::MultiThread) {
            return Err(DriverError::ExecutionError(
                "OPC UA trust preparation requires a multithreaded driver runtime".into(),
            ));
        }
        let allocation_budget =
            native_budget(&ctx.pending_ingress).map_err(|_| DriverError::DataAdmission)?;
        let (pki_dir, identity_dir, client_certificate_sha256) = task::block_in_place(|| {
            let pki_dir = trust::prepare(
                &ctx.installation_root,
                channel.id,
                &channel.config,
                DecodeScope::new(&allocation_budget),
            )?;
            let identity = if channel.config.security_mode == SecurityMode::None {
                pki_dir.clone()
            } else {
                trust::application(&ctx.installation_root, &channel.config)?
            };
            let digest = Self::materialize_client_certificate(
                &channel.config,
                &identity,
                &allocation_budget,
            )?;
            Ok::<_, DriverError>((pki_dir, identity, digest))
        })?;
        drop(trust_permit);
        let handle = Arc::new(OpcUaHandle::new(
            Arc::clone(&channel),
            Arc::clone(&ctx.ingress),
            &ctx,
            allocation_budget.clone(),
        )?);
        Ok(Self {
            channel,
            handle,
            transport_meter: ctx.transport_meter,
            pki_dir,
            identity_dir,
            installation: ctx.installation_root,
            _policy: ctx.prepared,
            client_certificate_sha256,
            certificate_reads: Arc::new(Semaphore::new(MAX_PUBLIC_CERTIFICATE_READS)),
            allocation_budget,
        })
    }

    fn preparation_bytes(channel: &dyn RuntimeChannel) -> DriverResult<usize> {
        let config = &channel
            .downcast_ref::<OpcUaChannel>()
            .ok_or_else(|| DriverError::ConfigurationError("missing OPC UA channel".into()))?
            .config;
        Ok(if Policy::required(config) {
            credential::MATERIAL_BYTES
        } else {
            0
        })
    }
    async fn prepare_configuration(
        context: MaterialContext,
    ) -> DriverResult<Option<Arc<dyn Resources>>> {
        Policy::compile(context).await
    }

    fn commissioning_features() -> Features {
        Features::OBSERVE
            .with(Features::CONNECT)
            .with(Features::SERVICES)
            .with(Features::DIRECTORY)
            .with(Features::METHODS)
    }

    fn prepare_isolated(
        target: IsolatedTarget,
        _: &CommissioningContext,
    ) -> DriverResult<Arc<dyn CommissioningSession>> {
        Station::prepare(target)
    }

    fn driver_capabilities() -> &'static [Definition] {
        PUBLIC_CERTIFICATE_CAPABILITIES
    }

    async fn invoke_driver_capability(
        &self,
        capability_id: &str,
        request: Bytes,
        context: Context,
    ) -> DriverResult<Reply> {
        context.check()?;
        if capability_id != CAPABILITY_PUBLIC_CERTIFICATE_BOOT {
            return Err(DriverError::CapabilityNotSupported {
                capability_id: capability_id.to_owned(),
            });
        }
        if serde_json::from_slice::<()>(&request).is_err() {
            return Err(DriverError::ConfigurationError(
                "OPC UA client certificate capability expects a null request".into(),
            ));
        }
        let read_permit = Arc::clone(&self.certificate_reads)
            .try_acquire_owned()
            .map_err(|_| DriverError::ResourceExhausted {
                resource: "OPC UA client certificate reads".into(),
            })?;
        let runtime = Handle::try_current().map_err(|_| DriverError::ServiceUnavailable)?;
        if runtime.runtime_flavor() != RuntimeFlavor::MultiThread {
            return Err(DriverError::ExecutionError(
                "certificate work requires the multithreaded plugin runtime".into(),
            ));
        }
        let allocation = native_budget(context.allocation_budget()).map_err(|_| {
            DriverError::ResourceExhausted {
                resource: "OPC UA public certificate work".into(),
            }
        })?;
        let identity = context
            .observe(async {
                // No detached File::open/read worker can outlive this poll and its read permit.
                task::block_in_place(|| {
                    read_public_identity(
                        &self.identity_dir,
                        self.client_certificate_sha256,
                        &allocation,
                    )
                })
            })
            .await?;
        let response = context.respond(identity.as_ref())?;
        drop(read_permit);
        Ok(response)
    }

    async fn connect(
        &self,
        ctx: SessionContext,
    ) -> Result<Self::Session, <Self::Session as Session>::Error> {
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(
                self.channel.connection_policy.connect_timeout_ms.max(1),
            ))
            .ok_or_else(|| {
                DriverError::ConfigurationError(
                    "OPC UA connect timeout exceeds the monotonic clock range".into(),
                )
            })?;
        let fut = self.connect_once(&self.channel.config);
        let (session, ev) = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                return Err(DriverError::ServiceUnavailable);
            }
            _ = time::sleep_until(deadline.into()) => {
                return Err(DriverError::SessionError("OPC UA discovery deadline expired".into()));
            }
            res = fut => res?,
        };
        Ok(OpcUaSession::new(
            Arc::clone(&self.handle),
            session,
            ev,
            deadline,
        ))
    }

    fn classify_error(
        &self,
        _: FailurePhase,
        _: &<Self::Session as Session>::Error,
    ) -> FailureKind {
        FailureKind::Retryable
    }
}

#[cfg(test)]
mod endpoint_tests {
    use super::{configured_endpoint_url, read_public_identity, OpcUaConnector};
    use crate::{
        connector::ClientIdentity,
        types::{OpcUaChannelConfig, SecurityMode, SecurityPolicy},
    };
    use base64::{engine::general_purpose, Engine as _};
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::southward::opcua_client::Authentication;
    use opcua_client::{services::subscriptions::PublishLimits, transport::admission::RequestSend};
    use opcua_types::{admission::DecodeScope, ContextOwned, EndpointDescription};
    use std::{error::Error as StdError, fs, sync::Arc};

    #[test]
    fn channel_request_lanes_reach_the_native_client_configuration() -> Result<(), Box<dyn StdError>>
    {
        let config: OpcUaChannelConfig = serde_json::from_value(serde_json::json!({
            "applicationName":"Publish admission", "applicationUri":"urn:ng:publish-admission",
            "url":"opc.tcp://127.0.0.1:4840/", "auth":{"kind":"anonymous"},
            "securityPolicy":0, "securityMode":1, "maxPendingPublishRequests":2, "maxPendingServiceRequests":8
        }))?;
        config.validate()?;
        let directory = tempfile::tempdir()?;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let builder = OpcUaConnector::build_client(&config, directory.path(), &budget);
        assert_eq!(
            serde_json::to_value(builder.config())?["max_pending_service_requests"],
            8
        );
        assert_eq!(
            serde_json::to_value(builder.config())?["max_pending_publish_requests"],
            2
        );
        let client = builder.client().map_err(|errors| errors.join("; "))?;
        for _ in 0..3 {
            let endpoint = DecodeScope::new(&budget)
                .finish(EndpointDescription::from("opc.tcp://127.0.0.1:4840/"));
            let channel = client
                .session_builder()
                .connect_to_endpoint_directly(endpoint)?
                .build_channel(Arc::clone(client.certificate_store()))?;
            assert!(ByteBudget::is_same_domain(
                channel.encoding_context().read().allocation_budget(),
                &budget
            ));
        }
        Ok(())
    }

    #[test]
    fn configured_host_and_port_are_used_for_certificate_validation() {
        let advertised = "opc.tcp://device.local:4840/server";
        let configured = "opc.tcp://10.15.4.8:5000/server";
        let selected = configured_endpoint_url(advertised, configured);
        assert_eq!(
            selected.ok().as_deref(),
            Some("opc.tcp://10.15.4.8:5000/server")
        );
    }

    #[test]
    fn configured_ipv6_host_is_kept_as_a_single_url_host() {
        let selected = configured_endpoint_url(
            "opc.tcp://device.local:4840/server",
            "opc.tcp://[2001:db8::8]:5000/server",
        );
        assert_eq!(
            selected.ok().as_deref(),
            Some("opc.tcp://[2001:db8::8]:5000/server")
        );
    }

    #[test]
    fn invalid_configured_address_does_not_fall_back_to_advertised_host() {
        let advertised = "opc.tcp://device.local:4840/server";
        assert!(configured_endpoint_url(advertised, "bad-url").is_err());
        assert!(configured_endpoint_url(advertised, "http://device.local").is_err());
        assert!(configured_endpoint_url("http://device.local", advertised).is_err());
    }

    #[test]
    fn secure_client_identity_exists_before_connect_and_never_rotates_silently(
    ) -> Result<(), Box<dyn StdError>> {
        let dir = tempfile::tempdir()?;
        let mut config = OpcUaChannelConfig {
            application_name: "Gateway channel 7".into(),
            application_uri: "urn:ng:opcua-client:channel-7".into(),
            url: "opc.tcp://127.0.0.1:4840".into(),
            server_uri: None,
            client_certificate_sha256: None,
            auth: Authentication::Anonymous,
            security_policy: SecurityPolicy::Basic256Sha256,
            security_mode: SecurityMode::SignAndEncrypt,
            trusted_server_certs: Vec::new(),
            session_timeout: 30_000,
            keep_alive_interval: 30_000,
            max_failed_keep_alive_count: 3,
            subscribe_batch_size: 10,
            sampling_interval_ms: 500,
            publishing_interval_ms: 500,
            monitored_queue_size: 1,
            discard_oldest: true,
            max_concurrent_reads: 4,
            max_pending_service_requests: RequestSend::DEFAULT_SERVICE_LIMIT,
            max_pending_publish_requests: PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
            max_timeouts: 3,
        };
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let first = OpcUaConnector::materialize_client_certificate(&config, dir.path(), &budget)?
            .ok_or("secure channel did not materialize its certificate")?;
        assert!(dir.path().join("own/cert.der").is_file());
        let exported = read_public_identity(dir.path(), Some(first), &budget)?;
        let ClientIdentity::Secure {
            der_base64,
            sha256_hex,
        } = exported.as_ref()
        else {
            return Err("secure channel exported no certificate".into());
        };
        assert_eq!(sha256_hex, &hex::encode(first));
        assert_eq!(
            general_purpose::STANDARD.decode(der_base64)?,
            fs::read(dir.path().join("own/cert.der"))?
        );
        assert_eq!(
            OpcUaConnector::materialize_client_certificate(&config, dir.path(), &budget)?,
            Some(first)
        );
        let original_uri = config.application_uri.clone();
        config.application_uri = "urn:ng:opcua-client:changed".into();
        assert!(
            OpcUaConnector::materialize_client_certificate(&config, dir.path(), &budget).is_err()
        );
        config.application_uri = original_uri;

        let another = tempfile::tempdir()?;
        OpcUaConnector::materialize_client_certificate(&config, another.path(), &budget)?;
        fs::copy(
            another.path().join("private/private.pem"),
            dir.path().join("private/private.pem"),
        )?;
        assert!(
            OpcUaConnector::materialize_client_certificate(&config, dir.path(), &budget).is_err()
        );

        let no_cert = tempfile::tempdir()?;
        config.security_policy = SecurityPolicy::None;
        config.security_mode = SecurityMode::None;
        assert!(
            OpcUaConnector::materialize_client_certificate(&config, no_cert.path(), &budget)?
                .is_none()
        );
        assert!(!no_cert.path().join("own/cert.der").exists());
        assert!(matches!(
            read_public_identity(no_cert.path(), None, &budget)?.as_ref(),
            ClientIdentity::None
        ));
        fs::write(
            dir.path().join("own/cert.der"),
            b"replaced outside the owner",
        )?;
        assert!(read_public_identity(dir.path(), Some(first), &budget).is_err());
        Ok(())
    }
}
