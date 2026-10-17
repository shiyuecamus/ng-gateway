//! Ethernet/IP supervised session implementation.
//!
//! Ethernet/IP does not require a separate background event loop; the client is
//! used directly for read/write operations under a mutex. We publish the connected
//! session pool to the data-plane handle in `Session::init()` and wait for
//! cancellation in `run()`.

use super::handle::EthernetIpHandle;
use crate::pool::EipSessionPool;
use ng_gateway_sdk::{
    error::DriverError,
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use std::sync::Arc;

/// Ethernet/IP attempt session.
pub struct EthernetIpSession {
    handle: Arc<EthernetIpHandle>,
    pool: Arc<EipSessionPool>,
}

impl EthernetIpSession {
    pub(crate) fn new(handle: Arc<EthernetIpHandle>, pool: Arc<EipSessionPool>) -> Self {
        Self { handle, pool }
    }
}

#[async_trait::async_trait]
impl Session for EthernetIpSession {
    type Handle = EthernetIpHandle;
    type Error = DriverError;

    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }

    async fn init(&mut self, _: &SessionContext) -> Result<(), Self::Error> {
        self.handle.attach_pool(Arc::clone(&self.pool));
        Ok(())
    }

    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, Self::Error> {
        tokio::select! {
            _=ctx.cancel.cancelled()=>Ok(RunOutcome::Disconnected),
            _=self.pool.cancellation.cancelled()=>Ok(RunOutcome::ReconnectRequested(Arc::from("native CIP pool retired"))),
        }
    }

    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.handle.detach_pool();
        self.pool.close().await;
        Ok(())
    }
}
