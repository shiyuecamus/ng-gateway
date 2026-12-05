//! Attempt-scoped bounded TCP pool over the native MC binary profile.

use crate::{
    connection::{Connection, ConnectionConfig},
    handle::McHandle,
    session::McSession,
    types::McChannel,
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        concurrency::CollectorConcurrencyProfile,
        model::SouthwardInitContext,
        transport::{connect_tcp_metered_with_timeout, SouthwardTransportMeter},
    },
    supervision::{
        protocol::{Connector, Session, SessionContext},
        state::{FailureKind, FailurePhase},
    },
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net, time};

/// Connector owns validated adapter policy; constructing it performs no network I/O.
#[derive(Clone)]
pub struct McConnector {
    channel: Arc<McChannel>,
    config: Arc<ConnectionConfig>,
    transport_meter: Arc<dyn SouthwardTransportMeter>,
    handle: Arc<McHandle>,
}

#[async_trait::async_trait]
impl Connector for McConnector {
    type InitContext = SouthwardInitContext;
    type Handle = McHandle;
    type Session = McSession;

    async fn new(ctx: Self::InitContext) -> DriverResult<Self> {
        let channel = ctx
            .runtime_channel
            .downcast_arc::<McChannel>()
            .map_err(|_| DriverError::ConfigurationError("runtime channel is not MC".into()))?;
        let config = Arc::new(ConnectionConfig {
            limits: channel.config.limits()?,
            route: channel.config.route.into(),
            monitoring_timer: channel.config.monitoring_timer,
            read_timeout: Duration::from_millis(channel.connection_policy.read_timeout_ms),
            write_timeout: Duration::from_millis(channel.connection_policy.write_timeout_ms),
            queue_items: channel.config.request_queue_capacity,
            queue_bytes: channel.config.max_queued_bytes,
        });
        config.validate()?;
        if channel.connection_policy.connect_timeout_ms == 0
            || Instant::now()
                .checked_add(Duration::from_millis(
                    channel.connection_policy.connect_timeout_ms,
                ))
                .is_none()
        {
            return Err(DriverError::ConfigurationError(
                "invalid MC connection time budget".into(),
            ));
        }
        let handle = Arc::new(McHandle::new(Arc::clone(&channel)));
        Ok(Self {
            channel,
            config,
            transport_meter: ctx.transport_meter,
            handle,
        })
    }

    fn collector_concurrency_profile_hint(&self) -> CollectorConcurrencyProfile {
        CollectorConcurrencyProfile::concurrent(self.channel.config.connection_count)
    }

    async fn connect(
        &self,
        ctx: SessionContext,
    ) -> Result<Self::Session, <Self::Session as Session>::Error> {
        let timeout = Duration::from_millis(self.channel.connection_policy.connect_timeout_ms);
        let deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
            DriverError::ConfigurationError("MC connect deadline overflow".into())
        })?;
        // DNS resolution and the entire pool share one attempt budget.
        let resolve =
            net::lookup_host((self.channel.config.host.as_str(), self.channel.config.port));
        let mut addresses = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
            result = time::timeout_at(deadline.into(), resolve) => result
                .map_err(|_| DriverError::Timeout(timeout))?
                .map_err(|error| DriverError::ExecutionError(format!("MC destination resolution failed: {error}")))?,
        };
        let address = addresses.next().ok_or_else(|| {
            DriverError::ConfigurationError("MC host resolved to no address".into())
        })?;
        let count = self.channel.config.connection_count;
        let mut sessions = Vec::with_capacity(count);
        let mut event_loops = Vec::with_capacity(count);
        for _ in 0..count {
            if Instant::now() >= deadline {
                return Err(DriverError::Timeout(timeout));
            }
            let connect = connect_tcp_metered_with_timeout(
                address,
                Arc::clone(&self.transport_meter),
                self.channel.connection_policy.connect_timeout_ms,
            );
            let stream = tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
                result = time::timeout_at(deadline.into(), connect) => result
                    .map_err(|_| DriverError::Timeout(timeout))?
                    .map_err(|error| DriverError::ExecutionError(format!("MC connection failed: {error}")))?,
            };
            stream.inner_ref().set_nodelay(true).map_err(|error| {
                DriverError::ExecutionError(format!("MC TCP_NODELAY failed: {error}"))
            })?;
            let (session, event_loop) = Connection::with_stream(Arc::clone(&self.config), stream)?;
            sessions.push(session);
            event_loops.push(event_loop);
        }
        McSession::new(Arc::clone(&self.handle), sessions, event_loops)
    }

    fn classify_error(&self, _phase: FailurePhase, error: &DriverError) -> FailureKind {
        match error {
            DriverError::ConfigurationError(_) | DriverError::ValidationError(_) => {
                FailureKind::Fatal
            }
            _ => FailureKind::Retryable,
        }
    }
}
