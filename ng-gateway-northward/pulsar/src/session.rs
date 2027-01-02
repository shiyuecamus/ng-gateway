//! One supervised uplink publisher and an optional downlink consumer.

use crate::{
    attempt::PulsarAttempt,
    error::NativeFailure,
    handle::{OutboundPublish, PulsarHandle},
    producer::ProducerCache,
    subscription::DownlinkSubscription,
};
use async_trait::async_trait;
use ng_gateway_sdk::{
    delivery::{output::Output, DeliveryCompletion, DeliveryConfirmation, DeliveryError},
    error::{NorthwardError, NorthwardResult},
    retry::{RetryController, RetryPolicy},
    supervision::protocol::{ReconnectHandle, RunOutcome, Session, SessionContext},
};
use pulsar::producer::SendFuture;
use std::{sync::Arc, time::Instant};
use tokio::{sync::mpsc::Receiver, task::JoinSet, time};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

/// A single attempt whose workers own their clients until shutdown.
pub struct PulsarSession {
    handle: Arc<PulsarHandle>,
    attempt: Arc<PulsarAttempt>,
    publisher: Option<(ProducerCache, Receiver<OutboundPublish>)>,
    downlink: Option<DownlinkSubscription>,
    retry_policy: RetryPolicy,
}

impl PulsarSession {
    /// Hold the prepared clients until the supervisor starts the session tasks.
    pub(crate) fn new(
        handle: Arc<PulsarHandle>,
        attempt: Arc<PulsarAttempt>,
        producer: ProducerCache,
        outbound_rx: Receiver<OutboundPublish>,
        downlink: Option<DownlinkSubscription>,
        retry_policy: RetryPolicy,
    ) -> Self {
        Self {
            handle,
            attempt,
            publisher: Some((producer, outbound_rx)),
            downlink,
            retry_policy,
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

    async fn init(&mut self, _ctx: &SessionContext) -> NorthwardResult<()> {
        if let Some(subscription) = &mut self.downlink {
            tokio::select! {
                biased;
                _ = self.attempt.cancel.cancelled() => return Err(NorthwardError::NotConnected),
                result = subscription.initialize() => result?,
            }
        }
        Ok(())
    }

    async fn run(&mut self, ctx: SessionContext) -> NorthwardResult<RunOutcome> {
        let retry = RetryController::try_from(&self.retry_policy).map_err(|error| {
            NorthwardError::ConfigurationError {
                message: error.to_string(),
            }
        })?;
        let mut tasks = self.attempt.tasks.lock().await;
        if self.attempt.cancel.is_cancelled() {
            return Ok(RunOutcome::Disconnected);
        }
        let (producer, rx) = self.publisher.take().ok_or(NorthwardError::NotConnected)?;
        tasks.spawn(
            spawn_publisher_loop(producer, rx, ctx.reconnect, self.attempt.cancel.clone())
                .in_current_span(),
        );
        if let Some(mut downlink) = self.downlink.take() {
            let cancel = self.attempt.cancel.child_token();
            tasks.spawn(async move { downlink.run(retry, cancel).await }.in_current_span());
        }
        tokio::select! {
            _ = ctx.cancel.cancelled() => Ok(RunOutcome::Disconnected),
            _ = self.attempt.cancel.cancelled() => Ok(RunOutcome::Disconnected),
            result = tasks.join_next() => {
                if let Some(worker) = result {
                    worker.map_err(|error| NorthwardError::ShutdownIncomplete {
                        reason: format!("Pulsar worker failed: {error}"),
                    })??;
                }
                Ok(RunOutcome::Disconnected)
            }
        }
    }

    async fn shutdown(&mut self) -> NorthwardResult<()> {
        self.publisher = None;
        self.attempt.shutdown().await?;
        if let Some(subscription) = &mut self.downlink {
            subscription.shutdown().await?;
        }
        Ok(())
    }
}

async fn spawn_publisher_loop(
    mut producer: ProducerCache,
    mut rx: Receiver<OutboundPublish>,
    reconnect: ReconnectHandle,
    cancel: CancellationToken,
) -> NorthwardResult<()> {
    const MAX_INFLIGHT_RECEIPTS: usize = 1024;
    let mut inflight = JoinSet::new();
    let mut worker_failed = false;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            Some(result) = inflight.join_next(), if !inflight.is_empty() => {
                if result.is_err() {
                    worker_failed = true;
                    break;
                }
            }
            next = rx.recv(), if inflight.len() < MAX_INFLIGHT_RECEIPTS => {
                let Some(OutboundPublish { topic, msg, completion, deadline }) = next else {
                    break;
                };
                match producer.send(deadline, &cancel, topic, msg, completion.observer.as_ref()).await {
                    Ok(receipt) => {
                        inflight.spawn(confirm_delivery(
                            receipt, completion, deadline, cancel.clone(), reconnect.clone(),
                        ).in_current_span());
                    }
                    Err(error) => {
                        if let DeliveryError::Transient(reason) = &error {
                            reconnect.try_request_reconnect(reason.clone());
                        }
                        completion.complete(Err(error));
                    }
                }
            }
        }
    }
    rx.close();
    while let Ok(request) = rx.try_recv() {
        request
            .completion
            .complete(Err(DeliveryError::Disconnected));
    }
    while let Some(result) = inflight.join_next().await {
        worker_failed |= result.is_err();
    }
    producer.close().await?;
    if worker_failed {
        return Err(NorthwardError::RuntimeError {
            reason: "Pulsar receipt worker exited without a verdict".into(),
        });
    }
    Ok(())
}

async fn confirm_delivery(
    receipt: SendFuture,
    completion: DeliveryCompletion,
    deadline: Instant,
    cancel: CancellationToken,
    reconnect: ReconnectHandle,
) {
    // A completed receipt takes precedence over a concurrent disconnect.
    let result = tokio::select! {
        biased;
        result = receipt => match result {
            Ok(receipt) => match receipt.message_id {
                Some(id) => {
                    if let Some(observer) = &completion.observer {
                        observer.retain(Output::Pulsar {
                            ledger: id.ledger_id,
                            entry: id.entry_id,
                            partition: id.partition,
                            batch: id.batch_index,
                        });
                    }
                    Ok(DeliveryConfirmation::BrokerAcknowledged)
                }
                None => Err(DeliveryError::OutcomeUnknown),
            },
            Err(error) => match DeliveryError::from(NativeFailure::from(error)) {
                DeliveryError::Transient(reason) => {
                    reconnect.try_request_reconnect(reason);
                    Err(DeliveryError::OutcomeUnknown)
                }
                rejection => Err(rejection),
            },
        },
        _ = cancel.cancelled() => Err(DeliveryError::OutcomeUnknown),
        _ = time::sleep_until(deadline.into()) => Err(DeliveryError::OutcomeUnknown),
    };
    completion.complete(result);
}
