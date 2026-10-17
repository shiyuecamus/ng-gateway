//! OPC UA supervised session implementation.
//!
//! This session drives the `opcua::client::SessionEventLoop` and publishes a live
//! `opcua::client::Session` into `OpcUaHandle` for data-plane reads/writes.
//!
//! `Session::init()` waits until the underlying event loop reports the first active state,
//! then probes server capabilities and (optionally) starts subscription management.

use super::{
    capacity::probe_capacity, connector::MeteredTcpConnector, handle::OpcUaHandle,
    node_ref::namespace_map, task::OwnedTask,
};
use futures::{pin_mut, StreamExt};
use ng_gateway_sdk::{
    error::DriverError,
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use opcua::{
    client::{Session as UaSession, SessionActivity, SessionEventLoop, SessionPollResult},
    types::{NamespaceMap, ReadValueId, StatusCode, TimestampsToReturn, VariableId, Variant},
};
use opcua_client::{services::Read, UARequest};
use std::{sync::Arc, time::Instant};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

#[derive(Debug, Clone)]
enum LoopEvent {
    Initializing,
    Active,
    ConnectionLost,
    Error,
}

/// OPC UA attempt session.
pub struct OpcUaSession {
    handle: Arc<OpcUaHandle>,
    session: Arc<UaSession>,
    ev: Option<SessionEventLoop<MeteredTcpConnector>>,
    rx: Option<watch::Receiver<LoopEvent>>,
    io: Option<OwnedTask>,
    /// One unchanged budget from discovery through complete subscription setup.
    initialization_deadline: Instant,
}

impl OpcUaSession {
    pub(crate) fn new(
        handle: Arc<OpcUaHandle>,
        session: Arc<UaSession>,
        ev: SessionEventLoop<MeteredTcpConnector>,
        initialization_deadline: Instant,
    ) -> Self {
        Self {
            handle,
            session,
            ev: Some(ev),
            rx: None,
            io: None,
            initialization_deadline,
        }
    }

    async fn wait_first_active(
        rx: &mut watch::Receiver<LoopEvent>,
        cancel: &CancellationToken,
    ) -> Result<(), DriverError> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(DriverError::ServiceUnavailable),
            state = rx.wait_for(|state| !matches!(state, LoopEvent::Initializing)) => match state {
                Ok(state) if matches!(*state, LoopEvent::Active) => Ok(()),
                _ => Err(DriverError::SessionError("OPC UA session did not become active".into())),
            },
        }
    }
}

