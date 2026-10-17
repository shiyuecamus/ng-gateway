//! Pulsar supervised session implementation.
//!
//! This module contains the per-attempt session lifecycle driven by the SDK supervisor:
//! - `init()`: defines "Ready" (client+producer are created in `connect()`).
//! - `run()`: drives publisher (uplink) and optional downlink consumer loop.

use super::{
    config::{AckPolicy, FailurePolicy, PulsarAuthConfig, PulsarConnectionConfig},
    handle::{OutboundPublish, PulsarHandle},
    producer::ProducerCache,
};
use async_trait::async_trait;
use futures_util::StreamExt;
use ng_gateway_sdk::{
    delivery::{DeliveryConfirmation, DeliveryError},
    error::NorthwardError,
    northward::{
        codec::DecodeError,
        downlink::{decode_event, DownlinkMessageMeta, DownlinkRouteTable, KeyValue},
        NorthwardEvent,
    },
    retry::{RetryController, RetryDecision, RetryPolicy},
    supervision::protocol::{RunOutcome, Session, SessionContext},
};
use pulsar::{
    message::proto::command_subscribe::SubType, Authentication, ConnectionRetryOptions, Pulsar,
    TokioExecutor,
};
use std::sync::Arc;
use tokio::{sync::mpsc, task::JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn, Instrument};

/// Pulsar supervised session for a single attempt.
pub struct PulsarSession {
    handle: Arc<PulsarHandle>,
    pulsar: Pulsar<TokioExecutor>,
    producer: Option<ProducerCache>,
    outbound_rx: Option<mpsc::Receiver<OutboundPublish>>,
    publisher_task: Option<tokio::task::JoinHandle<Result<(), NorthwardError>>>,
    consumer_task: Option<tokio::task::JoinHandle<()>>,
    attempt_cancel: Option<CancellationToken>,
    shutdown_error: Option<String>,
    downlink_routes: Option<Arc<DownlinkRouteTable>>,
    events_tx: mpsc::Sender<NorthwardEvent>,
    retry_policy: RetryPolicy,
    app_id: i32,
}

/// Construction arguments for [`PulsarSession`].
///
/// This is intentionally a single struct to keep call sites readable while
/// satisfying `clippy::too_many_arguments` when building attempt-scoped sessions.
pub struct PulsarSessionArgs {
    /// Shared handle published to the SDK supervisor.
    pub handle: Arc<PulsarHandle>,
    /// Connected client created in `connect()`.
    pub pulsar: Pulsar<TokioExecutor>,
    /// Explicit cache of native topic producers owned by this attempt.
    pub producer: ProducerCache,
    /// Attempt-scoped outbound publish queue.
    pub outbound_rx: mpsc::Receiver<OutboundPublish>,
    /// Optional pre-built downlink routing table.
    pub downlink_routes: Option<Arc<DownlinkRouteTable>>,
    /// Event bus sender for decoded downlink events.
    pub events_tx: mpsc::Sender<NorthwardEvent>,
    /// Retry policy for downlink consumer self-healing loop.
    pub retry_policy: RetryPolicy,
    /// Owning application id (used for logging / identifiers).
    pub app_id: i32,
}

impl PulsarSession {
    /// Create a new attempt-scoped [`PulsarSession`].
    pub fn new(args: PulsarSessionArgs) -> Self {
        Self {
            handle: args.handle,
            pulsar: args.pulsar,
            producer: Some(args.producer),
            outbound_rx: Some(args.outbound_rx),
            publisher_task: None,
            consumer_task: None,
            attempt_cancel: None,
            shutdown_error: None,
            downlink_routes: args.downlink_routes,
            events_tx: args.events_tx,
            retry_policy: args.retry_policy,
            app_id: args.app_id,
        }
    }
}

