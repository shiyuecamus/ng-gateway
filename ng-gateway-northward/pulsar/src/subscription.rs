//! Freeze physical subscriptions before readiness and settle each ledger entry as a unit.

use crate::{
    config::SubscriptionLimits,
    error::NativeFailure,
    ingress::{CoreIngress, IngressFailure},
};
use futures_util::StreamExt;
use ng_gateway_models::broker::{BrokerPosition, IngressReceipt, Refusal};
use ng_gateway_northward_codec::{
    downlink::{AckPolicy, DownlinkMessageMeta, DownlinkRouteTable, FailurePolicy},
    mapping::control::MappingControl,
};
use ng_gateway_sdk::{
    cancellation::Cancellation,
    error::{NorthwardError, NorthwardResult},
    northward::{event_ingress::NorthwardEventSender, NorthwardInput},
    retry::{RetryController, RetryDecision},
};
use pulsar::{
    consumer::Message, proto::MessageIdData, Consumer, ConsumerOptions, Pulsar, SubType,
    TokioExecutor,
};
use std::{collections::BTreeMap, sync::Arc};
use tokio::time;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

struct TopicBinding {
    logical_index: usize,
    entry: Option<Entry>,
}

/// One contiguous prefix per physical topic. No payload survives the delivery callback.
struct Entry {
    ledger: u64,
    id: u64,
    partition: Option<i32>,
    total: i32,
    next: i32,
    accepted: bool,
}

impl TopicBinding {
    fn begin(&mut self, message: &Message<Vec<u8>>) -> NorthwardResult<&mut Entry> {
        let id = message.message_id();
        let (index, total) = match (message.message_id.batch_size, id.batch_index) {
            (None, None | Some(-1)) => (0, 1),
            (Some(size), Some(index)) if index >= 0 && index < size => (index, size),
            _ => {
                return Err(NorthwardError::InvalidMessageFormat {
                    reason: "invalid Pulsar batch position".into(),
                })
            }
        };
        let entry = self.entry.get_or_insert(Entry {
            ledger: id.ledger_id,
            id: id.entry_id,
            partition: id.partition,
            total,
            next: 0,
            accepted: true,
        });
        if entry.ledger != id.ledger_id
            || entry.id != id.entry_id
            || entry.partition != id.partition
            || entry.total != total
            || entry.next != index
        {
            return Err(NorthwardError::InvalidMessageFormat {
                reason: "incomplete or superseded Pulsar entry".into(),
            });
        }
        Ok(entry)
    }
}

struct PreparedConsumer {
    consumer: Consumer<Vec<u8>, TokioExecutor>,
    topics: BTreeMap<String, TopicBinding>,
}

/// The subscription and the route table share the same frozen physical topic set.
pub(crate) struct DownlinkSubscription {
    subscription: String,
    client: Pulsar<TokioExecutor>,
    routes: Arc<DownlinkRouteTable>,
    events_tx: NorthwardEventSender,
    limits: SubscriptionLimits,
    prepared: Option<PreparedConsumer>,
}

impl DownlinkSubscription {
    /// Bind the durable subscription name and routing policy to one application.
    pub(crate) fn new(
        app_id: i32,
        client: Pulsar<TokioExecutor>,
        routes: Arc<DownlinkRouteTable>,
        events_tx: NorthwardEventSender,
        limits: SubscriptionLimits,
    ) -> Self {
        Self {
            subscription: format!("ng-gateway-plugin-{app_id}"),
            client,
            routes,
            events_tx,
            limits,
            prepared: None,
        }
    }

