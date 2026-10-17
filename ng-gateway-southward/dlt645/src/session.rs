//! DL/T 645 supervised session implementation.
//!
//! DL/T 645 does not require a background IO driver task: request/response is driven
//! by protocol session methods. We treat the session as Ready immediately after
//! the transport is established and attach it into `Dl645Handle`.

use super::{bus::Bus, handle::Dl645Handle};
use ng_gateway_sdk::{
    error::DriverError,
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use std::sync::Arc;

/// DL/T 645 attempt session.
pub struct Dl645Session {
    handle: Arc<Dl645Handle>,
    proto_session: Arc<dyn Bus>,
}

impl Dl645Session {
    /// Create an attempt session from a connected protocol session.
    #[inline]
    pub fn new(handle: Arc<Dl645Handle>, proto_session: Arc<dyn Bus>) -> Self {
        Self {
            handle,
            proto_session,
        }
    }
}

#[async_trait::async_trait]
impl Session for Dl645Session {
    type Handle = Dl645Handle;
    type Error = DriverError;

    #[inline]
    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }

    async fn init(&mut self, ctx: &SessionContext) -> Result<(), Self::Error> {
        // Inject reconnect handle for data-plane best-effort requests.
        self.handle.set_reconnect(ctx.reconnect.clone());
        // Publish the protocol session.
        self.handle.attach_session(Arc::clone(&self.proto_session));
        Ok(())
    }

    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, Self::Error> {
        ctx.cancel.cancelled().await;
        Ok(RunOutcome::Disconnected)
    }

    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.handle.detach_session();
        self.proto_session
            .close()
            .await
            .map_err(|error| DriverError::ShutdownIncomplete {
                reason: error.to_string(),
            })
    }
}
