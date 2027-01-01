//! Pulsar supervised connector implementation.
//!
//! This module provides the final-form integration for Pulsar:
//! - `PulsarConnector`: implements SDK `Connector` and is constructed via `PulsarConnector::new(ctx)`.
//! - `connect()`: creates a Pulsar client + producer and returns a `PulsarSession`.
//!
//! Notes:
//! - Connection governance (retry/backoff/state publication/handle publish) is handled by SDK
//!   `SupervisorLoop`.
//! - `new(ctx)` performs no I/O and starts no tasks. The connector retains native work
//!   from the start of `connect`, including failed construction; Session shutdown and
//!   Connector shutdown join that same work scope before a replacement attempt.

use super::{
    attempt::PulsarAttempt,
    config::PulsarPluginConfig,
    handle::PulsarHandle,
    session::{PulsarSession, PulsarSessionArgs},
};
use crate::{config::SubscriptionLimits, readback};
use bytes::Bytes;
use ng_gateway_northward_codec::{
    downlink::{DownlinkKind, DownlinkRouteTable},
    payload::{
        compiled::{CompiledUplinkPlan, UplinkRouteSpec, UplinkRoutesSpec},
        UplinkEventKind,
    },
};
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use ng_gateway_sdk::{
    cancellation::Cancellation,
    capability::{Context, Definition, Reply},
    delivery::readback::{Request, Sink},
    error::{NorthwardError, NorthwardResult},
    installation::InstallationRoot,
    northward::{
        event_ingress::NorthwardEventSender, runtime_api::NorthwardRuntimeApi, NorthwardInitContext,
    },
    retry::RetryPolicy,
    supervision::{
        protocol::{Connector, Session, SessionContext},
        state::{FailureKind, FailurePhase},
    },
};
use pulsar::ConsumerMessageLimits;

use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};

/// Pulsar supervised connector (constructed from init context, no I/O).
#[derive(Clone)]
pub struct PulsarConnector {
    installation_root: InstallationRoot,
    config: Arc<PulsarPluginConfig>,
    /// Original SDK domain, never a numerically equivalent replacement root.
    allocation_budget: ByteBudget,
    /// Retain real work even when connection construction fails before Session exists.
    pub(crate) attempt: Shared<Mutex<Option<Shared<PulsarAttempt>>>>,
    app_id: i32,
    app_name: String,
    runtime: Arc<dyn NorthwardRuntimeApi>,
    events_tx: NorthwardEventSender,
    retry_policy: RetryPolicy,
    uplink: Arc<CompiledUplinkPlan>,
    downlink_routes: Option<Arc<DownlinkRouteTable>>,
}

impl PulsarConnector {
    /// Create the connector from init context (no I/O).
    pub fn from_init(ctx: NorthwardInitContext) -> NorthwardResult<Self> {
        let config = ctx
            .config
            .downcast_arc::<PulsarPluginConfig>()
            .map_err(|_| NorthwardError::ConfigurationError {
                message: "Failed to downcast to PulsarPluginConfig".to_string(),
            })?;

        config.validate()?;
        let routes = &config.downlink;
        let downlink_routes = DownlinkRouteTable::compile(
            routes.enabled,
            &[
                (DownlinkKind::WritePoint, &routes.write_point),
                (DownlinkKind::CommandReceived, &routes.command_received),
                (
                    DownlinkKind::RpcResponseReceived,
                    &routes.rpc_response_received,
                ),
            ],
            &ctx.allocation_budget,
        )?;
        let allocation_budget = native_budget(&ctx.allocation_budget)
            .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;
        let uplink = CompiledUplinkPlan::compile(
            ctx.app_id,
            &ctx.app_name,
            "pulsar",
            UplinkRoutesSpec {
                enabled: config.uplink.enabled,
                device_connected: UplinkRouteSpec {
                    enabled: config.uplink.device_connected.enabled,
                    event_kind: UplinkEventKind::DeviceConnected,
                    topic: config.uplink.device_connected.topic.as_str(),
                    key: config.uplink.device_connected.key.as_str(),
                    payload: &config.uplink.device_connected.payload,
                },
                device_disconnected: UplinkRouteSpec {
                    enabled: config.uplink.device_disconnected.enabled,
                    event_kind: UplinkEventKind::DeviceDisconnected,
                    topic: config.uplink.device_disconnected.topic.as_str(),
                    key: config.uplink.device_disconnected.key.as_str(),
                    payload: &config.uplink.device_disconnected.payload,
                },
                telemetry: UplinkRouteSpec {
                    enabled: config.uplink.telemetry.enabled,
                    event_kind: UplinkEventKind::Telemetry,
                    topic: config.uplink.telemetry.topic.as_str(),
                    key: config.uplink.telemetry.key.as_str(),
                    payload: &config.uplink.telemetry.payload,
                },
                attributes: UplinkRouteSpec {
                    enabled: config.uplink.attributes.enabled,
                    event_kind: UplinkEventKind::Attributes,
                    topic: config.uplink.attributes.topic.as_str(),
                    key: config.uplink.attributes.key.as_str(),
                    payload: &config.uplink.attributes.payload,
                },
            },
            &ctx.allocation_budget,
        )?;

        Ok(Self {
            installation_root: ctx.installation_root,
            config,
            attempt: Shared::try_new(&allocation_budget, || Mutex::new(None)).map_err(|error| {
                NorthwardError::RuntimeError {
                    reason: format!("Pulsar connector owner admission failed: {error}"),
                }
            })?,
            allocation_budget,
            app_id: ctx.app_id,
            app_name: ctx.app_name,
            runtime: ctx.runtime,
            events_tx: ctx.events_tx,
            retry_policy: ctx.retry_policy,
            uplink,
            downlink_routes,
        })
    }
}