    /// Check every physical name and reject overlapping routes before the first SUBSCRIBE.
    pub(crate) async fn initialize(&mut self) -> NorthwardResult<()> {
        if self.prepared.is_some() {
            return Ok(());
        }
        let logical = self.routes.topics();
        if logical.len() > self.limits.max_consumers
            || logical
                .iter()
                .any(|topic| topic.len() > self.limits.max_topic_bytes)
        {
            return Err(NorthwardError::ConfigurationError {
                message: "subscription count/name limit exceeded".into(),
            });
        }
        let mut topics = BTreeMap::new();
        let mut remaining_bytes = self.limits.max_topic_bytes;
        for (logical_index, topic) in logical.iter().enumerate() {
            let count = self
                .client
                .lookup_partitioned_topic_number(topic)
                .await
                .map_err(NativeFailure::from)?;
            if count.max(1) as usize > self.limits.max_consumers - topics.len() {
                return Err(NorthwardError::ConfigurationError {
                    message: "consumer partition count exceeds configured maximum".into(),
                });
            }
            for index in 0..count.max(1) {
                let physical = if count == 0 {
                    topic.clone()
                } else {
                    format!("{topic}-partition-{index}")
                };
                remaining_bytes = remaining_bytes.checked_sub(physical.len()).ok_or_else(|| {
                    NorthwardError::ConfigurationError {
                        message: "subscription topic byte quota exceeded".into(),
                    }
                })?;
                let binding = TopicBinding {
                    logical_index,
                    entry: None,
                };
                if topics.insert(physical, binding).is_some() {
                    return Err(NorthwardError::ConfigurationError {
                        message:
                            "multiple logical routes resolve to the same physical subscription"
                                .into(),
                    });
                }
            }
        }
        let queue = self.limits.receiver_queue_size;
        let consumer = self
            .client
            .consumer()
            .with_topics(topics.keys())
            .with_subscription(&self.subscription)
            .with_subscription_type(SubType::Shared)
            .with_batch_size(queue)
            .with_options(ConsumerOptions::default().with_receiver_queue_size(queue))
            .build_exact::<Vec<u8>>()
            .await
            .map_err(NativeFailure::from)?;
        self.prepared = Some(PreparedConsumer { consumer, topics });
        Ok(())
    }

    /// Close the active consumer before retrying the subscription.
    pub(crate) async fn shutdown(&mut self) -> NorthwardResult<()> {
        if let Some(prepared) = self.prepared.as_mut() {
            prepared.consumer.close().await.map_err(|error| {
                NorthwardError::ShutdownIncomplete {
                    reason: format!("Pulsar consumer close failed: {error}"),
                }
            })?;
            self.prepared = None;
        }
        Ok(())
    }

