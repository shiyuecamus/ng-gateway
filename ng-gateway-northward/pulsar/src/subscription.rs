//! One prepared downlink owns physical discovery, logical routing and consumer retirement.
use crate::{
    config::SubscriptionLimits,
    error::NativeFailure,
    executor::PulsarExecutor,
    ingress::{CoreIngress, IngressFailure},
};
use bytes::Bytes;
use futures_util::StreamExt;
use ng_gateway_models::broker::{BrokerPosition, IngressReceipt, Refusal};
use ng_gateway_northward_codec::{
    downlink::{AckPolicy, DownlinkMessageMeta, DownlinkRouteTable, FailurePolicy},
    mapping::control::MappingControl,
};
use ng_gateway_runtime::{admission::ByteBudget, allocation::BackingOwner};
use ng_gateway_sdk::{
    cancellation::Cancellation,
    error::{NorthwardError, NorthwardResult},
    northward::{event_ingress::NorthwardEventSender, NorthwardInput},
    retry::{RetryController, RetryDecision},
};
use tokio::time;

use pulsar::{
    consumer::{
        message::{DeliverySource, Message},
        EntryDecision, ExactConsumerBuild,
    },
    error::ConsumerError,
    Consumer, ConsumerMessageLimits, ConsumerOptions, Error as PulsarError, Pulsar, SubType,
};
use std::{fmt::Write, io::ErrorKind as StdErrorKind, mem, sync::Arc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

struct TopicBinding {
    physical: String,
    logical_index: usize,
    entry: Option<Entry>,
}

/// Shared subscriptions acknowledge physical ledger entries. Keep one bounded
/// prefix per frozen partition, excluding message payloads and dynamic keys.
struct Entry {
    source: DeliverySource,
    ledger: u64,
    id: u64,
    partition: Option<i32>,
    total: i32,
    next: i32,
    accepted: bool,
}
impl Entry {
    /// Validate position before allowing this member to reach the control owner.
    fn begin(slot: &mut Option<Self>, message: &Message<Vec<u8>>) -> Result<(), String> {
        let source = message.delivery_source().ok_or("unowned broker message")?;
        let id = message.message_id();
        let (index, total) = match (message.message_id.batch_size, id.batch_index) {
            (None, None | Some(-1)) => (0, 1),
            (Some(size), Some(index)) if index >= 0 && index < size => (index, size),
            _ => return Err("invalid Pulsar batch position".into()),
        };
        let entry = slot.get_or_insert(Self {
            source,
            ledger: id.ledger_id,
            id: id.entry_id,
            partition: id.partition,
            total,
            next: 0,
            accepted: true,
        });
        if entry.source != source
            || entry.ledger != id.ledger_id
            || entry.id != id.entry_id
            || entry.partition != id.partition
            || entry.total != total
            || entry.next != index
        {
            return Err("incomplete or superseded Pulsar entry".into());
        }
        Ok(())
    }

    fn finish(slot: &mut Option<Self>, accepted: bool) -> Result<Option<EntryDecision>, String> {
        let entry = slot.as_mut().ok_or("missing Pulsar entry")?;
        entry.accepted &= accepted;
        entry.next += 1;
        if entry.next < entry.total {
            return Ok(None);
        }
        let decision = if entry.accepted {
            EntryDecision::Confirm
        } else {
            EntryDecision::Redeliver
        };
        *slot = None;
        Ok(Some(decision))
    }
}
/// Audited upper bound for physical UTF-8 string copies in this exact consumer graph.
/// Root binding, exact builder, topic/engine, map/deques, refresh/lookups and returned message.
const SUBSCRIPTION_NAME_COPIES: usize = 12;
struct ResolvedTopics {
    bindings: Vec<TopicBinding>,
    /// Declared after real data; original capacity survives native config/message aliases.
    owner: Bytes,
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
        let plan_bytes = logical.len().checked_mul(mem::size_of::<u32>()).ok_or(
            NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
            },
        )?;
        let plan_capacity =
            original
                .reserve(plan_bytes)
                .ok_or(NorthwardError::MemoryAdmission {
                    kind: StdErrorKind::OutOfMemory,
                })?;
        let mut partitions = Vec::new();
        partitions.try_reserve_exact(logical.len()).map_err(|_| {
            NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
            }
        })?;
        if partitions.capacity() != logical.len() {
            return Err(NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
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
                    .checked_mul(mem::size_of::<TopicBinding>())
                    .and_then(|descriptors| bytes.checked_add(descriptors))
            })
            .ok_or(NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
            })?;
        let capacity = original
            .reserve(capacity_bytes)
            .ok_or(NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
            })?;
        let mut bindings = Vec::new();
        bindings
            .try_reserve_exact(count)
            .map_err(|_| NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
            })?;
        if bindings.capacity() != count {
            return Err(NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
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
                        kind: StdErrorKind::OutOfMemory,
                    })?;
                if physical.capacity() != size {
                    return Err(NorthwardError::MemoryAdmission {
                        kind: StdErrorKind::OutOfMemory,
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
                    entry: None,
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
        let owner = Bytes::from_owner(BackingOwner::new([0u8], capacity));
        Ok(Self { bindings, owner })
    }
    fn names(&self) -> impl Iterator<Item = &str> {
        self.bindings
            .iter()
            .map(|binding| binding.physical.as_str())
    }
    fn binding(&mut self, physical: &str) -> Option<&mut TopicBinding> {
        let index = self
            .bindings
            .binary_search_by(|binding| binding.physical.as_str().cmp(physical))
            .ok()?;
        self.bindings.get_mut(index)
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
    events_tx: NorthwardEventSender,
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
        events_tx: NorthwardEventSender,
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
                    PulsarError::Consumer(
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
                            tokio::select! { _ = cancel.cancelled() => return Ok(()), _ = time::sleep(delay) => {} }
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
                            tokio::select! { _ = cancel.cancelled() => return Ok(()), _ = time::sleep(delay) => {} }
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
        let bindings = &mut prepared.topics;
        let subscription = format!("ng-gateway-plugin-{}", self.app_id);
        loop {
            tokio::select! {
                        biased;
                _ = cancel.cancelled() => break,
                maybe = consumer.next() => {
                    let Some(item) = maybe else { break; };
                    let msg = item.map_err(|e| format!("downlink consumer recv error: {e}"))?;

                    let binding=bindings.binding(msg.topic.as_str()).ok_or("downlink topic is outside frozen subscription")?;
                    let logical=routes.topics().get(binding.logical_index).ok_or("missing frozen Pulsar route")?;
                    Entry::begin(&mut binding.entry,&msg)?;
                    let policy = routes.topic(logical).ok_or("frozen logical downlink route disappeared")?;
                    let md = msg.metadata();
                    let meta = DownlinkMessageMeta {
                        key: md.partition_key.as_deref(),
                        has_property: |key: &str, value: &str| {
                            md.properties.iter().any(|entry| entry.key == key && entry.value == value)
                        },
                    };
                    let control = MappingControl::for_attempt(
                        Cancellation::from(cancel),
                    );
                    let delivery = match policy.decode(&meta, &msg.payload.data, &control) {
                        Ok(Some(event)) => Some(Ok(event)),
                        Ok(None) => None,
                        Err(error) if policy.reliable() && error.permanent() => Some(Err(Refusal::Malformed)),
                        Err(error) if !policy.reliable() && (policy.ack_policy == AckPolicy::Always
                            || policy.failure_policy == FailurePolicy::Drop) => {
                            tracing::warn!(%error,"Discarding invalid observation under its explicit policy");
                            None
                        }
                        Err(error) => return Err(format!("Pulsar downlink could not decode: {error}")),
                    };
                    let accepted = if let Some(event) = delivery {
                        let id = msg.message_id();
                        let position = BrokerPosition::Pulsar {
                            topic:msg.topic.to_string(),subscription:subscription.clone(),
                            ledger:id.ledger_id,entry:id.entry_id,
                            partition:id.partition.filter(|v| *v != -1),
                            batch_index:id.batch_index.filter(|v| *v != -1),
                        };
                        let input = NorthwardInput::broker(position,&msg.payload.data,event)
                            .map_err(|error|error.to_string())?;
                        match ingress.forward(input).await {
                            Ok(IngressReceipt::Registered(operation)) => {
                                tracing::debug!(%operation,ledger=id.ledger_id,entry=id.entry_id,
                                    batch=?id.batch_index,"Pulsar message linked to control");
                                true
                            }
                            Ok(IngressReceipt::InvalidPayload(rejection) | IngressReceipt::Rejected(rejection)) => {
                                tracing::warn!(%rejection,ledger=id.ledger_id,entry=id.entry_id,
                                    batch=?id.batch_index,"Pulsar refusal committed");
                                true
                            }
                            Ok(IngressReceipt::Queued) => true,
                            Ok(IngressReceipt::Unavailable | IngressReceipt::Unknown) => false,
                            Err(IngressFailure::Cancelled) => return Ok(()),
                            Err(error) => {
                                tracing::warn!(reason=?error,ledger=id.ledger_id,entry=id.entry_id,
                                    batch=?id.batch_index,"Pulsar delivery remains unconfirmed");
                                false
                            }
                        }
                    } else { true };
                    let accepted=accepted||(!policy.reliable()&&(policy.ack_policy==AckPolicy::Always||policy.failure_policy==FailurePolicy::Drop));
                    let Some(decision)=Entry::finish(&mut binding.entry,accepted)? else{continue;};
                    if policy.ack_policy==AckPolicy::Never{continue;}
                    if decision==EntryDecision::Redeliver{
                        tokio::select!{
                            biased;
                            _=cancel.cancelled()=>break,
                            _=time::sleep(self.limits.negative_ack_redelivery_delay)=>{}
                        }
                    }
                    // Cancellation cannot promote a local queue send. Only an exact
                    // broker AckResponse finishes a successful physical entry.
                    tokio::select!{
                        biased;
                        _=cancel.cancelled()=>break,
                        result=consumer.settle_entry(&msg,decision)=>result.map_err(|error|format!("Pulsar entry settlement failed: {error}"))?,
                    }
                }
            }
        }

        Ok(())
    }
}