#[async_trait]
impl Session for PulsarSession {
    type Handle = PulsarHandle;
    type Error = NorthwardError;

    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }

    async fn init(&mut self, _ctx: &SessionContext) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, Self::Error> {
        let producer = self.producer.take().ok_or(NorthwardError::NotConnected)?;
        let mut outbound_rx = self
            .outbound_rx
            .take()
            .ok_or(NorthwardError::NotConnected)?;
        self.attempt_cancel = Some(ctx.cancel.clone());
        let publisher_cancel = ctx.cancel.child_token();
        let reconnect = ctx.reconnect.clone();
        let app_id = self.app_id;
        self.publisher_task = Some(tokio::spawn(
            async move {
                let mut producer = producer;
                spawn_publisher_loop(&mut producer, &mut outbound_rx, reconnect, publisher_cancel)
                    .await
            }
            .in_current_span(),
        ));
        if let Some(routes) = self
            .downlink_routes
            .take()
            .filter(|routes| !routes.topics.is_empty())
        {
            let connection = self.pulsar.clone();
            let events_tx = self.events_tx.clone();
            let retry_policy = self.retry_policy;
            let cancel = ctx.cancel.child_token();
            self.consumer_task = Some(tokio::spawn(
                async move {
                    run_consumer_supervisor(
                        app_id,
                        connection,
                        routes,
                        events_tx,
                        retry_policy,
                        cancel,
                    )
                    .await;
                }
                .in_current_span(),
            ));
        }
        let publisher = self
            .publisher_task
            .as_mut()
            .ok_or(NorthwardError::NotConnected)?;
        let result = if let Some(consumer) = self.consumer_task.as_mut() {
            tokio::select! {
                _ = ctx.cancel.cancelled() => return Ok(RunOutcome::Disconnected),
                result = publisher => Some(result),
                result = consumer => {
                    if let Err(error) = result { self.shutdown_error = Some(format!("Pulsar consumer owner failed: {error}")); }
                    self.consumer_task = None;
                    None
                }
            }
        } else {
            tokio::select! {
                _ = ctx.cancel.cancelled() => return Ok(RunOutcome::Disconnected),
                result = publisher => Some(result),
            }
        };
        if let Some(result) = result {
            self.publisher_task = None;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self.shutdown_error = Some(error.to_string()),
                Err(error) => {
                    self.shutdown_error = Some(format!("Pulsar publisher owner failed: {error}"))
                }
            }
        }
        Ok(RunOutcome::ReconnectRequested(Arc::from(
            "pulsar native peer exited",
        )))
    }

    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        if let Some(cancel) = &self.attempt_cancel {
            cancel.cancel();
        }
        self.outbound_rx = None;
        if let Some(producer) = self.producer.take() {
            self.publisher_task = Some(tokio::spawn(async move {
                let mut producer = producer;
                producer.close().await
            }));
        }
        if let Some(task) = self.publisher_task.as_mut() {
            match task.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self.shutdown_error = Some(error.to_string()),
                Err(error) => {
                    self.shutdown_error =
                        Some(format!("Pulsar publisher cleanup owner failed: {error}"))
                }
            }
            self.publisher_task = None;
        }
        if let Some(task) = self.consumer_task.as_mut() {
            if let Err(error) = task.await {
                self.shutdown_error =
                    Some(format!("Pulsar consumer cleanup owner failed: {error}"));
            }
            self.consumer_task = None;
        }
        match &self.shutdown_error {
            Some(reason) => Err(NorthwardError::ShutdownIncomplete {
                reason: reason.clone(),
            }),
            None => Ok(()),
        }
    }
}

async fn spawn_publisher_loop(
    producer: &mut ProducerCache,
    rx: &mut mpsc::Receiver<OutboundPublish>,
    reconnect: ng_gateway_sdk::supervision::protocol::ReconnectHandle,
    cancel: CancellationToken,
) -> Result<(), NorthwardError> {
    /// Bound receipt awaits to avoid unbounded task growth.
    const MAX_INFLIGHT_RECEIPTS: usize = 1024;

    let mut inflight = JoinSet::new();

    'publisher: loop {
        if cancel.is_cancelled() {
            break;
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            maybe = rx.recv() => {
                let Some(p) = maybe else { break; };

                while inflight.len() >= MAX_INFLIGHT_RECEIPTS {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            p.completion.complete(Err(DeliveryError::Disconnected));
                            break 'publisher;
                        },
                        _ = inflight.join_next() => {}
                    }
                }

                if std::time::Instant::now() >= p.deadline {
                    p.completion.complete(Err(DeliveryError::TimedOut));
                    continue;
                }
                // Native creation/send admission is not cancellation safe. Keep
                // the attempt owner until it returns; stop remains pending and
                // no replacement may start while a producer might be created.
                let send = producer.send(p.topic, p.msg).await;
                match send {
                    Ok(receipt_f) => {
                        let cancellation = cancel.clone();
                        let delivery_reconnect = reconnect.clone();
                        inflight.spawn(async move {
                            let result = tokio::select! {
                                _ = cancellation.cancelled() => Err(DeliveryError::Disconnected),
                                _ = tokio::time::sleep_until(p.deadline.into()) => Err(DeliveryError::TimedOut),
                                result = receipt_f => match result {
                                    Ok(_) => Ok(DeliveryConfirmation::BrokerAcknowledged),
                                    Err(error) => Err(DeliveryError::Transient(error.to_string())),
                                },
                            };
                            match &result {
                                Err(DeliveryError::Transient(message)) => { let _ = delivery_reconnect.try_request_reconnect(message.clone()); }
                                Err(DeliveryError::TimedOut) => { let _ = delivery_reconnect.try_request_reconnect("native delivery deadline elapsed"); }
                                _ => {}
                            }
                            p.completion.complete(result);
                        }.in_current_span());
                    }
                    Err(error) => {
                        let message = error.to_string();
                        if matches!(&error, DeliveryError::Transient(_)) { let _ = reconnect.try_request_reconnect(message); }
                        p.completion.complete(Err(error));
                    }
                }
            }
        }
    }

    while inflight.join_next().await.is_some() {}
    producer.close().await
}