    /// Retry a failed stream under the SDK policy until cancellation or exhaustion.
    pub(crate) async fn run(
        &mut self,
        mut retry: RetryController,
        cancel: CancellationToken,
    ) -> NorthwardResult<()> {
        loop {
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => Ok(()),
                result = async {
                    self.initialize().await?;
                    self.consume(&cancel).await
                } => result,
            };
            self.shutdown().await?;
            if cancel.is_cancelled() {
                return Ok(());
            }
            let Err(error) = result else { return Ok(()) };
            if matches!(
                error,
                NorthwardError::AuthenticationFailed { .. }
                    | NorthwardError::TlsError { .. }
                    | NorthwardError::ConfigurationError { .. }
            ) {
                return Err(error);
            }
            warn!(subscription=%self.subscription, %error, "Pulsar downlink failed");
            match retry.on_failure() {
                RetryDecision::RetryAfter(delay) => {
                    tokio::select! {
                        _ = cancel.cancelled() => return Ok(()),
                        _ = time::sleep(delay) => {}
                    }
                }
                RetryDecision::Exhausted => return Err(error),
            }
        }
    }

    async fn consume(&mut self, cancel: &CancellationToken) -> NorthwardResult<()> {
        let PreparedConsumer { consumer, topics } =
            self.prepared.as_mut().ok_or(NorthwardError::NotConnected)?;
        let ingress = CoreIngress {
            sender: &self.events_tx,
            cancel,
            registration_timeout: self.limits.control_registration_timeout,
        };
        while let Some(item) = consumer.next().await {
            let msg = item.map_err(NativeFailure::from)?;
            let binding =
                topics
                    .get_mut(&msg.topic)
                    .ok_or_else(|| NorthwardError::InvalidMessageFormat {
                        reason: "downlink topic is outside frozen subscription".into(),
                    })?;
            let policy = self
                .routes
                .topics()
                .get(binding.logical_index)
                .and_then(|topic| self.routes.topic(topic))
                .ok_or_else(|| NorthwardError::InvalidMessageFormat {
                    reason: "frozen logical downlink route disappeared".into(),
                })?;
            let entry = binding.begin(&msg)?;
            let md = msg.metadata();
            let meta = DownlinkMessageMeta {
                key: md.partition_key.as_deref(),
                has_property: |key: &str, value: &str| {
                    md.properties
                        .iter()
                        .any(|p| p.key == key && p.value == value)
                },
            };
            let control = MappingControl::for_attempt(Cancellation::from(cancel));
            let discard = !policy.reliable()
                && (policy.ack_policy == AckPolicy::Always
                    || policy.failure_policy == FailurePolicy::Drop);
            let delivery = match policy.decode(&meta, &msg.payload.data, &control) {
                Ok(Some(event)) => Some(Ok(event)),
                Ok(None) => None,
                Err(error) if policy.reliable() && error.permanent() => {
                    Some(Err(Refusal::Malformed))
                }
                Err(error) if discard => {
                    warn!(%error, "Discarding invalid observation under its explicit policy");
                    None
                }
                Err(error) => {
                    return Err(NorthwardError::DeserializationError {
                        reason: format!("Pulsar downlink could not decode: {error}"),
                    })
                }
            };
            let id = msg.message_id();
            if let Some(event) = delivery {
                let position = BrokerPosition::Pulsar {
                    topic: msg.topic.clone(),
                    subscription: self.subscription.clone(),
                    ledger: id.ledger_id,
                    entry: id.entry_id,
                    partition: id.partition.filter(|v| *v != -1),
                    batch_index: id.batch_index.filter(|v| *v != -1),
                };
                let input = NorthwardInput::broker(position, &msg.payload.data, event)?;
                let accepted = match ingress.forward(input).await {
                    Ok(IngressReceipt::Registered(operation)) => {
                        debug!(
                            %operation,
                            ledger = id.ledger_id,
                            entry = id.entry_id,
                            batch = ?id.batch_index,
                            "Pulsar message linked to control"
                        );
                        true
                    }
                    Ok(
                        IngressReceipt::InvalidPayload(rejection)
                        | IngressReceipt::Rejected(rejection),
                    ) => {
                        warn!(
                            %rejection,
                            ledger = id.ledger_id,
                            entry = id.entry_id,
                            batch = ?id.batch_index,
                            "Pulsar refusal committed"
                        );
                        true
                    }
                    Ok(IngressReceipt::Queued) => true,
                    Ok(IngressReceipt::Unavailable | IngressReceipt::Unknown) => false,
                    Err(IngressFailure::Cancelled) => return Ok(()),
                    Err(error) => {
                        warn!(
                            reason=?error,
                            ledger = id.ledger_id,
                            entry = id.entry_id,
                            batch = ?id.batch_index,
                            "Pulsar delivery remains unconfirmed"
                        );
                        false
                    }
                };
                entry.accepted &= accepted || discard;
            }
            entry.next += 1;
            if entry.next < entry.total {
                continue;
            }
            let accepted = entry.accepted;
            binding.entry = None;
            if policy.ack_policy == AckPolicy::Never {
                continue;
            }
            if accepted {
                consumer
                    .ack_with_response(&msg)
                    .await
                    .map_err(NativeFailure::from)?;
            } else {
                // The broker must replay the entire entry, including previously accepted members.
                let whole_entry = MessageIdData {
                    ledger_id: id.ledger_id,
                    entry_id: id.entry_id,
                    partition: id.partition,
                    ..Default::default()
                };
                let topic = msg.topic;
                drop(msg.payload);
                time::sleep(self.limits.negative_ack_redelivery_delay).await;
                consumer
                    .nack_with_id(&topic, whole_entry)
                    .await
                    .map_err(|error| NativeFailure::from(pulsar::Error::from(error)))?;
            }
        }
        Ok(())
    }
}