#[async_trait::async_trait]
impl Connector for PulsarConnector {
    type InitContext = NorthwardInitContext;
    type Handle = PulsarHandle;
    type Session = PulsarSession;

    fn plugin_capabilities() -> &'static [Definition] {
        const REGISTRY: &[Definition] = &[Sink::Pulsar.definition()];
        REGISTRY
    }

    async fn invoke_capability(
        &self,
        id: &str,
        body: Bytes,
        context: Context,
    ) -> NorthwardResult<Reply> {
        if id != Sink::Pulsar.id() {
            return Err(NorthwardError::CapabilityNotSupported {
                capability_id: id.to_string(),
            });
        }
        context.check()?;
        let request = Request::decode(&body, Sink::Pulsar, self.app_id)?;
        let observed = readback::read(
            &self.config,
            self.installation_root.path(),
            request,
            &context,
        )
        .await?;
        context.respond(&observed).map_err(Into::into)
    }

    async fn new(ctx: Self::InitContext) -> Result<Self, <Self::Session as Session>::Error>
    where
        Self: Sized,
    {
        Self::from_init(ctx)
    }

    async fn connect(
        &self,
        ctx: SessionContext,
    ) -> Result<Self::Session, <Self::Session as Session>::Error> {
        // Serialize actual lifecycle transactions; a failed predecessor stays in this slot.
        let mut owner = self.attempt.lock().await;
        if let Some(previous) = owner.as_ref() {
            previous.shutdown().await?;
        }
        let attempt = PulsarAttempt::new(
            &self.allocation_budget,
            &self.config.connection,
            ctx.cancel.child_token(),
        )
        .await?;
        *owner = Some(Shared::clone(&attempt));
        let pulsar = match attempt
            .connect(
                &self.config.connection,
                &self.config.uplink.producer,
                self.installation_root.path(),
            )
            .await
        {
            Ok(client) => client,
            Err(error) => {
                if let Err(cleanup) = attempt.shutdown().await {
                    return Err(NorthwardError::ShutdownIncomplete {
                        reason: format!("{error}; Pulsar attempt cleanup also failed: {cleanup}"),
                    });
                }
                return Err(error);
            }
        };

        // Attempt-scoped bounded queue for send-path side effects.
        let outbound_capacity = 100usize;
        let (outbound_tx, outbound_rx) = mpsc::channel(outbound_capacity);

        Ok(PulsarSession::new(PulsarSessionArgs {
            handle: Arc::new(PulsarHandle::new(
                Arc::clone(&self.uplink),
                self.app_id,
                self.app_name.clone(),
                Arc::clone(&self.runtime),
                outbound_tx,
                Cancellation::from(&attempt.cancel),
                self.allocation_budget.clone(),
            )),
            pulsar,
            attempt,
            outbound_rx,
            downlink_routes: self.downlink_routes.clone(),
            downlink_limits: ConsumerMessageLimits::try_from(&self.config.downlink)?,
            subscription_limits: SubscriptionLimits::try_from(&self.config.downlink)?,
            events_tx: self.events_tx.clone(),
            retry_policy: self.retry_policy,
            app_id: self.app_id,
        }))
    }

    /// Drain connector-owned work even when no Session could be constructed.
    async fn shutdown(&self) -> Result<(), NorthwardError> {
        if let Some(attempt) = self.attempt.lock().await.as_ref() {
            attempt.shutdown().await?;
        }
        Ok(())
    }

    fn classify_error(
        &self,
        _phase: FailurePhase,
        err: &<Self::Session as Session>::Error,
    ) -> FailureKind {
        match err {
            NorthwardError::ShutdownIncomplete { .. } => FailureKind::ShutdownIncomplete,
            NorthwardError::ConfigurationError { .. }
            | NorthwardError::AuthenticationFailed { .. }
            | NorthwardError::TlsError { .. } => FailureKind::Fatal,
            _ => FailureKind::Retryable,
        }
    }
}
