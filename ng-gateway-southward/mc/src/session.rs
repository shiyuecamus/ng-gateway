//! MC supervised session implementation.
//!
//! This session owns the attempt-scoped protocol resources:
//! - connected transports (via `create_with_stream`)
//! - protocol IO drivers spawned by `ConnectionTask`
//!
//! It attaches a session pool into `McHandle` once all connections are Ready.

use crate::{
    connection::{Connection, ConnectionLifecycle, ConnectionTask},
    handle::{McHandle, McSessionPool},
};
use futures::{stream::FuturesUnordered, StreamExt};
use ng_gateway_sdk::{
    error::DriverError,
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use std::sync::Arc;
use tokio::task::JoinHandle;

/// MC attempt session with a pool of protocol connections.
pub struct McSession {
    shutdown_error: Option<String>,
    handle: Arc<McHandle>,
    proto_sessions: Vec<Arc<Connection>>,
    event_loops: Vec<Option<ConnectionTask>>,
    io_tasks: Vec<Option<JoinHandle<()>>>,
}

impl McSession {
    /// Create an attempt session from connected protocol primitives.
    ///
    /// For a pool of size N, pass N proto_sessions and N event_loops.
    pub fn new(
        handle: Arc<McHandle>,
        proto_sessions: Vec<Arc<Connection>>,
        event_loops: Vec<ConnectionTask>,
    ) -> Result<Self, DriverError> {
        if proto_sessions.is_empty() || proto_sessions.len() != event_loops.len() {
            return Err(DriverError::ConfigurationError(
                "MC pool owner cardinality is invalid".into(),
            ));
        }
        Ok(Self {
            shutdown_error: None,
            handle,
            proto_sessions,
            event_loops: event_loops.into_iter().map(Some).collect(),
            io_tasks: Vec::new(),
        })
    }
}

#[async_trait::async_trait]
impl Session for McSession {
    type Handle = McHandle;
    type Error = DriverError;

    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }

    async fn init(&mut self, ctx: &SessionContext) -> Result<(), Self::Error> {
        // Start all protocol IO drivers.
        for ev in self.event_loops.iter_mut() {
            if let Some(ev) = ev.take() {
                self.io_tasks.push(Some(ev.spawn()));
            }
        }

        // Wait for all protocol sessions to become Active.
        for session in &self.proto_sessions {
            let active = tokio::select! {
                _ = ctx.cancel.cancelled() => false,
                ok = session.wait_for_active() => ok,
            };
            if !active {
                return Err(DriverError::SessionError(
                    "mc protocol session did not become Active".to_string(),
                ));
            }
        }

        // Publish pool to data-plane handle.
        let pool = McSessionPool::new(self.proto_sessions.iter().map(Arc::clone).collect())?;
        self.handle.attach_pool(Arc::new(pool));
        Ok(())
    }

    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, Self::Error> {
        let mut watchers = self
            .proto_sessions
            .iter()
            .map(|session| {
                let mut lifecycle = session.lifecycle();
                async move {
                    lifecycle
                        .wait_for(|state| {
                            matches!(
                                state,
                                ConnectionLifecycle::Closed | ConnectionLifecycle::Failed
                            )
                        })
                        .await
                        .is_ok()
                }
            })
            .collect::<FuturesUnordered<_>>();
        tokio::select! {
            _ = ctx.cancel.cancelled() => Ok(RunOutcome::Disconnected),
            _ = watchers.next() => Ok(RunOutcome::ReconnectRequested(Arc::from("MC association ended"))),
        }
    }
    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.handle.detach_pool();
        for session in &self.proto_sessions {
            session.shutdown();
        }
        for task in &mut self.io_tasks {
            if let Some(join) = task.as_mut() {
                if let Err(error) = join.await {
                    self.shutdown_error = Some(format!("MC IO owner failed: {error}"));
                }
                *task = None;
            }
        }
        self.event_loops.clear();
        match &self.shutdown_error {
            Some(reason) => Err(DriverError::ShutdownIncomplete {
                reason: reason.clone(),
            }),
            None => Ok(()),
        }
    }
}
