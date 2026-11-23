//! DNP3 supervision connector.
//!
//! Final-form integration:
//! - `Dnp3Connector`: implements SDK `Connector` and is constructed via `Connector::new(ctx)`.
//! - `connect()`: establishes master channel + association and returns an attempt `Dnp3Session`.

use super::{
    handle::Dnp3Handle,
    handler::Dnp3SoeHandler,
    session::Dnp3Session,
    tls::PreparedTls,
    types::{Dnp3Channel, Dnp3Connection},
};
use dnp3::{
    app::{ConnectStrategy, Listener, MaybeAsync},
    link::{EndpointAddress, LinkErrorMode, LinkReadMode},
    master::{
        control::OwnedMaster, AssociationConfig, AssociationHandle, AssociationHandler,
        AssociationInformation, EventClasses, MasterBuilder, MasterChannelConfig, UdpMasterBuilder,
    },
    serial::{PortState, SerialSettings},
    tcp::{ClientState, ConnectOptions, EndpointList},
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::SouthwardInitContext,
        preparation::{self, Prepared, Resources},
        transport::SouthwardTransportMeter,
        RuntimeChannel,
    },
    supervision::{
        protocol::{Connector, Session, SessionContext},
        state::{FailureKind, FailurePhase},
    },
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

struct NoOpAssociationHandler;
impl AssociationHandler for NoOpAssociationHandler {}

#[derive(Debug)]
struct PhysicalMeter(Arc<dyn SouthwardTransportMeter>);
impl dnp3::physical::PhysicalObserver for PhysicalMeter {
    fn received(&self, bytes: usize) {
        self.0.add_bytes_in(bytes as u64);
    }
    fn transmitted(&self, bytes: usize) {
        self.0.add_bytes_out(bytes as u64);
    }
}

struct NoOpAssociationInformation;
impl AssociationInformation for NoOpAssociationInformation {}

struct NoopStateListener;
impl Listener<ClientState> for NoopStateListener {
    fn update(&mut self, _: ClientState) -> MaybeAsync<()> {
        MaybeAsync::ready(())
    }
}

struct NoopPortListener;
impl Listener<PortState> for NoopPortListener {
    fn update(&mut self, _: PortState) -> MaybeAsync<()> {
        MaybeAsync::ready(())
    }
}

/// DNP3 connector built from `SouthwardInitContext` (no I/O).
#[derive(Clone)]
pub struct Dnp3Connector {
    channel: Arc<Dnp3Channel>,
    handle: Arc<Dnp3Handle>,
    staging: ng_gateway_runtime::admission::ByteBudget,
    meter: Arc<dyn SouthwardTransportMeter>,
    tls: Option<Arc<Prepared>>,
}

