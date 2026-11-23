//! One prepared downlink owns physical discovery, logical routing and consumer retirement.
use crate::{
    config::SubscriptionLimits,
    error::NativeFailure,
    executor::PulsarExecutor,
    ingress::{CoreIngress, IngressOutcome},
};
use futures_util::StreamExt;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    northward::{
        downlink::{AckPolicy, DownlinkMessageMeta, DownlinkRouteTable, FailurePolicy},
        NorthwardIngress,
    },
    retry::{RetryController, RetryDecision},
};
use pulsar::{
    consumer::ExactConsumerBuild, error::ConsumerError, Consumer, ConsumerMessageLimits,
    ConsumerOptions, Pulsar, SubType,
};
use std::{fmt::Write, sync::Arc};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

struct TopicBinding {
    physical: String,
    logical_index: usize,
}
/// Audited upper bound for physical UTF-8 string copies in this exact consumer graph.
/// Root binding, exact builder, topic/engine, map/deques, refresh/lookups and returned message.
const SUBSCRIPTION_NAME_COPIES: usize = 12;
struct ResolvedTopics {
    bindings: Vec<TopicBinding>,
    /// Declared after real data; original capacity survives native config/message aliases.
    owner: bytes::Bytes,
}
impl ResolvedTopics {
    async fn new(
        client: &Pulsar<PulsarExecutor>,
        logical: &[String],
        limits: SubscriptionLimits,
        original: &ByteBudget,
    ) -> NorthwardResult<Self> {
        if logical.len() > limits.max_consumers
            || logical
                .iter()
                .any(|topic| topic.len() > limits.max_topic_bytes)
        {
            return Err(NorthwardError::ConfigurationError {
                message: "subscription count/name limit exceeded".into(),
            });
        }
        let plan_bytes = logical
            .len()
            .checked_mul(std::mem::size_of::<u32>())
            .ok_or(NorthwardError::MemoryAdmission {
                kind: std::io::ErrorKind::OutOfMemory,
            })?;
        let plan_capacity =
            original
                .reserve(plan_bytes)
                .ok_or(NorthwardError::MemoryAdmission {
                    kind: std::io::ErrorKind::OutOfMemory,
                })?;
        let mut partitions = Vec::new();
        partitions.try_reserve_exact(logical.len()).map_err(|_| {
            NorthwardError::MemoryAdmission {
                kind: std::io::ErrorKind::OutOfMemory,
            }
        })?;
        if partitions.capacity() != logical.len() {
            return Err(NorthwardError::MemoryAdmission {
                kind: std::io::ErrorKind::OutOfMemory,
            });
        }
        let mut count = 0usize;
        let mut topic_bytes = 0usize;
        for topic in logical {
            let physical_count = client
                .lookup_partitioned_topic_number(topic.as_str())
                .await
                .map_err(NativeFailure::from)
                .map_err(NorthwardError::from)?;
            let added = (physical_count as usize).max(1);
            if added > limits.max_consumers.saturating_sub(count) {
                return Err(NorthwardError::ConfigurationError {
                    message: "consumer partition count exceeds configured maximum".into(),
                });
            }
            for index in 0..added {
                let suffix = if physical_count == 0 {
                    0
                } else {
                    "-partition-".len() + decimal_digits(index)
                };
                topic_bytes = topic_bytes
                    .checked_add(topic.len())
                    .and_then(|size| size.checked_add(suffix))
                    .filter(|size| *size <= limits.max_topic_bytes)
                    .ok_or_else(|| NorthwardError::ConfigurationError {
                        message: "subscription topic byte quota exceeded".into(),
                    })?;
            }
            partitions.push(physical_count);
            count += added;
        }
        let capacity_bytes = topic_bytes
            .checked_mul(SUBSCRIPTION_NAME_COPIES)
            .and_then(|bytes| {
                count
                    .checked_mul(std::mem::size_of::<TopicBinding>())
                    .and_then(|descriptors| bytes.checked_add(descriptors))
            })
            .ok_or(NorthwardError::MemoryAdmission {
                kind: std::io::ErrorKind::OutOfMemory,
            })?;
        let capacity = original
            .reserve(capacity_bytes)
            .ok_or(NorthwardError::MemoryAdmission {
                kind: std::io::ErrorKind::OutOfMemory,
            })?;
        let mut bindings = Vec::new();
        bindings
            .try_reserve_exact(count)
            .map_err(|_| NorthwardError::MemoryAdmission {
                kind: std::io::ErrorKind::OutOfMemory,
            })?;
        if bindings.capacity() != count {
            return Err(NorthwardError::MemoryAdmission {
                kind: std::io::ErrorKind::OutOfMemory,
            });
        }
        for (logical_index, (&physical_count, topic)) in partitions.iter().zip(logical).enumerate()
        {
            for index in 0..(physical_count as usize).max(1) {
                let size = topic.len()
                    + if physical_count == 0 {
                        0
                    } else {
                        "-partition-".len() + decimal_digits(index)
                    };
                let mut physical = String::new();
                physical
                    .try_reserve_exact(size)
                    .map_err(|_| NorthwardError::MemoryAdmission {
                        kind: std::io::ErrorKind::OutOfMemory,
                    })?;
                if physical.capacity() != size {
                    return Err(NorthwardError::MemoryAdmission {
                        kind: std::io::ErrorKind::OutOfMemory,
                    });
                }
                physical.push_str(topic);
                if physical_count != 0 {
                    write!(&mut physical, "-partition-{index}").map_err(|_| {
                        NorthwardError::RuntimeError {
                            reason: "consumer topic formatting failed".into(),
                        }
                    })?;
                }
                bindings.push(TopicBinding {
                    physical,
                    logical_index,
                });
            }
        }
        bindings.sort_unstable_by(|a, b| a.physical.cmp(&b.physical));
        if bindings
            .windows(2)
            .any(|pair| pair[0].physical == pair[1].physical)
        {
            return Err(NorthwardError::ConfigurationError {
                message: "multiple logical routes resolve to the same physical subscription".into(),
            });
        }
        drop(partitions);
        drop(plan_capacity);
        let owner = bytes::Bytes::from_owner(ng_gateway_runtime::allocation::BackingOwner::new(
            [0u8],
            capacity,
        ));
        Ok(Self { bindings, owner })
    }
    fn names(&self) -> impl Iterator<Item = &str> {
        self.bindings
            .iter()
            .map(|binding| binding.physical.as_str())
    }
    fn logical<'a>(&self, physical: &str, routes: &'a DownlinkRouteTable) -> Option<&'a str> {
        let index = self
            .bindings
            .binary_search_by(|binding| binding.physical.as_str().cmp(physical))
            .ok()?;
        routes
            .topics()
            .get(self.bindings[index].logical_index)
            .map(String::as_str)
    }
}
fn decimal_digits(mut value: usize) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}
struct PreparedConsumer {
    consumer: Consumer<Vec<u8>, PulsarExecutor>,
    topics: ResolvedTopics,
}

