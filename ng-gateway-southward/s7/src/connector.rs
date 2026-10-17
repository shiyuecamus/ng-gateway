//! S7 supervision connector.
//!
//! Final-form integration:
//! - `S7Connector`: implements SDK `Connector` and is constructed via `Connector::new(ctx)`.
//! - `connect()`: establishes transport and returns an attempt-scoped `S7Session`.

use super::{
    connection::{Connection, ConnectionConfig},
    handle::S7Handle,
    session::S7Session,
    types::{S7Channel, TsapConfig},
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::SouthwardInitContext,
        transport::{connect_tcp_metered_with_timeout, SouthwardTransportMeter},
    },
    supervision::{
        protocol::{Connector, Session, SessionContext},
        state::{FailureKind, FailurePhase},
    },
};
use std::{net::SocketAddr, sync::Arc, time::Duration};

/// S7 connector built from `SouthwardInitContext` (no I/O).
#[derive(Clone)]
pub struct S7Connector {
    channel: Arc<S7Channel>,
    transport_meter: Arc<dyn SouthwardTransportMeter>,
    handle: Arc<S7Handle>,
}

impl S7Connector {
    #[inline]
    fn socket_addr(&self) -> DriverResult<SocketAddr> {
        format!("{}:{}", self.channel.config.host, self.channel.config.port)
            .parse::<SocketAddr>()
            .map_err(|e| DriverError::ConfigurationError(format!("Invalid socket address: {e}")))
    }

    #[inline]
    fn build_session_config(&self) -> DriverResult<Arc<ConnectionConfig>> {
        let (src, dst) = match self.channel.config.tsap {
            TsapConfig::RackSlot { rack, slot } => {
                let pair =
                    self.channel.config.cpu.tsaps(rack, slot).map_err(|e| {
                        DriverError::ConfigurationError(format!("Invalid TSAP: {e}"))
                    })?;
                (pair.0.into(), pair.1.into())
            }
            TsapConfig::Tsap { src, dst } => (src, dst),
        };

        let config = Arc::new(ConnectionConfig {
            #[cfg(test)]
            socket_addr: self.socket_addr()?,
            tsap_src: src,
            tsap_dst: dst,
            preferred_pdu_size: self.channel.config.preferred_pdu_size,
            preferred_amq_caller: self.channel.config.preferred_amq_caller,
            preferred_amq_callee: self.channel.config.preferred_amq_callee,
            connect_timeout: Duration::from_millis(
                self.channel.connection_policy.connect_timeout_ms,
            ),
            read_timeout: Duration::from_millis(self.channel.connection_policy.read_timeout_ms),
            write_timeout: Duration::from_millis(self.channel.connection_policy.write_timeout_ms),
            ..Default::default()
        });
        config
            .validate()
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        Ok(config)
    }
}

#[async_trait::async_trait]
impl Connector for S7Connector {
    type InitContext = SouthwardInitContext;
    type Handle = S7Handle;
    type Session = S7Session;

    #[inline]
    async fn new(ctx: Self::InitContext) -> Result<Self, <Self::Session as Session>::Error>
    where
        Self: Sized,
    {
        let channel = ctx
            .runtime_channel
            .downcast_arc::<S7Channel>()
            .map_err(|_| DriverError::ConfigurationError("Invalid S7Channel".to_string()))?;
        let handle = Arc::new(S7Handle::new(Arc::clone(&channel)));
        Ok(Self {
            channel,
            transport_meter: ctx.transport_meter,
            handle,
        })
    }

    async fn connect(
        &self,
        ctx: SessionContext,
    ) -> Result<Self::Session, <Self::Session as Session>::Error> {
        let socket_addr = self.socket_addr()?;
        let config = self.build_session_config()?;

        let connect_fut = connect_tcp_metered_with_timeout(
            socket_addr,
            Arc::clone(&self.transport_meter),
            self.channel.connection_policy.connect_timeout_ms,
        );
        let stream = tokio::select! {
            _ = ctx.cancel.cancelled() => {
                return Err(DriverError::ServiceUnavailable);
            }
            res = connect_fut => res.map_err(|e| DriverError::ExecutionError(e.to_string()))?,
        };
        let _ = stream.inner_ref().set_nodelay(true);

        let (proto_session, event_loop) = Connection::with_stream(config, stream);
        Ok(S7Session::new(
            Arc::clone(&self.handle),
            proto_session,
            event_loop,
        ))
    }

    fn classify_error(
        &self,
        _phase: FailurePhase,
        error: &<Self::Session as Session>::Error,
    ) -> FailureKind {
        match error {
            DriverError::ConfigurationError(_) | DriverError::ValidationError(_) => {
                FailureKind::Fatal
            }
            DriverError::ShutdownIncomplete { .. } => FailureKind::ShutdownIncomplete,
            _ => FailureKind::Retryable,
        }
    }
}
