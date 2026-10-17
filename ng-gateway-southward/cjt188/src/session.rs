//! CJ/T 188 supervised session implementation.
//!
//! CJ/T 188 is request/response over an already-connected transport. There is no
//! separate handshake actor like S7, so we treat the session as Ready immediately
//! after `Connector::connect()` succeeds.
//!
//! Reconnect requests are issued from the data-plane (`Cjt188Handle`) via the
//! injected `ReconnectHandle`, and the supervisor loop will cancel the attempt.

use super::{bus::Bus, handle::Cjt188Handle};
use ng_gateway_sdk::{
    error::DriverError,
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use std::sync::Arc;

/// CJ/T 188 attempt session.
pub struct Cjt188Session {
    handle: Arc<Cjt188Handle>,
    proto_session: Arc<dyn Bus>,
}

impl Cjt188Session {
    /// Create an attempt session from a connected protocol session.
    pub fn new(handle: Arc<Cjt188Handle>, proto_session: Arc<dyn Bus>) -> Self {
        Self {
            handle,
            proto_session,
        }
    }
}

#[async_trait::async_trait]
impl Session for Cjt188Session {
    type Handle = Cjt188Handle;
    type Error = DriverError;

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