/// One required subscription is prepared before Ready and closed before a replacement.
pub(crate) struct DownlinkSubscription {
    app_id: i32,
    client: Pulsar<PulsarExecutor>,
    routes: Arc<DownlinkRouteTable>,
    events_tx: mpsc::Sender<NorthwardIngress>,
    message_limits: ConsumerMessageLimits,
    limits: SubscriptionLimits,
    prepared: Option<PreparedConsumer>,
    close_failure: Option<String>,
    build_failure: Option<String>,
    build: ExactConsumerBuild,
    allocation_budget: ByteBudget,
}
impl DownlinkSubscription {
    pub(crate) fn new(
        app_id: i32,
        client: Pulsar<PulsarExecutor>,
        routes: Arc<DownlinkRouteTable>,
        events_tx: mpsc::Sender<NorthwardIngress>,
        message_limits: ConsumerMessageLimits,
        limits: SubscriptionLimits,
        allocation_budget: ByteBudget,
    ) -> Self {
        Self {
            app_id,
            client,
            routes,
            events_tx,
            message_limits,
            limits,
            prepared: None,
            close_failure: None,
            build_failure: None,
            build: ExactConsumerBuild::default(),
            allocation_budget,
        }
    }

    /// Install the prepared owner before yielding again on retirement receipts.
    pub(crate) async fn initialize(&mut self) -> NorthwardResult<()> {
        self.retire_build().await?;
        if let Some(reason) = self.build_failure.as_ref().or(self.close_failure.as_ref()) {
            return Err(NorthwardError::ShutdownIncomplete {
                reason: reason.clone(),
            });
        }
        if self.prepared.is_some() {
            return Ok(());
        }
        match self.prepare().await {
            Ok(prepared) => self.prepared = Some(prepared),
            Err(NorthwardError::ShutdownIncomplete { reason }) => {
                self.build_failure = Some(reason.clone());
                return Err(NorthwardError::ShutdownIncomplete { reason });
            }
            Err(error) => return Err(error),
        }
        self.retire_build().await
    }

