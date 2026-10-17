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
    southward::{
        concurrency::CollectorConcurrencyProfile,
        model::SouthwardInitContext,
        transport::{
            connect_serial_metered, connect_tcp_metered_with_timeout, SerialConnectConfig,
            SouthwardTransportMeter,
        },
    },
    supervision::{
        protocol::{Connector, Session, SessionContext},
        state::{FailureKind, FailurePhase},
    },
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_serial::{ClearBuffer, SerialPort};

/// Modbus connector built from `SouthwardInitContext` (no I/O).
#[derive(Clone)]
pub struct ModbusConnector {
    channel: Arc<ModbusChannel>,
    transport_meter: Arc<dyn SouthwardTransportMeter>,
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
                let addresses = if let Ok(address) = host.parse::<IpAddr>() {
                    vec![SocketAddr::new(address, *port)]
                } else {
                    tokio::select! {
                        biased;
                        _ = ctx.cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
                        _ = tokio::time::sleep_until(deadline.into()) => return Err(DriverError::Timeout(Duration::ZERO)),
                        addresses = tokio::net::lookup_host((host.as_str(), *port)) => addresses.map_err(|error| DriverError::SessionError(format!("Modbus TCP address resolution: {error}")))?.take(16).collect::<Vec<_>>(),
                    }
                };
                let mut connected = None;
                let mut failure = None;
                for address in addresses {
                    let remaining = deadline
                        .checked_duration_since(Instant::now())
                        .filter(|duration| !duration.is_zero())
                        .ok_or(DriverError::Timeout(Duration::ZERO))?;
                    let stream = tokio::select! {
                        biased;
                        _ = ctx.cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
                        _ = tokio::time::sleep_until(deadline.into()) => return Err(DriverError::Timeout(Duration::ZERO)),
                        stream = connect_tcp_metered_with_timeout(address, Arc::clone(&self.transport_meter), remaining.as_millis().max(1) as u64) => stream,
                    };
                    match stream {
                        Ok(stream) => {
                            connected = Some(stream);
                            break;
                        }
                        Err(error) => failure = Some(error),
                    }
                }
                let stream = connected.ok_or_else(|| {
                    DriverError::SessionError(format!(
                        "Modbus TCP has no connected endpoint: {failure:?}"
                    ))
                })?;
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
        Ok(Self {
            channel,
            transport_meter: ctx.transport_meter,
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
