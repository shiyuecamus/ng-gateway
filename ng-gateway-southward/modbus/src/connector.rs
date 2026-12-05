//! Modbus supervision connector.
//!
//! Final-form integration:
//! - `ModbusConnector`: implements SDK `Connector` and is constructed via `Connector::new(ctx)`.
//! - `connect()`: establishes transport and creates one bounded connection owner, returning `ModbusSession`.

use super::{
    connection::Connection,
    handle::ModbusHandle,
    session::ModbusSession,
    types::{ModbusChannel, ModbusChannelConfig, ModbusConnection, Parity, StopBits},
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    installation::InstallationRoot,
    southward::{
        concurrency::CollectorConcurrencyProfile,
        model::SouthwardInitContext,
        transport::{connect_serial_metered, SerialConnectConfig, SouthwardTransportMeter},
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
use tokio_serial::{ClearBuffer, SerialPort};

/// Modbus connector built from `SouthwardInitContext` (no I/O).
#[derive(Clone)]
pub struct ModbusConnector {
    installation_root: InstallationRoot,
    channel: Arc<ModbusChannel>,
    transport_meter: Arc<dyn SouthwardTransportMeter>,
    tcp: Arc<TcpConnector>,
    handle: Arc<ModbusHandle>,
}

impl ModbusConnector {
    async fn connect_owner(
        &self,
        ctx: &SessionContext,
        cfg: &ModbusChannelConfig,
    ) -> DriverResult<Arc<Connection>> {
        match &cfg.connection {
            ModbusConnection::Tcp { host, port } => {
                let deadline = Instant::now()
                    .checked_add(Duration::from_millis(
                        self.channel.connection_policy.connect_timeout_ms,
                    ))
                    .ok_or_else(|| {
                        DriverError::ConfigurationError(
                            "Modbus connect timeout overflows monotonic time".into(),
                        )
                    })?;
                let endpoint =
                    Endpoint::try_from((host.as_str(), *port)).map_err(DriverError::from)?;
                let stream = self
                    .tcp
                    .connect(endpoint, deadline, &ctx.cancel)
                    .await
                    .map_err(DriverError::from)?;
                Ok(Arc::new(Connection::tcp(
                    stream,
                    ctx.cancel.clone(),
                    cfg.max_pending_operations,
                    cfg.max_pending_bytes,
                    Some(ctx.reconnect.clone()),
                )))
            }
            ModbusConnection::Rtu {
                port,
                baud_rate,
                data_bits,
                stop_bits,
                parity,
            } => {
                if ctx.cancel.is_cancelled() {
                    return Err(DriverError::ServiceUnavailable);
                }
                let mut stream = connect_serial_metered(
                    SerialConnectConfig {
                        port: port.to_string(),
                        baud_rate: *baud_rate,
                        data_bits: (*data_bits).into(),
                        stop_bits: (*stop_bits).into(),
                        parity: (*parity).into(),
                    },
                    &self.installation_root,
                    Arc::clone(&self.transport_meter),
                )
                .map_err(|e| {
                    DriverError::SessionError(format!("Failed to open serial port {port}: {e}"))
                })?;
                stream
                    .inner_mut()
                    .clear(ClearBuffer::All)
                    .map_err(|error| {
                        DriverError::SessionError(format!("Modbus RTU buffer admission: {error}"))
                    })?;
                // Serial implementation guide V1.02: above 19200 baud use fixed 1.75 ms;
                // otherwise ceil(3.5 actual characters), including parity and stop bits.
                let bits = 1
                    + 8
                    + if *parity == Parity::None { 0 } else { 1 }
                    + if *stop_bits == StopBits::Two { 2 } else { 1 };
                let micros = if *baud_rate > 19200 {
                    1750
                } else {
                    (7 * bits * 1_000_000u64).div_ceil(2 * u64::from(*baud_rate))
                };
                Ok(Arc::new(Connection::rtu(
                    stream,
                    ctx.cancel.clone(),
                    cfg.max_pending_operations,
                    cfg.max_pending_bytes,
                    Some(ctx.reconnect.clone()),
                    Duration::from_micros(micros),
                )))
            }
        }
    }
}

#[async_trait::async_trait]
impl Connector for ModbusConnector {
    type InitContext = SouthwardInitContext;
    type Handle = ModbusHandle;
    type Session = ModbusSession;

    async fn new(ctx: Self::InitContext) -> Result<Self, <Self::Session as Session>::Error>
    where
        Self: Sized,
    {
        let channel = ctx
            .runtime_channel
            .downcast_arc::<ModbusChannel>()
            .map_err(|_| DriverError::ConfigurationError("Invalid ModbusChannel".to_string()))?;
        channel.config.validate()?;
        if channel.connection_policy.connect_timeout_ms == 0
            || channel.connection_policy.read_timeout_ms == 0
        {
            return Err(DriverError::ConfigurationError(
                "Modbus original connect/read time budgets must be nonzero".into(),
            ));
        }
        let handle = Arc::new(ModbusHandle::new(Arc::clone(&channel)));
        let tcp = Arc::new(TcpConnector::new(
            ctx.allocation_budget.clone(),
            Arc::clone(&ctx.transport_meter),
        ));
        Ok(Self {
            installation_root: ctx.installation_root,
            channel,
            transport_meter: ctx.transport_meter,
            tcp,
            handle,
        })
    }

    fn collector_concurrency_profile_hint(&self) -> CollectorConcurrencyProfile {
        match &self.channel.config.connection {
            ModbusConnection::Tcp { .. } => CollectorConcurrencyProfile::concurrent(8),
            ModbusConnection::Rtu { .. } => CollectorConcurrencyProfile::serial(),
        }
    }

    async fn connect(
        &self,
        ctx: SessionContext,
    ) -> Result<Self::Session, <Self::Session as Session>::Error> {
        let connection = self.connect_owner(&ctx, &self.channel.config).await?;
        Ok(ModbusSession::new(Arc::clone(&self.handle), connection))
    }

    async fn shutdown(&self) -> DriverResult<()> {
        self.tcp.shutdown().await.map_err(DriverError::from)
    }

    fn classify_error(
        &self,
        _phase: FailurePhase,
        err: &<Self::Session as Session>::Error,
    ) -> FailureKind {
        if matches!(
            err,
            DriverError::ConfigurationError(_) | DriverError::ValidationError(_)
        ) {
            FailureKind::Fatal
        } else {
            FailureKind::Retryable
        }
    }
}