impl Dnp3Connector {
    fn connect_once(&self, ctx: &SessionContext) -> DriverResult<(AssociationHandle, OwnedMaster)> {
        if ctx.cancel.is_cancelled() {
            return Err(DriverError::ServiceUnavailable);
        }
        let cfg = &self.channel.config;

        let master_addr = EndpointAddress::try_new(cfg.local_addr).map_err(|e| {
            DriverError::ConfigurationError(format!(
                "Invalid local (master) address {}: {}",
                cfg.local_addr, e
            ))
        })?;
        let remote_addr = EndpointAddress::try_new(cfg.remote_addr).map_err(|e| {
            DriverError::ConfigurationError(format!(
                "Invalid remote (outstation) address {}: {}",
                cfg.remote_addr, e
            ))
        })?;

        let association_config = AssociationConfig {
            response_timeout: dnp3::app::Timeout::from_millis(cfg.response_timeout_ms)
                .map_err(|error| DriverError::ConfigurationError(error.to_string()))?,
            max_read_fragments: cfg.max_read_fragments,
            max_read_bytes: cfg.max_read_bytes,
            enable_unsol_classes: EventClasses::all(),
            disable_unsol_classes: EventClasses::none(),
            ..AssociationConfig::default()
        };

        let read_handler = Box::new(Dnp3SoeHandler::new(
            Arc::clone(&self.handle.points),
            Arc::clone(&self.handle.ingress),
            self.handle
                .ingress
                .generation()
                .map_err(|error| DriverError::ExecutionError(error.to_string()))?,
            self.staging.clone(),
            cfg.max_fragment_objects,
            cfg.max_fragment_bytes,
        ));

        let master_config = MasterChannelConfig {
            physical_observer: Some(Arc::new(PhysicalMeter(Arc::clone(&self.meter)))),
            ..MasterChannelConfig::new(master_addr)
        };

        let (association, channel, task) = match &cfg.connection {
            Dnp3Connection::Tcp { host, port } | Dnp3Connection::Tls { host, port, .. } => {
                let policy = &self.channel.connection_policy;
                let strategy = ConnectStrategy::new(
                    Duration::from_millis(policy.backoff.initial_interval_ms.max(1)),
                    Duration::from_millis(
                        policy
                            .backoff
                            .max_interval_ms
                            .max(policy.backoff.initial_interval_ms),
                    ),
                    Duration::from_millis(policy.backoff.initial_interval_ms.max(1)),
                );
                let encrypted = matches!(cfg.connection, Dnp3Connection::Tls { .. });
                let transport = if encrypted { "TLS" } else { "TCP" };
                let (mut builder, channel) = MasterBuilder::new(master_config);
                builder.enable();
                let association = builder
                    .add_association(
                        remote_addr,
                        association_config,
                        read_handler,
                        Box::new(NoOpAssociationHandler),
                        Box::new(NoOpAssociationInformation),
                    )
                    .map_err(|error| {
                        DriverError::SessionError(format!(
                            "Failed to configure {transport} association: {error}"
                        ))
                    })?
                    .into_handle();
                let task = if encrypted {
                    let material = self.tls.as_ref().ok_or_else(|| {
                        DriverError::ConfigurationError(
                            "prepared DNP3 TLS material is absent".into(),
                        )
                    })?;
                    let compiled = material
                        .resources()
                        .downcast_ref::<PreparedTls>()
                        .ok_or_else(|| {
                            DriverError::ConfigurationError("invalid DNP3 TLS material".into())
                        })?;
                    let endpoint = match host.parse::<IpAddr>() {
                        Ok(ip) => SocketAddr::new(ip, *port).to_string(),
                        Err(_) => format!("{host}:{port}"),
                    };
                    let mut options = ConnectOptions::default();
                    options.set_connect_timeout(Duration::from_millis(policy.connect_timeout_ms));
                    let owner = Arc::clone(material);
                    builder.into_tls(
                        LinkErrorMode::Close,
                        EndpointList::single(endpoint)
                            .into_connect_handler_with_options(strategy, options),
                        Box::new(NoopStateListener),
                        compiled.for_attempt(owner),
                    )
                } else {
                    builder.into_tcp(
                        LinkErrorMode::Close,
                        EndpointList::single(format!("{host}:{port}"))
                            .into_connect_handler(strategy),
                        Box::new(NoopStateListener),
                    )
                };
                (association, channel, task)
            }
            Dnp3Connection::Udp {
                host,
                port,
                local_port,
            } => {
                let local_endpoint =
                    SocketAddr::new(IpAddr::from([0, 0, 0, 0]), local_port.unwrap_or(0));
                let remote_endpoint: SocketAddr =
                    format!("{host}:{port}").parse().map_err(|error| {
                        DriverError::ConfigurationError(format!(
                            "Invalid UDP endpoint {host}:{port}: {error}"
                        ))
                    })?;
                let (mut builder, channel) = UdpMasterBuilder::new(master_config);
                builder.enable();
                let association = builder
                    .add_association(
                        remote_addr,
                        remote_endpoint,
                        association_config,
                        read_handler,
                        Box::new(NoOpAssociationHandler),
                        Box::new(NoOpAssociationInformation),
                    )
                    .map_err(|error| {
                        DriverError::SessionError(format!(
                            "Failed to configure UDP association: {error}"
                        ))
                    })?
                    .into_handle();
                let task = builder.into_udp(local_endpoint, LinkReadMode::Datagram);
                (association, channel, task)
            }
            Dnp3Connection::Serial {
                path,
                baud_rate,
                data_bits,
                stop_bits,
                parity,
            } => {
                let settings = SerialSettings {
                    baud_rate: *baud_rate,
                    data_bits: (*data_bits).into(),
                    stop_bits: (*stop_bits).into(),
                    parity: (*parity).into(),
                    flow_control: dnp3::serial::FlowControl::None,
                };
                let (mut builder, channel) = MasterBuilder::new(master_config);
                builder.enable();
                let association = builder
                    .add_association(
                        remote_addr,
                        association_config,
                        read_handler,
                        Box::new(NoOpAssociationHandler),
                        Box::new(NoOpAssociationInformation),
                    )
                    .map_err(|error| {
                        DriverError::SessionError(format!(
                            "Failed to configure serial association: {error}"
                        ))
                    })?
                    .into_handle();
                let task = builder.into_serial(path, settings, Box::new(NoopPortListener));
                (association, channel, task)
            }
        };
        let span = tracing::info_span!("dnp3-master", remote = cfg.remote_addr);
        Ok((association, OwnedMaster::spawn_task(channel, task, span)))
    }
}