#[async_trait::async_trait]
impl Session for OpcUaSession {
    type Handle = OpcUaHandle;
    type Error = DriverError;

    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }

    async fn init(&mut self, ctx: &SessionContext) -> Result<(), Self::Error> {
        self.handle.set_reconnect(ctx.reconnect.clone());

        let ev = self.ev.take().ok_or(DriverError::SessionError(
            "OPC UA event loop already taken".to_string(),
        ))?;

        let (tx, mut rx) = watch::channel(LoopEvent::Initializing);
        let io_cancel = ctx.cancel.child_token();
        let cancel = io_cancel.clone();
        let session = Arc::clone(&self.session);
        let handle = Arc::clone(&self.handle);

        // Spawn the event loop driver task (attempt-scoped).
        //
        // IMPORTANT:
        // Preserve the current tracing span (contains `channel_id`) for the spawned task,
        // so per-channel dynamic log level overrides can work reliably.
        let task = tokio::spawn(
            async move {
                let stream = ev.enter();
                pin_mut!(stream);
                while let Some(item) = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    v = stream.next() => v,
                } {
                    match item {
                        Ok(poll) => match poll {
                            SessionPollResult::Reconnected(_) => {
                                tx.send_replace(LoopEvent::Active);
                            }
                            SessionPollResult::SessionActivity(act) => {
                                if matches!(act, SessionActivity::KeepAliveSucceeded) {
                                    tx.send_replace(LoopEvent::Active);
                                }
                            }
                            SessionPollResult::ConnectionLost(_) => {
                                tx.send_replace(LoopEvent::ConnectionLost);
                                break;
                            }
                            _ => {}
                        },
                        Err(_) => {
                            tx.send_replace(LoopEvent::Error);
                            break;
                        }
                    }
                }

                // On cancellation or termination: detach session from handle.
                handle.detach_session();

                // Dropping the owned event stream drops its exact native transport.
                // Never enqueue a graceful close after cancellation: it may flush
                // an interrupted command and there is no remaining poll owner.
                session.disable_reconnects();
            }
            .in_current_span(),
        );

        self.io = Some(OwnedTask::new(task, io_cancel, "OPC UA native event loop"));

        let deadline = self.initialization_deadline;
        let initialized = async {
            Self::wait_first_active(&mut rx, &ctx.cancel).await?;
            let namespaces = load_namespace_map(&self.session, deadline).await?;
            self.session.set_namespaces(namespaces);
            let snapshot = self.handle.resolve_session_nodes(&self.session)?;
            let capacity = probe_capacity(&self.session, deadline).await;
            let mut effective = opcua::types::constants::MAX_ARRAY_LENGTH.max(1);
            if let Some(limit) = capacity.read.max_nodes_per_read {
                effective = effective.min(limit as usize);
            }
            if let Some(limit) = capacity.read.max_array_length {
                effective = effective.min(limit as usize);
            }
            self.handle.set_read_chunk_size(effective.max(1));
            self.handle
                .initialize_subscriptions(
                    &self.session,
                    snapshot,
                    &capacity.subscription,
                    deadline,
                    ctx.reconnect.clone(),
                )
                .await?;
            if Instant::now() >= deadline {
                return Err(DriverError::SessionError(
                    "OPC UA initialization deadline expired".into(),
                ));
            }
            self.handle.attach_session(Arc::clone(&self.session));
            self.rx = Some(rx);
            Ok(())
        };
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(DriverError::ServiceUnavailable),
            _ = tokio::time::sleep_until(deadline.into()) => Err(DriverError::SessionError(
                "OPC UA initialization deadline expired".into(),
            )),
            result = initialized => result,
        }
    }

    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, Self::Error> {
        let rx = self.rx.as_mut().ok_or_else(|| {
            DriverError::SessionError(
                "OPC UA initialization did not create its lifecycle receiver".into(),
            )
        })?;
        loop {
            if matches!(*rx.borrow(), LoopEvent::ConnectionLost | LoopEvent::Error) {
                return Ok(RunOutcome::ReconnectRequested(Arc::from(
                    "opcua event loop ended",
                )));
            }
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Ok(RunOutcome::Disconnected),
                event = rx.changed() => if event.is_err() { return Ok(RunOutcome::Disconnected); },
            }
        }
    }

    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.handle.detach_session();
        self.session.disable_reconnects();
        let io_result = match self.io.as_mut() {
            Some(task) => task.shutdown().await,
            None => Ok(()),
        };
        // Callbacks and subscription state belong to this native event loop;
        // there is no second actor that can outlive the observed native join.
        self.ev = None;
        io_result
    }
}

/// Do not use the native convenience function: it indexes result[0] and lets
/// NamespaceMap collapse duplicate URIs before the caller can validate them.
async fn load_namespace_map(
    session: &UaSession,
    deadline: Instant,
) -> Result<NamespaceMap, DriverError> {
    let response = Read::new(session)
        .nodes_to_read(vec![ReadValueId::new_value(
            VariableId::Server_NamespaceArray.into(),
        )])
        .timestamps_to_return(TimestampsToReturn::Neither)
        .max_age(0.0)
        .deadline(deadline)
        .send(session.channel())
        .await
        .map_err(|status| {
            DriverError::SessionError(format!("OPC UA NamespaceArray read failed: {status}"))
        })?;
    let results = response.results.ok_or_else(|| {
        DriverError::SessionError("OPC UA NamespaceArray response omitted its result".into())
    })?;
    if results.len() != 1 {
        return Err(DriverError::SessionError(
            "OPC UA NamespaceArray response count is not one".into(),
        ));
    }
    let result = &results[0];
    if !result.status.unwrap_or(StatusCode::Good).is_good() {
        return Err(DriverError::SessionError(
            "OPC UA NamespaceArray is not good quality".into(),
        ));
    }
    let Some(Variant::Array(array)) = &result.value else {
        return Err(DriverError::SessionError(
            "OPC UA NamespaceArray is not an array".into(),
        ));
    };
    namespace_map(array)
}
