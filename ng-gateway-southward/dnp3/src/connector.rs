//! DNP3 supervision connector.
//!
//! Final-form integration:
//! - `Dnp3Connector`: implements SDK `Connector` and is constructed via `Connector::new(ctx)`.
//! - `connect()`: establishes master channel + association and returns an attempt `Dnp3Session`.

use super::{
    handle::Dnp3Handle,
    handler::Dnp3SoeHandler,
    session::Dnp3Session,
    types::{Dnp3Channel, Dnp3Connection},
};
use dnp3::{
    app::{ConnectStrategy, Listener, MaybeAsync},
    link::{EndpointAddress, LinkErrorMode, LinkReadMode},
    master::{
        control::OwnedMaster, AssociationConfig, AssociationHandle, AssociationHandler,
        AssociationInformation, EventClasses, MasterChannelConfig,
    },
    serial::{spawn_master_serial, PortState, SerialSettings},
    tcp::{spawn_master_tcp_client, ClientState, EndpointList},
    udp::spawn_master_udp,
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::model::SouthwardInitContext,
    southward::transport::SouthwardTransportMeter,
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
    staging: Arc<ng_gateway_sdk::ingress::PendingIngressBudget>,
    meter: Arc<dyn SouthwardTransportMeter>,
}

impl Dnp3Connector {
    async fn connect_once(
        &self,
        ctx: &SessionContext,
    ) -> DriverResult<(AssociationHandle, OwnedMaster)> {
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
            Arc::clone(&self.staging),
            cfg.max_fragment_objects,
            cfg.max_fragment_bytes,
        ));

        let master_config = MasterChannelConfig {
            physical_observer: Some(Arc::new(PhysicalMeter(Arc::clone(&self.meter)))),
            ..MasterChannelConfig::new(master_addr)
        };

        match &cfg.connection {
            Dnp3Connection::Tcp { host, port } => {
                let endpoint = format!("{}:{}", host, port);
                let policy = &self.channel.connection_policy;
                let endpoints = EndpointList::single(endpoint);

                let connect_strategy = ConnectStrategy::new(
                    Duration::from_millis(policy.backoff.initial_interval_ms.max(1)),
                    Duration::from_millis(
                        policy
                            .backoff
                            .max_interval_ms
                            .max(policy.backoff.initial_interval_ms),
                    ),
                    Duration::from_millis(policy.backoff.initial_interval_ms.max(1)),
                );

                let mut master = spawn_master_tcp_client(
                    LinkErrorMode::Close,
                    master_config,
                    endpoints,
                    connect_strategy,
                    Box::new(NoopStateListener),
                );

                let setup = async {
                    tokio::select! {
                        _ = ctx.cancel.cancelled() => Err(DriverError::ServiceUnavailable),
                        result = master.channel_mut().enable() => result.map_err(|error| {
                            DriverError::SessionError(format!("Failed to enable TCP master channel: {error:?}"))
                        }),
                    }?;
                    master.channel_mut().add_association(
                        remote_addr,
                        association_config,
                        read_handler,
                        Box::new(NoOpAssociationHandler),
                        Box::new(NoOpAssociationInformation),
                    )
                    .await
                    .map_err(|e| {
                        DriverError::SessionError(format!(
                            "Failed to add DNP3 TCP association: {:?}",
                            e
                        ))
                    })
                }
                .await;
                Self::finish_setup(master, setup).await
            }
            Dnp3Connection::Udp {
                host,
                port,
                local_port,
            } => {
                let local_ip: IpAddr = IpAddr::from([0, 0, 0, 0]);
                let bind_port = local_port.unwrap_or(0);
                let local_endpoint = SocketAddr::new(local_ip, bind_port);
                let remote_endpoint: SocketAddr =
                    format!("{}:{}", host, port).parse().map_err(|e| {
                        DriverError::ConfigurationError(format!(
                            "Invalid UDP remote endpoint {}:{}: {}",
                            host, port, e
                        ))
                    })?;

                let mut master =
                    spawn_master_udp(local_endpoint, LinkReadMode::Datagram, master_config);

                let setup = async {
                    tokio::select! {
                        _ = ctx.cancel.cancelled() => Err(DriverError::ServiceUnavailable),
                        result = master.channel_mut().enable() => result.map_err(|error| {
                            DriverError::SessionError(format!("Failed to enable UDP master channel: {error:?}"))
                        }),
                    }?;
                    master.channel_mut().add_udp_association(
                        remote_addr,
                        remote_endpoint,
                        association_config,
                        read_handler,
                        Box::new(NoOpAssociationHandler),
                        Box::new(NoOpAssociationInformation),
                    )
                    .await
                    .map_err(|e| {
                        DriverError::SessionError(format!(
                            "Failed to add DNP3 UDP association: {:?}",
                            e
                        ))
                    })
                }
                .await;
                Self::finish_setup(master, setup).await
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

                let mut master =
                    spawn_master_serial(master_config, path, settings, Box::new(NoopPortListener));

                let setup = async {
                    tokio::select! {
                        _ = ctx.cancel.cancelled() => Err(DriverError::ServiceUnavailable),
                        result = master.channel_mut().enable() => result.map_err(|error| {
                            DriverError::SessionError(format!("Failed to enable Serial master channel: {error:?}"))
                        }),
                    }?;
                    master.channel_mut().add_association(
                        remote_addr,
                        association_config,
                        read_handler,
                        Box::new(NoOpAssociationHandler),
                        Box::new(NoOpAssociationInformation),
                    )
                    .await
                    .map_err(|e| {
                        DriverError::SessionError(format!(
                            "Failed to add DNP3 Serial association: {:?}",
                            e
                        ))
                    })
                }
                .await;
                Self::finish_setup(master, setup).await
            }
        }
    }

    async fn finish_setup(
        mut master: OwnedMaster,
        setup: DriverResult<AssociationHandle>,
    ) -> DriverResult<(AssociationHandle, OwnedMaster)> {
        match setup {
            Ok(association) => Ok((association, master)),
            Err(error) => {
                master.shutdown().await.map_err(|shutdown| {
                    DriverError::ShutdownIncomplete {
                        reason: format!(
                            "DNP3 association setup failed: {error}; native shutdown failed: {shutdown}"
                        ),
                    }
                })?;
                Err(error)
            }
        }
    }
}

#[async_trait::async_trait]
impl Connector for Dnp3Connector {
    type InitContext = SouthwardInitContext;
    type Handle = Dnp3Handle;
    type Session = Dnp3Session;

    async fn new(ctx: Self::InitContext) -> Result<Self, <Self::Session as Session>::Error>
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
        })
    }

    async fn connect(
        &self,
        ctx: SessionContext,
    ) -> Result<Self::Session, <Self::Session as Session>::Error> {
        let (association, master) = self.connect_once(&ctx).await?;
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