    async fn retire_build(&mut self) -> NorthwardResult<()> {
        if let Err(error) = self.build.retire().await {
            let reason = self.build_failure.get_or_insert_with(|| {
                format!("original downlink build retirement failed: {error}")
            });
            return Err(NorthwardError::ShutdownIncomplete {
                reason: reason.clone(),
            });
        }
        Ok(())
    }

    async fn prepare(&mut self) -> NorthwardResult<PreparedConsumer> {
        let topics = ResolvedTopics::new(
            &self.client,
            self.routes.topics(),
            self.limits,
            &self.allocation_budget,
        )
        .await?;
        debug!(
            app_id = self.app_id,
            physical_topics = topics.bindings.len(),
            "Preparing frozen downlink subscription"
        );
        let builder = self
            .client
            .consumer()
            .with_topics(topics.names())
            .with_subscription(format!("ng-gateway-plugin-{}", self.app_id))
            .with_subscription_type(SubType::Shared)
            .with_batch_size(self.limits.receiver_queue_size)
            .with_options(
                ConsumerOptions::default()
                    .with_receiver_queue_size(self.limits.receiver_queue_size)
                    .with_message_limits(self.message_limits)
                    .with_data_owner(topics.owner.clone()),
            );
        let consumer =
            self.build
                .build::<Vec<u8>, _>(builder)
                .await
                .map_err(|error| match error {
                    pulsar::Error::Consumer(
                        ConsumerError::UnconfirmedAssociation { .. }
                        | ConsumerError::BuildRetirementLost,
                    ) => NorthwardError::ShutdownIncomplete {
                        reason: error.to_string(),
                    },
                    error => NativeFailure::from(error).into(),
                })?;
        Ok(PreparedConsumer { consumer, topics })
    }
    /// Keep an unconfirmed original consumer with the connector-retained owner.
    pub(crate) async fn shutdown(&mut self) -> NorthwardResult<()> {
        // A canceled init/run waiter may have left actual native rollback work here.
        let build_result = self.retire_build().await;
        if let Some(prepared) = self
            .prepared
            .as_mut()
            .filter(|_| self.close_failure.is_none())
        {
            match prepared.consumer.close().await {
                Ok(()) => self.prepared = None,
                Err(error) => {
                    self.close_failure.get_or_insert_with(|| {
                        format!("original downlink consumer close was not confirmed: {error}")
                    });
                }
            }
        }
        if let Some(reason) = self.build_failure.as_ref().or(self.close_failure.as_ref()) {
            return Err(NorthwardError::ShutdownIncomplete {
                reason: reason.clone(),
            });
        }
        build_result
    }
    pub(crate) async fn run(
        &mut self,
        mut retry: RetryController,
        cancel: CancellationToken,
    ) -> NorthwardResult<()> {
        loop {
            if self.prepared.is_none() {
                let prepared = tokio::select! { _ = cancel.cancelled() => return Ok(()), result = self.initialize() => result };
                match prepared {
                    Ok(()) => {}
                    Err(error @ NorthwardError::ShutdownIncomplete { .. }) => return Err(error),
                    Err(error) => match retry.on_failure() {
                        RetryDecision::RetryAfter(delay) => {
                            tokio::select! { _ = cancel.cancelled() => return Ok(()), _ = tokio::time::sleep(delay) => {} }
                            continue;
                        }
                        RetryDecision::Exhausted => return Err(error),
                    },
                }
            }
            let result = tokio::select! { _ = cancel.cancelled() => Ok(()), result = self.consume(&cancel) => result };
            self.shutdown().await?;
            if cancel.is_cancelled() {
                return Ok(());
            }
            match result {
                Ok(()) => {
                    retry.reset();
                    return Ok(());
                }
                Err(reason) => {
                    warn!(app_id=self.app_id, error=%reason, "Pulsar downlink failed");
                    match retry.on_failure() {
                        RetryDecision::RetryAfter(delay) => {
                            tokio::select! { _ = cancel.cancelled() => return Ok(()), _ = tokio::time::sleep(delay) => {} }
                        }
                        RetryDecision::Exhausted => {
                            return Err(NorthwardError::RuntimeError { reason })
                        }
                    }
                }
            }
        }
    }
    async fn consume(&mut self, cancel: &CancellationToken) -> Result<(), String> {
        let prepared = self
            .prepared
            .as_mut()
            .ok_or("downlink consumer was not prepared")?;
        let routes = &self.routes;
        let events_tx = &self.events_tx;
        let ingress = CoreIngress {
            sender: events_tx,
            cancel,
            registration_timeout: self.limits.control_registration_timeout,
        };
        let consumer = &mut prepared.consumer;
        let bindings = &prepared.topics;
        loop {
            tokio::select! {
                        biased;
                _ = cancel.cancelled() => break,
                maybe = consumer.next() => {
                    let Some(item) = maybe else { break; };
                    let msg = item.map_err(|e| format!("downlink consumer recv error: {e}"))?;

                    let logical = bindings.logical(msg.topic.as_str(), routes).ok_or("downlink topic is outside frozen subscription")?;
                    let policy = routes.topic(logical).ok_or("frozen logical downlink route disappeared")?;
                    let md = msg.metadata();
                    let meta = DownlinkMessageMeta {
                        key: md.partition_key.as_deref(),
                        has_property: |key: &str, value: &str| {
                            md.properties.iter().any(|entry| entry.key == key && entry.value == value)
                        },
                    };
                    let control = ng_gateway_sdk::northward::mapping::control::MappingControl::for_attempt(
                        ng_gateway_runtime::cancellation::Cancellation::from(cancel),
                    );
                    let (forwarded, last_error) = match policy.decode(&meta, &msg.payload.data, &control) {
                        Ok(Some(event)) => match ingress.forward(event).await {
                            Ok(IngressOutcome::Cancelled) => return Ok(()),
                            Ok(IngressOutcome::Queued | IngressOutcome::DurablyRegistered) => (true, None),
                            Err(error) => (false, Some(error.to_string())),
                        },
                        Ok(None) => (false, None),
                        Err(error) => (false, Some(error.to_string())),
                    };

                    let ok = forwarded || last_error.is_none();
                    if !ok {
                        if let Some(e) = last_error.as_ref() {
                            tracing::error!(topic=%msg.topic, error=%e, "Failed to process downlink message");
                        }
                    }

                    match policy.ack_policy {
                        AckPolicy::Never => {}
                        AckPolicy::Always => {
                            tokio::select! {
                        biased;
                                _ = cancel.cancelled() => break,
                                result = consumer.ack(&msg) => result.map_err(|error| format!("Pulsar acknowledgement failed: {error}"))?,
                            }
                        }
                        AckPolicy::OnSuccess => {
                            if ok {
                                tokio::select! {
                        biased;
                                    _ = cancel.cancelled() => break,
                                    result = consumer.ack(&msg) => result.map_err(|error| format!("Pulsar acknowledgement failed: {error}"))?,
                                }
                            } else {
                                match policy.failure_policy {
                                    FailurePolicy::Drop => {
                                        tokio::select! {
                        biased;
                                            _ = cancel.cancelled() => break,
                                            result = consumer.ack(&msg) => result.map_err(|error| format!("Pulsar acknowledgement failed: {error}"))?,
                                        }
                                    }
                                    FailurePolicy::Error => {
                                        // Retain this one rejected native message during the configured delay.
                                        // The native engine keeps pumping independently; no per-message tasks grow.
                                        tokio::select! {
                        biased;
                                            _ = cancel.cancelled() => break,
                                            _ = tokio::time::sleep(self.limits.negative_ack_redelivery_delay) => {}
                                        }
                                        tokio::select! {
                        biased;
                                            _ = cancel.cancelled() => break,
                                            result = consumer.nack(&msg) => result.map_err(|error| format!("Pulsar negative acknowledgement failed: {error}"))?,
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
}
