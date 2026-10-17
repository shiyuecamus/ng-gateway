//! Modbus supervised session implementation.
//!
//! Modbus has no protocol-level handshake beyond establishing the transport and creating
//! a `tokio-modbus` context. We treat the session as ready immediately after `connect()`
//! succeeds and publish the attempt-scoped connection owner to the data-plane handle in `Session::init()`.

use super::{connection::Connection, handle::ModbusHandle};
use ng_gateway_sdk::{
    error::DriverError,
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use std::sync::Arc;

/// Modbus attempt session.
pub struct ModbusSession {
    handle: Arc<ModbusHandle>,
    connection: Arc<Connection>,
}

impl ModbusSession {
    /// Create a new attempt session from a connected native owner.
    pub(crate) fn new(handle: Arc<ModbusHandle>, connection: Arc<Connection>) -> Self {
        Self { handle, connection }
    }
}

#[async_trait::async_trait]
impl Session for ModbusSession {
    type Handle = ModbusHandle;
    type Error = DriverError;

    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }

    async fn init(&mut self, ctx: &SessionContext) -> Result<(), Self::Error> {
        if ctx.cancel.is_cancelled() {
            return Err(DriverError::ServiceUnavailable);
        }
        self.handle.attach(Arc::clone(&self.connection));
        Ok(())
    }

    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, Self::Error> {
        tokio::select! {
            _ = ctx.cancel.cancelled() => {},
            _ = self.connection.cancellation().cancelled() => {},
        }
        Ok(RunOutcome::Disconnected)
    }

    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.handle.detach();
        self.connection.close().await;
        Ok(())
    }
}
