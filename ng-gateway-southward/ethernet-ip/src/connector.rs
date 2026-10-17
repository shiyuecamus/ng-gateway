//! Ethernet/IP supervision connector.
//!
//! Final-form integration:
//! - `EthernetIpConnector`: implements SDK `Connector` and is constructed via `Connector::new(ctx)`.
//! - `connect()`: creates a pool of connected `EipClient` instances and returns `EthernetIpSession`.

use super::{
    handle::EthernetIpHandle,
    session::EthernetIpSession,
    types::{EthernetIpChannel, EthernetIpChannelConfig},
};
use crate::{material::CatalogCapacity, pool::EipSessionPool};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        concurrency::CollectorConcurrencyProfile,
        model::SouthwardInitContext,
        preparation::{Context as PreparationContext, Prepared, Resources},
        transport::{connect_tcp_metered_with_timeout, SouthwardTransportMeter},
        RuntimeChannel,
    },
    supervision::{
        protocol::{Connector, Session, SessionContext},
        state::{FailureKind, FailurePhase},
    },
};
use rust_ethernet_ip::{request::RequestOptions, EipClient, RoutePath};
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

/// Ethernet/IP connector built from `SouthwardInitContext` (no I/O).
#[derive(Clone)]
pub struct EthernetIpConnector {
    channel: Arc<EthernetIpChannel>,
    transport_meter: Arc<dyn SouthwardTransportMeter>,
    handle: Arc<EthernetIpHandle>,
    prepared: Prepared,
}

impl EthernetIpConnector {
    /// Register one native session at an already selected TCP endpoint.
    async fn connect_once(
        &self,
        ctx: &SessionContext,
        cfg: &EthernetIpChannelConfig,
        address: SocketAddr,
        deadline: Instant,
    ) -> DriverResult<EipClient> {
        let connect = async {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or(DriverError::Timeout(Duration::ZERO))?;
            let timeout_ms = remaining.as_millis().max(1).min(u128::from(u64::MAX)) as u64;
            let io = connect_tcp_metered_with_timeout(
                address,
                Arc::clone(&self.transport_meter),
                timeout_ms,
            )
            .await
            .map_err(|error| DriverError::SessionError(error.to_string()))?;
            io.inner_ref()
                .set_nodelay(true)
                .map_err(|error| DriverError::SessionError(error.to_string()))?;
            let route = cfg
                .backplane_slot
                .map(|slot| RoutePath::new().add_slot(slot));
            let options = RequestOptions::new(
                deadline,
                ctx.cancel.clone(),
                ctx.cancel.clone(),
                cfg.message_mode.into(),
                cfg.max_response_bytes,
                cfg.scalar_profile()?,
                cfg.into(),
            )
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
            EipClient::connect_with_stream(
                io,
                route,
                rust_ethernet_ip::controller::ControllerContract::try_from(cfg)?,
                options,
            )
            .await
            .map_err(|error| match error {
                rust_ethernet_ip::error::EtherNetIpError::ControllerContract { .. }
                | rust_ethernet_ip::error::EtherNetIpError::ControllerIdentityMismatch { .. }
                | rust_ethernet_ip::error::EtherNetIpError::ServiceRejected {
                    service: 0x81, ..
                } => DriverError::ConfigurationError(error.to_string()),
                _ => DriverError::SessionError(error.to_string()),
            })
        };
        tokio::select! {
            biased;
            _=ctx.cancel.cancelled()=>Err(DriverError::ServiceUnavailable),
            result=tokio::time::timeout_at(deadline.into(),connect)=>result.map_err(|_|DriverError::Timeout(Duration::ZERO))?,
        }
    }