#[async_trait::async_trait]
impl Connector for Dnp3Connector {
    type InitContext = SouthwardInitContext;
    type Handle = Dnp3Handle;
    type Session = Dnp3Session;

    fn preparation_bytes(channel: &dyn RuntimeChannel) -> DriverResult<usize> {
        let channel = channel
            .downcast_ref::<Dnp3Channel>()
            .ok_or_else(|| DriverError::ConfigurationError("Invalid Dnp3Channel".into()))?;
        channel.config.validate()?;
        Ok(
            if matches!(channel.config.connection, Dnp3Connection::Tls { .. }) {
                PreparedTls::preparation_bytes()
            } else {
                0
            },
        )
    }

    async fn prepare_configuration(
        context: preparation::Context,
    ) -> DriverResult<Option<Arc<dyn Resources>>> {
        context.check()?;
        if Self::preparation_bytes(context.channel.as_ref())? == 0 {
            return Ok(None);
        }
        PreparedTls::load(context).await.map(Some)
    }

    async fn new(mut ctx: Self::InitContext) -> Result<Self, <Self::Session as Session>::Error>
    where
        Self: Sized,
    {
        let channel = Arc::clone(&ctx.runtime_channel)
            .downcast_arc::<Dnp3Channel>()
            .map_err(|_| DriverError::ConfigurationError("Invalid Dnp3Channel".to_string()))?;
        channel.config.validate()?;
        if channel.config.max_fragment_bytes > ctx.pending_ingress.limit() {
            return Err(DriverError::ConfigurationError(
                "DNP3 maxFragmentBytes exceeds the host pending-ingress capacity".into(),
            ));
        }
        let tls = if matches!(channel.config.connection, Dnp3Connection::Tls { .. }) {
            if ctx.runtime_channel.connection_policy().connect_timeout_ms == 0 {
                return Err(DriverError::ConfigurationError(
                    "DNP3 TLS connect timeout must be positive".into(),
                ));
            }
            let prepared = ctx.prepared.take().ok_or_else(|| {
                DriverError::ConfigurationError("DNP3 TLS requires prepared material".into())
            })?;
            let resources = prepared.resources();
            if resources.downcast_ref::<PreparedTls>().is_none()
                || !resources.accepts(channel.as_ref())
            {
                return Err(DriverError::ConfigurationError(
                    "prepared DNP3 TLS material does not match the channel".into(),
                ));
            }
            Some(Arc::new(prepared))
        } else {
            None
        };
        let points = Arc::new(crate::points::Points::from_context(
            &ctx,
            channel.config.max_points,
        )?);
        let handle = Arc::new(Dnp3Handle::new(
            Arc::clone(&channel),
            Arc::clone(&ctx.ingress),
            points,
        ));
        Ok(Self {
            channel,
            handle,
            staging: ctx.pending_ingress,
            meter: ctx.transport_meter,
            tls,
        })
    }

    async fn connect(
        &self,
        ctx: SessionContext,
    ) -> Result<Self::Session, <Self::Session as Session>::Error> {
        let (association, master) = self.connect_once(&ctx)?;
        Ok(Dnp3Session::new(
            Arc::clone(&self.handle),
            association,
            master,
        ))
    }

    fn classify_error(
        &self,
        _: FailurePhase,
        error: &<Self::Session as Session>::Error,
    ) -> FailureKind {
        if matches!(error, DriverError::ShutdownIncomplete { .. }) {
            FailureKind::ShutdownIncomplete
        } else {
            FailureKind::Retryable
        }
    }
}
