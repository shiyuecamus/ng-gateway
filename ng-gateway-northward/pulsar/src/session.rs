//! Pulsar supervised session implementation.
//!
//! This module contains the per-attempt session lifecycle driven by the SDK supervisor:
//! - `init()`: defines "Ready" (client+producer are created in `connect()`).
//! - `run()`: drives publisher (uplink) and optional downlink consumer loop.

use super::{
    attempt::PulsarAttempt,
    config::SubscriptionLimits,
    error::NativeFailure,
    executor::PulsarExecutor,
    handle::{OutboundPublish, PulsarHandle},
    producer::ProducerCache,
    subscription::DownlinkSubscription,
};
use async_trait::async_trait;
use mpsc::Receiver;
use ng_gateway_northward_codec::downlink::DownlinkRouteTable;
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::{
    delivery::{output::Output, DeliveryConfirmation, DeliveryError},
    error::NorthwardError,
    northward::event_ingress::NorthwardEventSender,
    retry::{RetryController, RetryPolicy},
    supervision::protocol::{ReconnectHandle, RunOutcome, Session, SessionContext},
};

use pulsar::{ConsumerMessageLimits, Pulsar};
use std::{sync::Arc, time::Instant};
use tokio::{runtime::Handle, sync::mpsc, task::JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

/// Pulsar supervised session for a single attempt.
pub struct PulsarSession {
    handle: Arc<PulsarHandle>,
    pulsar: Pulsar<PulsarExecutor>,
    /// Connector-retained producer state and actual session/native task handles.
    attempt: Shared<PulsarAttempt>,
    outbound_rx: Option<Receiver<OutboundPublish>>,
    downlink_routes: Option<Arc<DownlinkRouteTable>>,
    downlink_limits: ConsumerMessageLimits,
    subscription_limits: SubscriptionLimits,
    events_tx: NorthwardEventSender,
    retry_policy: RetryPolicy,
    app_id: i32,
}

/// Construction arguments for [`PulsarSession`].
///
/// This is intentionally a single struct to keep call sites readable while
/// satisfying `clippy::too_many_arguments` when building attempt-scoped sessions.
pub(crate) struct PulsarSessionArgs {
    /// Shared handle published to the SDK supervisor.
    pub handle: Arc<PulsarHandle>,
    /// Connected client created in `connect()`.
    pub pulsar: Pulsar<PulsarExecutor>,
    /// Same actual owner retained by Connector across Session exit or failed close.
    pub(crate) attempt: Shared<PulsarAttempt>,
    /// Attempt-scoped outbound publish queue.
    pub outbound_rx: Receiver<OutboundPublish>,
    /// Optional pre-built downlink routing table.
    pub downlink_routes: Option<Arc<DownlinkRouteTable>>,
    /// Same validated numeric limits for every native downlink reconnect.
    pub downlink_limits: ConsumerMessageLimits,
    /// Validated physical discovery and queue policy for this attempt.
    pub subscription_limits: SubscriptionLimits,
    /// Event bus sender for decoded downlink events.
    pub events_tx: NorthwardEventSender,
    /// Retry policy for downlink consumer self-healing loop.
    pub retry_policy: RetryPolicy,
    /// Owning application id (used for logging / identifiers).
    pub app_id: i32,
}

impl PulsarSession {
    /// Create a new attempt-scoped [`PulsarSession`].
    pub(crate) fn new(args: PulsarSessionArgs) -> Self {
        Self {
            handle: args.handle,
            pulsar: args.pulsar,
            attempt: args.attempt,
            outbound_rx: Some(args.outbound_rx),
            downlink_routes: args.downlink_routes,
            downlink_limits: args.downlink_limits,
            subscription_limits: args.subscription_limits,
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
        self.attempt
            .work
            .check()
            .map_err(|error| NorthwardError::RuntimeError {
                reason: format!("Pulsar native work admission failed: {error}"),
            })?;
        if let Some(routes) = self.downlink_routes.take() {
            let mut downlink = self.attempt.downlink.lock().await;
            let subscription = downlink.insert(DownlinkSubscription::new(
                self.app_id,
                self.pulsar.clone(),
                routes,
                self.events_tx.clone(),
                self.downlink_limits,
                self.subscription_limits,
                self.attempt.allocation_budget.clone(),
            ));
            tokio::select! {
                biased;
                _ = self.attempt.cancel.cancelled() => return Err(NorthwardError::NotConnected),
                result = subscription.initialize() => result?,
            }
        }
        Ok(())
    }

    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, Self::Error> {
        let retry = RetryController::try_from(&self.retry_policy).map_err(|error| {
            NorthwardError::ConfigurationError {
                message: error.to_string(),
            }
        })?;
        if self.attempt.cancel.is_cancelled() {
            return Ok(RunOutcome::Disconnected);
        }
        let mut outbound_rx = self
            .outbound_rx
            .take()
            .ok_or(NorthwardError::NotConnected)?;
        let attempt = Shared::clone(&self.attempt);
        let reconnect = ctx.reconnect.clone();
        let mut tasks = self.attempt.tasks.lock().await;
        tasks
            .try_spawn_on(&Handle::current(), move || {
                async move {
                    let mut producer = attempt.producer.lock().await;
                    let producer = producer.as_mut().ok_or(NorthwardError::NotConnected)?;
                    spawn_publisher_loop(
                        producer,
                        &mut outbound_rx,
                        reconnect,
                        attempt.cancel.clone(),
                    )
                    .await
                }
                .in_current_span()
            })
            .map_err(|error| NorthwardError::RuntimeError {
                reason: format!("Pulsar publisher admission failed: {error}"),
            })?;
        if self.attempt.downlink.lock().await.is_some() {
            let cancel = self.attempt.cancel.child_token();
            let attempt = Shared::clone(&self.attempt);
            tasks
                .try_spawn_on(&Handle::current(), move || {
                    async move {
                        let mut downlink = attempt.downlink.lock().await;
                        downlink
                            .as_mut()
                            .ok_or(NorthwardError::NotConnected)?
                            .run(retry, cancel)
                            .await
                    }
                    .in_current_span()
                })
                .map_err(|error| NorthwardError::RuntimeError {
                    reason: format!("Pulsar consumer admission failed: {error}"),
                })?;
        }
        let result = tokio::select! {
            _ = ctx.cancel.cancelled() => return Ok(RunOutcome::Disconnected),
            _ = self.attempt.cancel.cancelled() => return Ok(RunOutcome::Disconnected),
            _ = self.attempt.work.failed() => return Ok(RunOutcome::ReconnectRequested(Arc::from("Pulsar native task admission failed"))),
            result = tasks.join_next() => result,
        };
        match result {
            Some(Ok(Ok(()))) | None => {}
            Some(Ok(Err(error))) => self.attempt.record_failure(error.to_string())?,
            Some(Err(error)) => self
                .attempt
                .record_failure(format!("Pulsar session task owner failed: {error}"))?,
        }
        Ok(RunOutcome::ReconnectRequested(Arc::from(
            "pulsar native peer exited",
        )))
    }

    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.outbound_rx = None;
        self.attempt.shutdown().await
    }
}

async fn spawn_publisher_loop(
    producer: &mut ProducerCache<PulsarExecutor>,
    rx: &mut Receiver<OutboundPublish>,
    reconnect: ReconnectHandle,
    cancel: CancellationToken,
) -> Result<(), NorthwardError> {
    /// Bound receipt awaits to avoid unbounded task growth.
    const MAX_INFLIGHT_RECEIPTS: usize = 1024;

    let mut inflight = JoinSet::new();

    let mut owner_lost = false;
    'publisher: loop {
        if cancel.is_cancelled() {
            break;
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            Some(result)=inflight.join_next(),if !inflight.is_empty()=>{
                if result.is_err(){owner_lost=true;break;}
            }
            maybe = rx.recv() => {
                let Some(p) = maybe else { break; };

                while inflight.len() >= MAX_INFLIGHT_RECEIPTS {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            p.completion.complete(Err(DeliveryError::Disconnected));
                            break 'publisher;
                        },
                        Some(result) = inflight.join_next() => {if result.is_err(){p.completion.complete(Err(DeliveryError::Disconnected));owner_lost=true;break 'publisher;}}
                    }
                }

                if Instant::now() >= p.deadline {
                    p.completion.complete(Err(DeliveryError::TimedOut));
                    continue;
                }
                // Native creation/send admission is not cancellation safe. Keep
                // the attempt owner until it returns; stop remains pending and
                // no replacement may start while a producer might be created.
                let send = producer.send(p.deadline,&cancel,p.topic, p.msg,p.completion.observer.as_ref()).await;
                match send {
                    Ok(receipt_f) => {
                        let delivery_reconnect = reconnect.clone();
                        inflight.spawn(async move {
                            // A successful native handoff owns its own operation timeout.
                            // Do not let host cancellation or deadline drop its only witness.
                            let result=match receipt_f.await {
                                Ok(receipt)=>{
                                    if let (Some(log),Some(message))=(&p.completion.observer,receipt.message_id){
                                        log.retain(Output::Pulsar{ledger:message.ledger_id,entry:message.entry_id,
                                            partition:message.partition,batch:message.batch_index});
                                    }
                                    Ok(DeliveryConfirmation::BrokerAcknowledged)
                                }
                                Err(error)=>{
                                    let failure=DeliveryError::from(NativeFailure::from(error));
                                    if let DeliveryError::Transient(reason)=failure {
                                        let _requested=delivery_reconnect.try_request_reconnect(reason);
                                        Err(DeliveryError::OutcomeUnknown)
                                    }else{Err(failure)}
                                }
                            };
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

    rx.close();
    while let Ok(p) = rx.try_recv() {
        p.completion.complete(Err(DeliveryError::Disconnected));
    }
    while let Some(result) = inflight.join_next().await {
        owner_lost |= result.is_err();
    }
    producer.close().await?;
    if owner_lost {
        return Err(NorthwardError::RuntimeError {
            reason: "Pulsar receipt worker exited without a verdict".into(),
        });
    }
    Ok(())
}
