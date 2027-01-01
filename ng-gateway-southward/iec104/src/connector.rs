//! IEC104 supervised connector + session implementation.
//!
//! Final-form integration:
//! - `Iec104Connector`: implements SDK `Connector` and is constructed via `Iec104Connector::new(ctx)`.
//! - `Iec104Session`: implements SDK `Session` lifecycle (init/run) and publishes `Iec104Handle`.
use super::{
    connection::{state::ConnectionConfig, Connection},
    handle::{mapping::Mapping, Iec104Handle},
    session::Iec104Session,
    types::Iec104Channel,
};
use crate::{commissioning::Station, query::Target};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        commissioning::{Context, Features, IsolatedTarget, Session as CommissioningSession},
        model::SouthwardInitContext,
    },
    supervision::{
        protocol::{Connector, Session, SessionContext},
        state::{FailureKind, FailurePhase},
    },
};
use ng_gateway_southward_transport::tcp::{Connector as TcpConnector, Endpoint};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// IEC104 supervised connector (constructed from init context, no I/O).
#[derive(Clone)]
pub struct Iec104Connector {
    handle: Arc<Iec104Handle>,
    channel: Arc<Iec104Channel>,
    tcp: Arc<TcpConnector>,
    endpoint: Endpoint,
    targets: Arc<[Target]>,
}

impl Iec104Connector {
    /// Create the connector from init context (no I/O).
    pub fn from_init(ctx: SouthwardInitContext) -> DriverResult<Self> {
        let channel = Arc::clone(&ctx.runtime_channel)
            .downcast_arc::<Iec104Channel>()
            .map_err(|_| DriverError::ConfigurationError("Invalid Iec104Channel".to_string()))?;

        let mapping = Mapping::build(&ctx.devices, &ctx.points_by_device, &ctx.model_budget)?;
        let handle = Arc::new(Iec104Handle::new(
            Arc::clone(&channel),
            Arc::clone(&ctx.ingress),
            mapping,
        ));

        let read_timeout = Duration::from_millis(channel.connection_policy.read_timeout_ms);
        if read_timeout.is_zero() || Instant::now().checked_add(read_timeout).is_none() {
            return Err(DriverError::ConfigurationError(
                "IEC104 read timeout must be positive and fit the monotonic clock range".into(),
            ));
        }
        let endpoint = Endpoint::try_from((channel.config.host.as_str(), channel.config.port))
            .map_err(DriverError::from)?;
        let tcp = Arc::new(TcpConnector::new(
            ctx.allocation_budget.clone(),
            ctx.transport_meter,
        ));
        let targets = handle.interrogation_targets()?.into();
        Ok(Self {
            handle,
            channel,
            tcp,
            endpoint,
            targets,
        })
    }
}

#[async_trait::async_trait]
impl Connector for Iec104Connector {
    type InitContext = SouthwardInitContext;
    type Handle = Iec104Handle;
    type Session = Iec104Session;

    fn commissioning_features() -> Features {
        Features::OBSERVE
            .with(Features::CONNECT)
            .with(Features::INTERROGATE)
            .with(Features::EXTEND_READS)
    }

    fn prepare_isolated(
        target: IsolatedTarget,
        _: &Context,
    ) -> DriverResult<Arc<dyn CommissioningSession>> {
        Station::prepare(target)
    }

    async fn new(ctx: Self::InitContext) -> Result<Self, <Self::Session as Session>::Error>
    where
        Self: Sized,
    {
        Self::from_init(ctx)
    }

    async fn connect(
        &self,
        ctx: SessionContext,
    ) -> Result<Self::Session, <Self::Session as Session>::Error> {
        let config = ConnectionConfig::from(&self.channel.config);
        let timeout = Duration::from_millis(
            config
                .t0_ms
                .min(self.channel.connection_policy.connect_timeout_ms),
        );
        let deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
            DriverError::ConfigurationError(
                "IEC104 endpoint deadline overflows monotonic time".into(),
            )
        })?;
        let stream = self
            .tcp
            .connect(self.endpoint, deadline, &ctx.cancel)
            .await
            .map_err(DriverError::from)?;
        stream
            .inner_ref()
            .set_nodelay(config.tcp_nodelay)
            .map_err(|error| DriverError::ExecutionError(format!("IEC104 TCP_NODELAY: {error}")))?;
        let (proto_session, event_loop) = Connection::with_stream(config.clone(), stream);

        Ok(Iec104Session {
            handle: Arc::clone(&self.handle),
            channel: Arc::clone(&self.channel),
            proto_session,
            event_loop: Some(event_loop),
            event_loop_cancel: None,
            event_loop_join: None,
            shutdown_failure: None,
            targets: Arc::clone(&self.targets),
            generation: None,
        })
    }

    async fn shutdown(&self) -> DriverResult<()> {
        self.tcp.shutdown().await.map_err(DriverError::from)
    }

    fn classify_error(
        &self,
        phase: FailurePhase,
        err: &<Self::Session as Session>::Error,
    ) -> FailureKind {
        let _ = phase;
        match err {
            DriverError::ConfigurationError(_) | DriverError::ValidationError(_) => {
                FailureKind::Fatal
            }
            _ => FailureKind::Retryable,
        }
    }
}
