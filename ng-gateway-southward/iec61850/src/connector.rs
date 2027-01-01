//! No detached tasks during construction or TCP connect; the session owns init.
use crate::{
    association::{error, Link},
    config::{config_error, Transport},
    handle::{MmsCatalog, MmsHandle},
    model::MmsChannel,
    query,
    session::MmsSession,
    stream::Stream,
    tls::{Identity, Material, Prepared, Purpose},
};
use bytes::Bytes;
use ng_gateway_sdk::{
    capability::{Context as CapabilityContext, Definition, Reply},
    error::{DriverError, DriverResult},
    southward::{
        model::SouthwardInitContext,
        preparation::{Context, Resources},
        transport::{stream::MeteredStream, SouthwardTransportMeter},
        RuntimeChannel,
    },
    supervision::{
        protocol::{Connector, SessionContext},
        state::{FailureKind, FailurePhase},
    },
};
use rustls::Error as RustlsError;
use std::{
    io::Error as IoError,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::TcpStream, time};
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

/// Certificate/protocol rejection is fatal; transient socket loss retains normal backoff.
fn handshake_error(cause: IoError) -> DriverError {
    if cause
        .get_ref()
        .is_some_and(|detail| detail.is::<RustlsError>())
    {
        config_error(format!("MMS TLS handshake rejected: {cause}"))
    } else {
        error(cause)
    }
}

pub(crate) fn failure_kind(error: &DriverError) -> FailureKind {
    match error {
        DriverError::ShutdownIncomplete { .. } => FailureKind::ShutdownIncomplete,
        DriverError::ConfigurationError(_) | DriverError::ValidationError(_) => FailureKind::Fatal,
        _ => FailureKind::Retryable,
    }
}

/// Built-in IEC MMS polling connector.
pub struct MmsConnector {
    channel: Arc<MmsChannel>,
    handle: Arc<MmsHandle>,
    meter: Arc<dyn SouthwardTransportMeter>,
    /// Immutable client identity and trust material, independent of OPC UA PKI.
    tls: Option<Arc<Material>>,
}
#[async_trait::async_trait]
impl Connector for MmsConnector {
    type InitContext = SouthwardInitContext;
    fn preparation_bytes(channel: &dyn RuntimeChannel) -> DriverResult<usize> {
        let channel = channel
            .downcast_ref::<MmsChannel>()
            .ok_or_else(|| config_error("invalid MMS preparation channel"))?;
        match &channel.config.transport {
            Transport::Tcp { .. } => Ok(0),
            Transport::Tls { security, .. } => {
                security.validate()?;
                security.material_envelope_bytes(security.limits.max_material_bytes)
            }
        }
    }
    async fn prepare_configuration(context: Context) -> DriverResult<Option<Arc<dyn Resources>>> {
        context.check()?;
        let channel = context
            .channel
            .downcast_ref::<MmsChannel>()
            .ok_or_else(|| config_error("invalid MMS preparation channel"))?;
        match &channel.config.transport {
            Transport::Tcp { .. } => Ok(None),
            Transport::Tls { security, .. } => {
                let prepared =
                    Prepared::load(security, Arc::clone(&context.revocations), context.deadline)
                        .await?;
                context.check()?;
                Ok(Some(prepared))
            }
        }
    }

