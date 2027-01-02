//! The SDK supervisor controls reconnects and publishes the ready session handle.

use crate::{
    attempt::{self, PulsarAttempt},
    config::{PulsarPluginConfig, SubscriptionLimits},
    handle::PulsarHandle,
    producer::ProducerCache,
    readback,
    session::PulsarSession,
    subscription::DownlinkSubscription,
};
use bytes::Bytes;
use ng_gateway_northward_codec::{
    downlink::{DownlinkKind, DownlinkRouteTable},
    payload::{
        compiled::{CompiledUplinkPlan, UplinkRouteSpec, UplinkRoutesSpec},
        UplinkEventKind,
    },
};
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
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};

/// Pulsar supervised connector (constructed from init context, no I/O).
#[derive(Clone)]
pub struct PulsarConnector {
    installation_root: InstallationRoot,
    config: Arc<PulsarPluginConfig>,
    /// Shutdown can still join the workers if the session's wait is cancelled.
    attempt: Arc<Mutex<Option<Arc<PulsarAttempt>>>>,
    app_id: i32,
    app_name: String,
    runtime: Arc<dyn NorthwardRuntimeApi>,
    events_tx: NorthwardEventSender,
    retry_policy: RetryPolicy,
    uplink: Arc<CompiledUplinkPlan>,
    downlink_routes: Option<Arc<DownlinkRouteTable>>,
}

impl PulsarConnector {
    async fn retire(slot: &mut Option<Arc<PulsarAttempt>>) -> NorthwardResult<()> {
        let Some(previous) = slot.as_ref() else {
            return Ok(());
        };
        // Keep the task owner in place if this wait is cancelled.
        let result = previous.shutdown().await;
        *slot = None;
        result
    }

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
            attempt: Arc::new(Mutex::new(None)),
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
        let mut owner = self.attempt.lock().await;
        Self::retire(&mut owner).await?;
        let cancel = ctx.cancel.child_token();
        let client = attempt::connect(
            &self.config.connection,
            self.installation_root.path(),
            &cancel,
        )
        .await?;
        let limits = SubscriptionLimits::try_from(&self.config.downlink)?;
        let downlink = self.downlink_routes.as_ref().map(|routes| {
            DownlinkSubscription::new(
                self.app_id,
                client.clone(),
                Arc::clone(routes),
                self.events_tx.clone(),
                limits,
            )
        });
        let producer = ProducerCache::new(client, self.config.uplink.producer.clone())?;
        let attempt = Arc::new(PulsarAttempt::new(cancel));
        *owner = Some(Arc::clone(&attempt));
        let (outbound_tx, outbound_rx) = mpsc::channel(100);
        let handle = Arc::new(PulsarHandle::new(
            Arc::clone(&self.uplink),
            self.app_id,
            self.app_name.clone(),
            Arc::clone(&self.runtime),
            outbound_tx,
            Cancellation::from(&attempt.cancel),
        ));
        Ok(PulsarSession::new(
            handle,
            attempt,
            producer,
            outbound_rx,
            downlink,
            self.retry_policy,
        ))
    }

    /// Drain the last session even if its supervisor stopped awaiting shutdown.
    async fn shutdown(&self) -> Result<(), NorthwardError> {
        let mut owner = self.attempt.lock().await;
        Self::retire(&mut owner).await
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
