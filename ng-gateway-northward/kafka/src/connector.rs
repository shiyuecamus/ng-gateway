//! Kafka supervised connector implementation.
//!
//! This module provides the final-form integration for Kafka:
//! - `KafkaConnector`: implements SDK `Connector` and is constructed via `KafkaConnector::new(ctx)`.
//! - `connect()`: creates a Kafka producer and returns a `KafkaSession`.
//!
//! Notes:
//! - Connection governance (retry/backoff/state publication/handle publish) is handled by SDK
//!   `SupervisorLoop`.
//! - `new(ctx)` starts no I/O. The producer starts at connect under the native
//!   join owner, which is moved into the session for shutdown.

use super::{
    config::KafkaPluginConfig,
    consumer::ConsumerPlan,
    error::classify,
    handle::KafkaHandle,
    producer::{build_producer_config, ProducerOwner},
    session::{KafkaSession, KafkaSessionArgs},
};
use ng_gateway_northward_codec::{
    downlink::{DownlinkKind, DownlinkRouteTable},
    payload::{
        compiled::{CompiledUplinkPlan, UplinkRouteSpec, UplinkRoutesSpec},
        UplinkEventKind,
    },
};
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_runtime::admission::ByteBudget;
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

use std::{path::Path, sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tracing::warn;

/// Kafka supervised connector (constructed from init context, no I/O).
#[derive(Clone)]
pub struct KafkaConnector {
    installation_root: InstallationRoot,
    config: Arc<KafkaPluginConfig>,
    app_id: i32,
    app_name: String,
    runtime: Arc<dyn NorthwardRuntimeApi>,
    events_tx: NorthwardEventSender,
    original: ByteBudget,
    retry_policy: RetryPolicy,
    uplink: Arc<CompiledUplinkPlan>,
    downlink: Option<ConsumerPlan>,
}

impl KafkaConnector {
    /// Create the connector from init context (no I/O).
    pub fn from_init(ctx: NorthwardInitContext) -> NorthwardResult<Self> {
        let config = ctx
            .config
            .downcast_arc::<KafkaPluginConfig>()
            .map_err(|_| NorthwardError::ConfigurationError {
                message: "Failed to downcast to KafkaPluginConfig".to_string(),
            })?;

        config.validate()?;
        let routes = &config.downlink;
        let downlink = DownlinkRouteTable::compile(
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
        )?
        .map(|table| ConsumerPlan {
            routes: table,
            headers: routes.header_limits,
        });
        let original = native_budget(&ctx.allocation_budget)
            .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;
        let uplink = CompiledUplinkPlan::compile(
            ctx.app_id,
            &ctx.app_name,
            "kafka",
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
            app_id: ctx.app_id,
            app_name: ctx.app_name,
            runtime: ctx.runtime,
            events_tx: ctx.events_tx,
            original,
            retry_policy: ctx.retry_policy,
            uplink,
            downlink,
        })
    }
}

#[async_trait::async_trait]
impl Connector for KafkaConnector {
    type InitContext = NorthwardInitContext;
    type Handle = KafkaHandle;
    type Session = KafkaSession;

    fn plugin_capabilities() -> &'static [Definition] {
        const REGISTRY: &[Definition] = &[Sink::Kafka.definition()];
        REGISTRY
    }

    async fn invoke_capability(
        &self,
        id: &str,
        body: bytes::Bytes,
        context: Context,
    ) -> NorthwardResult<Reply> {
        if id != Sink::Kafka.id() {
            return Err(NorthwardError::CapabilityNotSupported {
                capability_id: id.to_string(),
            });
        }
        context.check()?;
        let request = Request::decode(&body, Sink::Kafka, self.app_id)?;
        let observed = crate::readback::read(&self.config.connection, request, &context).await?;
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
        // Attempt-scoped bounded queue for send-path side effects.
        // Keep this bounded to apply backpressure and avoid unbounded memory growth.
        const MAX_OUTBOUND_QUEUE_CAPACITY: u32 = 1_000_000;
        let mut outbound_capacity = self.config.uplink.outbound_queue_capacity;
        if outbound_capacity == 0 {
            outbound_capacity = 1;
        }
        if outbound_capacity > MAX_OUTBOUND_QUEUE_CAPACITY {
            warn!(
                app_id = self.app_id,
                configured = outbound_capacity,
                capped = MAX_OUTBOUND_QUEUE_CAPACITY,
                "kafka outbound queue capacity too large, capping"
            );
            outbound_capacity = MAX_OUTBOUND_QUEUE_CAPACITY;
        }
        let (outbound_tx, outbound_rx) = mpsc::channel(outbound_capacity as usize);
        // This per-session connection is also transferred into the consumer.
        let mut connection = self.config.connection.clone();
        if let Some(tls) = connection.security.tls.as_mut() {
            for path in [
                &mut tls.ca_location,
                &mut tls.certificate_location,
                &mut tls.key_location,
            ]
            .into_iter()
            .flatten()
            {
                if !Path::new(path.as_str()).is_absolute() {
                    let resolved = self.installation_root.resolve(path.as_str());
                    *path = resolved.into_os_string().into_string().map_err(|_| {
                        NorthwardError::ConfigurationError {
                            message: "librdkafka requires UTF-8 TLS filenames".into(),
                        }
                    })?;
                }
            }
        }
        let producer_config = &self.config.uplink.producer;
        let producer = ProducerOwner::start(
            &self.original,
            self.app_id,
            build_producer_config(self.app_id, &connection, producer_config),
            outbound_rx,
            Duration::from_millis(producer_config.close_timeout_ms),
            &ctx,
        )
        .await?;

        Ok(KafkaSession::new(KafkaSessionArgs {
            handle: Arc::new(KafkaHandle::new(
                Arc::clone(&self.uplink),
                self.app_id,
                self.app_name.clone(),
                Arc::clone(&self.runtime),
                outbound_tx,
                Cancellation::from(&ctx.cancel),
                self.original.clone(),
            )),
            producer,
            cancel: ctx.cancel.clone(),
            conn: connection,
            downlink: self.downlink.clone(),
            events_tx: self.events_tx.clone(),
            original: self.original.clone(),
            retry_policy: self.retry_policy,
            app_id: self.app_id,
        }))
    }

    fn classify_error(
        &self,
        _phase: FailurePhase,
        err: &<Self::Session as Session>::Error,
    ) -> FailureKind {
        classify(err)
    }
}