    /// Create a pool of `pool_size` CIP client connections.
    ///
    /// Connections are established sequentially to avoid overwhelming the PLC
    /// with simultaneous TCP SYN storms. Each connection is an independent
    /// CIP session suitable for concurrent tag read/write operations.
    async fn connect_pool(
        &self,
        ctx: &SessionContext,
        cfg: &EthernetIpChannelConfig,
    ) -> DriverResult<Arc<EipSessionPool>> {
        let capacity = CatalogCapacity::claim(&self.prepared, self.channel.as_ref())?;
        let pool_size = usize::from(cfg.pool_size);
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(
                self.channel.connection_policy.connect_timeout_ms,
            ))
            .ok_or_else(|| {
                DriverError::ConfigurationError("CIP connect deadline overflow".into())
            })?;
        // Resolve once; later slots must not follow another DNS target after partial success.
        let addresses = tokio::select! {
            biased;
            _=ctx.cancel.cancelled()=>return Err(DriverError::ServiceUnavailable),
            result=tokio::time::timeout_at(deadline.into(),tokio::net::lookup_host((cfg.host.as_str(),cfg.port)))=>
                result.map_err(|_|DriverError::Timeout(Duration::ZERO))?.map_err(|error|DriverError::SessionError(error.to_string()))?,
        };
        let mut selected = None;
        let mut last = None;
        for address in addresses {
            match self.connect_once(ctx, cfg, address, deadline).await {
                Ok(client) => {
                    selected = Some((address, client));
                    break;
                }
                Err(
                    error @ (DriverError::ConfigurationError(_)
                    | DriverError::CapabilityNotSupported { .. }),
                ) => return Err(error),
                Err(error) => last = Some(error),
            }
        }
        let (endpoint, first) = selected.ok_or_else(|| {
            last.unwrap_or_else(|| {
                DriverError::SessionError("CIP DNS returned no usable endpoints".into())
            })
        })?;
        let mut clients = Vec::with_capacity(pool_size);
        clients.push(first);
        for _ in 1..pool_size {
            clients.push(self.connect_once(ctx, cfg, endpoint, deadline).await?);
        }
        Ok(Arc::new(EipSessionPool::new(
            clients,
            ctx.cancel.child_token(),
            capacity,
        )?))
    }
}

#[async_trait::async_trait]
impl Connector for EthernetIpConnector {
    type InitContext = SouthwardInitContext;
    type Handle = EthernetIpHandle;
    type Session = EthernetIpSession;

    fn preparation_bytes(channel: &dyn RuntimeChannel) -> DriverResult<usize> {
        let channel = channel
            .downcast_ref::<EthernetIpChannel>()
            .ok_or_else(|| DriverError::ConfigurationError("Invalid CIP catalog channel".into()))?;
        channel.validate()?;
        channel.config.catalog_capacity_bytes()
    }

    async fn prepare_configuration(
        context: PreparationContext,
    ) -> DriverResult<Option<Arc<dyn Resources>>> {
        context.check()?;
        let channel = context
            .channel
            .downcast_ref::<EthernetIpChannel>()
            .ok_or_else(|| DriverError::ConfigurationError("Invalid CIP catalog channel".into()))?;
        let resource = CatalogCapacity::new(channel)?;
        context.check()?;
        Ok(Some(Arc::new(resource)))
    }

    async fn new(ctx: Self::InitContext) -> Result<Self, <Self::Session as Session>::Error>
    where
        Self: Sized,
    {
        let channel = ctx
            .runtime_channel
            .downcast_arc::<EthernetIpChannel>()
            .map_err(|_| {
                DriverError::ConfigurationError("Invalid EthernetIpChannel".to_string())
            })?;
        channel.validate()?;
        let prepared = ctx.prepared.ok_or_else(|| {
            DriverError::ConfigurationError(
                "CIP requires host-reserved catalog capacity before initialization".into(),
            )
        })?;
        CatalogCapacity::check(&prepared, channel.as_ref())?;
        let handle = Arc::new(EthernetIpHandle::new(
            Arc::clone(&channel),
            Arc::clone(&ctx.pending_ingress),
        ));
        Ok(Self {
            channel,
            transport_meter: ctx.transport_meter,
            handle,
            prepared,
        })
    }

    #[inline]
    fn collector_concurrency_profile_hint(&self) -> CollectorConcurrencyProfile {
        CollectorConcurrencyProfile::concurrent(usize::from(self.channel.config.pool_size))
    }

    async fn connect(
        &self,
        ctx: SessionContext,
    ) -> Result<Self::Session, <Self::Session as Session>::Error> {
        let pool = self.connect_pool(&ctx, &self.channel.config).await?;
        Ok(EthernetIpSession::new(Arc::clone(&self.handle), pool))
    }

    fn classify_error(
        &self,
        _phase: FailurePhase,
        err: &<Self::Session as Session>::Error,
    ) -> FailureKind {
        match err {
            DriverError::ConfigurationError(_)
            | DriverError::ValidationError(_)
            | DriverError::InvalidEntity(_)
            | DriverError::CapabilityNotSupported { .. } => FailureKind::Fatal,
            DriverError::ShutdownIncomplete { .. } => FailureKind::ShutdownIncomplete,
            _ => FailureKind::Retryable,
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/connector.rs"]
mod tests;
