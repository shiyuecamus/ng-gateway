//! OPC UA supervised session implementation.
//!
//! This session drives the `opcua_client::SessionEventLoop` and publishes a live
//! `opcua_client::Session` into `OpcUaHandle` for data-plane reads/writes.
//!
//! `Session::init()` waits until the underlying event loop reports the first active state,
//! then probes server capabilities and (optionally) starts subscription management.

use super::{
    capacity::probe_capacity, connector::MeteredTcpConnector, handle::OpcUaHandle,
    node_ref::namespace_map, task::OwnedTask,
};
use futures::{pin_mut, StreamExt};
use ng_gateway_runtime::admission::future::AdmittedFuture;
use ng_gateway_sdk::{
    error::DriverError,
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use opcua_client::{
    services::Read, Session as UaSession, SessionActivity, SessionEventLoop, SessionPollResult,
    SubscriptionActivity, UARequest,
};
use opcua_types::{
    admission::shared::SharedDecoded, constants, ReadValueId, StatusCode, TimestampsToReturn,
    VariableId, Variant,
};
use std::{sync::Arc, time::Instant};
use tracing::Instrument;

mod loop_status;
use loop_status::{LoopPublisher, LoopStatus};
use tokio::time;

/// Retire only this exact attempt after the actual stream/future has stopped.
struct LoopOwner {
    publisher: LoopPublisher,
    handle: Arc<OpcUaHandle>,
    session: SharedDecoded<UaSession>,
}
impl Drop for LoopOwner {
    fn drop(&mut self) {
        self.handle.detach_session(&self.session);
        self.session.disable_reconnects();
    }
}

/// OPC UA attempt session.
pub struct OpcUaSession {
    handle: Arc<OpcUaHandle>,
    session: SharedDecoded<UaSession>,
    ev: Option<SessionEventLoop<MeteredTcpConnector>>,
    status: Option<SharedDecoded<LoopStatus>>,
    io: Option<OwnedTask>,
    /// One unchanged budget from discovery through complete subscription setup.
    initialization_deadline: Instant,
}

impl OpcUaSession {
    pub(crate) fn new(
        handle: Arc<OpcUaHandle>,
        session: SharedDecoded<UaSession>,
        ev: SessionEventLoop<MeteredTcpConnector>,
        initialization_deadline: Instant,
    ) -> Self {
        Self {
            handle,
            session,
            ev: Some(ev),
            status: None,
            io: None,
            initialization_deadline,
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

        let budget = self
            .session
            .encoding_context()
            .read()
            .allocation_budget()
            .clone();
        let status = LoopStatus::new(&budget).map_err(|error| {
            DriverError::SessionError(format!("OPC UA loop status admission failed: {error}"))
        })?;
        let owner = LoopOwner {
            publisher: LoopPublisher {
                status: status.clone(),
            },
            handle: Arc::clone(&self.handle),
            session: self.session.clone(),
        };
        let io_cancel = ctx.cancel.child_token();
        let cancel = io_cancel.clone();

        // Spawn the event loop driver task (attempt-scoped).
        //
        // IMPORTANT:
        // Preserve the current tracing span (contains `channel_id`) for the spawned task,
        // so per-channel dynamic log level overrides can work reliably.
        let body = AdmittedFuture::new(&budget, move || {
            async move {
                let loop_owner = owner;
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
                                loop_owner.publisher.status.publish_active();
                            }
                            SessionPollResult::SessionActivity(act) => {
                                if matches!(act, SessionActivity::KeepAliveSucceeded) {
                                    loop_owner.publisher.status.publish_active();
                                }
                            }
                            SessionPollResult::ConnectionLost(code) => {
                                tracing::warn!(status = code.bits(), %code, "OPC UA native connection failed");
                                loop_owner.publisher.status.fail(code);
                                break;
                            }
                            SessionPollResult::Subscription(SubscriptionActivity::FatalFailure(code)) => {
                                tracing::warn!(status = code.bits(), %code, "OPC UA subscription publication failed");
                                loop_owner.publisher.status.fail(code);
                                break;
                            }
                            _ => {}
                        },
                        Err(code) => {
                            tracing::warn!(status = code.bits(), %code, "OPC UA native stream failed");
                            loop_owner.publisher.status.fail(code);
                            break;
                        }
                    }
                }

                // The stream is declared after owner: its actual I/O retires before publication.
            }
            .in_current_span()
        })
        .ok_or_else(|| DriverError::ResourceExhausted {
            resource: "OPC UA native loop future storage".into(),
        })?;
        let task = tokio::spawn(body);

        self.io = Some(OwnedTask::new(task, io_cancel, "OPC UA native event loop"));

        let deadline = self.initialization_deadline;
        let initialized = async {
            status.wait_first_active(&ctx.cancel).await?;
            load_namespace_map(&self.session, deadline).await?;
            let snapshot = self.handle.resolve_session_nodes(&self.session)?;
            let capacity = probe_capacity(&self.session, deadline).await;
            let mut effective = constants::MAX_ARRAY_LENGTH.max(1);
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
            status.wait_first_active(&ctx.cancel).await?;
            if Instant::now() >= deadline {
                return Err(DriverError::SessionError(
                    "OPC UA initialization deadline expired".into(),
                ));
            }
            self.handle.attach_session(self.session.clone());
            self.status = Some(status);
            Ok(())
        };
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(DriverError::ServiceUnavailable),
            _ = time::sleep_until(deadline.into()) => Err(DriverError::SessionError(
                "OPC UA initialization deadline expired".into(),
            )),
            result = initialized => result,
        }
    }

    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, Self::Error> {
        let status = self.status.as_ref().ok_or_else(|| {
            DriverError::SessionError(
                "OPC UA initialization did not create its lifecycle status".into(),
            )
        })?;
        status.wait_end(&ctx.cancel).await
    }

    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.handle.detach_session(&self.session);
        self.session.disable_reconnects();
        let io_result = match self.io.as_mut() {
            Some(task) => task.shutdown().await,
            None => Ok(()),
        };
        // Callbacks and subscription state belong to this native event loop;
        // there is no second actor that can outlive the observed native join.
        self.ev = None;
        if io_result.is_ok() {
            self.session.retire_server_session();
        }
        io_result
    }
}

/// Validate the product URI profile before publishing under the original identity and deadline.
pub(crate) async fn load_namespace_map(
    session: &UaSession,
    deadline: Instant,
) -> Result<(), DriverError> {
    let identity = session.server_session().ok_or_else(|| {
        DriverError::SessionError("OPC UA namespace admission has no live identity".into())
    })?;
    let budget = session
        .encoding_context()
        .read()
        .allocation_budget()
        .clone();
    let response = Read::new(session)
        .nodes_to_read(vec![ReadValueId::new_value(
            VariableId::ServerNamespaceArray.into(),
        )])
        .timestamps_to_return(TimestampsToReturn::Neither)
        .max_age(0.0)
        .deadline(deadline)
        .send(session.channel())
        .await
        .map_err(|status| {
            DriverError::SessionError(format!("OPC UA NamespaceArray read failed: {status}"))
        })?;
    let results = response.results.as_ref().ok_or_else(|| {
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
    let namespaces = namespace_map(array, &budget)?;
    session
        .channel()
        .install_namespaces(&identity, namespaces, deadline)
        .map_err(|error| {
            DriverError::SessionError(format!("OPC UA namespace publication failed: {error}"))
        })
}