async fn run_consumer_supervisor(
    app_id: i32,
    pulsar: Pulsar<TokioExecutor>,
    routes: Arc<DownlinkRouteTable>,
    events_tx: mpsc::Sender<NorthwardEvent>,
    retry_policy: RetryPolicy,
    cancel: CancellationToken,
) {
    let mut retry = RetryController::new(&retry_policy);
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let result = tokio::select! {
            _ = cancel.cancelled() => return,
            result = run_downlink_consumer_session(
            app_id,
            pulsar.clone(),
            Arc::clone(&routes),
            events_tx.clone(),
            cancel.child_token(),
        ) => result,
        };
        match result {
            Ok(()) => {
                retry.reset();
                break;
            }
            Err(e) => {
                warn!(app_id, error=%e, "Pulsar downlink session failed");
                match retry.on_failure() {
                    RetryDecision::RetryAfter(delay) => {
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                    RetryDecision::Exhausted => break,
                }
            }
        }
    }
}

async fn run_downlink_consumer_session(
    app_id: i32,
    pulsar: Pulsar<TokioExecutor>,
    routes: Arc<DownlinkRouteTable>,
    events_tx: mpsc::Sender<NorthwardEvent>,
    cancel: CancellationToken,
) -> Result<(), String> {
    debug!(app_id, topics = ?routes.topics, "Building downlink consumer");

    let subscription_name = format!("ng-gateway-plugin-{}", app_id);
    let mut builder = pulsar
        .consumer()
        .with_subscription(subscription_name)
        .with_subscription_type(SubType::Shared);

    if !routes.topics.is_empty() {
        builder = builder.with_topics(routes.topics.as_ref());
    }

    let mut consumer = builder
        .build::<Vec<u8>>()
        .await
        .map_err(|e| format!("downlink consumer build failed: {e}"))?;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            maybe = consumer.next() => {
                let Some(item) = maybe else { break; };
                let msg = item.map_err(|e| format!("downlink consumer recv error: {e}"))?;

                let Some(route_list) = routes.by_topic.get(msg.topic.as_str()) else {
                    let _ = consumer.ack(&msg).await;
                    continue;
                };

                let Some(policy_route) = route_list.first() else {
                    let _ = consumer.ack(&msg).await;
                    continue;
                };

                // build_route_table enforces per-topic policy consistency.
                let policy = &policy_route.mapping;

                let md = msg.metadata();
                let properties: Vec<KeyValue> = md.properties.iter()
                    .map(|kv| KeyValue {
                        key: kv.key.as_str(),
                        value: kv.value.as_str(),
                    })
                    .collect();

                let meta = DownlinkMessageMeta {
                    key: md.partition_key.as_deref(),
                    properties: if properties.is_empty() { None } else { Some(&properties) },
                };

                let mut forwarded = false;
                let mut last_error: Option<DecodeError> = None;

                for route in route_list.iter() {
                    match decode_event(route, &meta, &msg.payload.data) {
                        Ok(Some(ev)) => {
                            if tokio::select! { _ = cancel.cancelled() => return Ok(()), result = events_tx.send(ev) => result.is_ok() } {
                                forwarded = true;
                                break;
                            } else {
                                last_error = Some(DecodeError::Payload("events channel closed".to_string()));
                                break;
                            }
                        }
                        Ok(None) => continue,
                        Err(e) => {
                            last_error = Some(e);
                            continue;
                        }
                    }
                }

                let ok = forwarded || last_error.is_none();
                if !ok {
                    if let Some(e) = last_error.as_ref() {
                        tracing::error!(topic=%msg.topic, error=%e, "Failed to handle downlink message");
                    }
                }

                match policy.ack_policy {
                    AckPolicy::Never => {}
                    AckPolicy::Always => {
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            _ = consumer.ack(&msg) => {}
                        }
                    }
                    AckPolicy::OnSuccess => {
                        if ok {
                            tokio::select! {
                                _ = cancel.cancelled() => break,
                                _ = consumer.ack(&msg) => {}
                            }
                        } else {
                            match policy.failure_policy {
                                FailurePolicy::Drop => {
                                    tokio::select! {
                                        _ = cancel.cancelled() => break,
                                        _ = consumer.ack(&msg) => {}
                                    }
                                }
                                FailurePolicy::Error => {
                                    tokio::select! {
                                        _ = cancel.cancelled() => break,
                                        _ = consumer.nack(&msg) => {}
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

/// Build a Pulsar client (network connection) with configured auth knobs.
pub(crate) async fn connect_pulsar_client(
    conn: &PulsarConnectionConfig,
) -> Result<Pulsar<TokioExecutor>, pulsar::Error> {
    let mut builder = Pulsar::builder(conn.service_url.as_str(), TokioExecutor);

    match &conn.auth {
        PulsarAuthConfig::None => {}
        PulsarAuthConfig::Token { token } => {
            builder = builder.with_auth(Authentication {
                name: "token".to_string(),
                data: token.clone().into_bytes(),
            });
        }
    }

    builder = builder.with_connection_retry_options(ConnectionRetryOptions::default());
    builder.build().await
}