    type Handle = MmsHandle;
    type Session = MmsSession;
    fn driver_capabilities() -> &'static [Definition] {
        query::DEFINITIONS
    }
    async fn invoke_driver_capability(
        &self,
        capability_id: &str,
        payload: Bytes,
        context: CapabilityContext,
    ) -> DriverResult<Reply> {
        if capability_id == query::TLS_IDENTITY {
            if payload.as_ref() != b"null" {
                return Err(config_error("TLS identity capability requires null"));
            }
            return match &self.tls {
                Some(material) => {
                    let tls = material
                        .inspect(context.cancellation(), context.deadline())
                        .await?;
                    context.respond(&tls.identity()).map_err(Into::into)
                }
                None => context.respond(&Identity::Tcp).map_err(Into::into),
            };
        }
        Err(DriverError::CapabilityNotSupported {
            capability_id: capability_id.into(),
        })
    }
    async fn new(ctx: SouthwardInitContext) -> DriverResult<Self> {
        let channel = Arc::clone(&ctx.runtime_channel)
            .downcast_arc::<MmsChannel>()
            .map_err(|_| config_error("Invalid IEC 61850 channel runtime model"))?;
        if channel.id <= 0 {
            return Err(config_error("MMS channel id must be positive"));
        }
        channel.config.validate(channel.collection_type)?;
        let catalog = Arc::new(MmsCatalog::new(&ctx, &channel)?);
        let tls = match &channel.config.transport {
            Transport::Tcp { .. } => None,
            Transport::Tls { .. } => Some(Arc::new(Material::from_prepared(
                ctx.prepared
                    .ok_or_else(|| config_error("MMS TLS requires host-compiled resources"))?,
                &channel,
                ctx.revocations,
            )?)),
        };
        let handle = Arc::new(MmsHandle::new(
            Arc::clone(&channel),
            catalog,
            ctx.ingress,
            ctx.pending_ingress.clone(),
        ));
        Ok(Self {
            channel,
            handle,
            meter: ctx.transport_meter,
            tls,
        })
    }
    async fn connect(&self, ctx: SessionContext) -> DriverResult<MmsSession> {
        let generation = self.handle.ingress.generation().map_err(error)?;
        let duration = Duration::from_millis(self.channel.connection_policy.connect_timeout_ms);
        let deadline = Instant::now()
            .checked_add(duration)
            .ok_or_else(|| config_error("Connect deadline overflow"))?;
        let tls = match &self.tls {
            Some(material) => Some((material, material.prepare(&ctx.cancel, deadline).await?)),
            None => None,
        };
        let (host, port) = match &self.channel.config.transport {
            Transport::Tcp { host, port } | Transport::Tls { host, port, .. } => (host, port),
        };
        let address = SocketAddr::new(
            host.parse::<IpAddr>()
                .map_err(|_| config_error("TCP host must be an IP literal; DNS is unsupported"))?,
            *port,
        );
        let stream = tokio::select! {biased;_=ctx.cancel.cancelled()=>return Err(DriverError::ServiceUnavailable),_=time::sleep_until(deadline.into())=>return Err(DriverError::Timeout(duration)),result=TcpStream::connect(address)=>result.map_err(error)?};
        stream.set_nodelay(true).map_err(error)?;
        let metered = MeteredStream::new(stream, Arc::clone(&self.meter));
        let stream = handshake(metered, tls, Purpose::Installed, &ctx.cancel, deadline).await?;
        let link = Link::new(
            stream,
            &self.channel.config,
            generation.session_epoch.get(),
            self.channel.connection_policy.connect_timeout_ms,
        )?;
        Ok(MmsSession::new(
            Arc::clone(&self.handle),
            link,
            generation,
            deadline,
        ))
    }
    fn classify_error(&self, _: FailurePhase, error: &DriverError) -> FailureKind {
        failure_kind(error)
    }
    async fn shutdown(&self) -> DriverResult<()> {
        if let Some(material) = &self.tls {
            material.shutdown().await?;
        }
        Ok(())
    }
}

/// Share wire security while keeping isolated evidence read-only on the host.
pub(crate) async fn handshake(
    metered: MeteredStream<TcpStream>,
    tls: Option<(&Arc<Material>, Arc<Prepared>)>,
    purpose: Purpose,
    cancel: &CancellationToken,
    deadline: Instant,
) -> DriverResult<Stream> {
    let duration = deadline.saturating_duration_since(Instant::now());
    Ok(match tls {
        None => Stream::Tcp(metered),
        Some((material, tls)) => {
            let (configuration, authentication) = tls.attempt();
            let connector = TlsConnector::from(configuration);
            let io = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
                _ = time::sleep_until(deadline.into()) => return Err(DriverError::Timeout(duration)),
                result = connector.connect_with(tls.server_name.clone(), metered,
                    |connection| connection.set_buffer_limit(Some(128 * 1024))) =>
                    result.map_err(handshake_error)?,
            };
            authentication.require_selected()?;
            let chain = io
                .get_ref()
                .1
                .peer_certificates()
                .ok_or_else(|| config_error("TLS peer certificate is absent"))?;
            let security = tls.peer(chain, material.revocations(), purpose)?;
            security.check(cancel, deadline).await?;
            Stream::Tls {
                io: Box::new(io),
                security,
            }
        }
    })
}
