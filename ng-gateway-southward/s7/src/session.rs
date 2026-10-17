//! S7 supervised session implementation.
//!
//! This session owns the attempt-scoped protocol resources:
//! - connected transport (via `create_with_stream`)
//! - protocol IO driver spawned by `ConnectionTask`
//!
//! It attaches the protocol session into `S7Handle` once Ready.

use super::{
    connection::{Connection, ConnectionLifecycle, ConnectionTask},
    handle::S7Handle,
};
use ng_gateway_sdk::{
    error::DriverError,
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use std::sync::Arc;

/// S7 attempt session.
pub struct S7Session {
    shutdown_error: Option<String>,
    handle: Arc<S7Handle>,
    proto_session: Arc<Connection>,
    event_loop: Option<ConnectionTask>,
    io_task: Option<tokio::task::JoinHandle<()>>,
}

impl S7Session {
    /// Create an attempt session from connected protocol primitives.
    #[inline]
    pub fn new(
        handle: Arc<S7Handle>,
        proto_session: Arc<Connection>,
        event_loop: ConnectionTask,
    ) -> Self {
        Self {
            shutdown_error: None,
            handle,
            proto_session,
            event_loop: Some(event_loop),
            io_task: None,
        }
    }
}

#[async_trait::async_trait]
impl Session for S7Session {
    type Handle = S7Handle;
    type Error = DriverError;

    #[inline]
    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }

    async fn init(&mut self, ctx: &SessionContext) -> Result<(), Self::Error> {
        // Start protocol IO driver.
        let ev = self.event_loop.take().ok_or(DriverError::ExecutionError(
            "s7 event_loop consumed".to_string(),
        ))?;
        self.io_task = Some(ev.spawn());

        // Wait for the protocol session to become Active.
        let active = tokio::select! {
            _ = ctx.cancel.cancelled() => false,
            ok = self.proto_session.wait_for_active() => ok,
        };
        if !active {
            return Err(DriverError::SessionError(
                "s7 protocol session did not become Active".to_string(),
            ));
        }

        // Publish data-plane handle.
        self.handle.attach_session(Arc::clone(&self.proto_session));
        Ok(())
    }

    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, Self::Error> {
        let mut lifecycle_rx = self.proto_session.lifecycle();
        loop {
            tokio::select! {
                _ = ctx.cancel.cancelled() => {
                            return Ok(RunOutcome::Disconnected);
                }
                res = lifecycle_rx.changed() => {
                    if res.is_err() {
                                        return Ok(RunOutcome::Disconnected);
                    }
                    let state = *lifecycle_rx.borrow();
                    match state {
                        | ConnectionLifecycle::Closed
                        | ConnectionLifecycle::Failed => {
                                                    return Ok(RunOutcome::ReconnectRequested(Arc::<str>::from(
                                "s7 protocol session ended",
                            )));
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.handle.detach_session();
        self.proto_session.shutdown().await;
        if let Some(task) = self.io_task.as_mut() {
            if let Err(error) = task.await {
                self.shutdown_error = Some(format!("S7 IO owner failed: {error}"));
            }
            self.io_task = None;
        }
        self.event_loop = None;
        match &self.shutdown_error {
            Some(reason) => Err(DriverError::ShutdownIncomplete {
                reason: reason.clone(),
            }),
            None => Ok(()),
        }
    }
}
