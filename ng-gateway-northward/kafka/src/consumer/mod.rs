//! Kafka downlink owns each assignment, durable receipt, and offset commit on one native worker.

use super::{
    config::{ConsumerLimits, KafkaConnectionConfig, KafkaHeaderLimits},
    error::NativeFailure,
    session::build_client_config_base,
};
use futures_util::{stream::FuturesUnordered, FutureExt, StreamExt};
use ng_gateway_models::broker::{BrokerPosition, IngressReceipt, Refusal};
use ng_gateway_northward_codec::{
    downlink::{AckPolicy, DownlinkMessageMeta, DownlinkRouteTable, FailurePolicy},
    mapping::control::MappingControl,
};
use ng_gateway_runtime::admission::{native::NativeJoinScope, ByteBudget, ByteLease};
use ng_gateway_sdk::{
    cancellation::Cancellation,
    error::{NorthwardError, NorthwardResult},
    northward::{event_ingress::NorthwardEventSender, NorthwardInput},
};
use oneshot::{Receiver, Sender};

use rdkafka::{
    client::ClientContext,
    consumer::{BaseConsumer, CommitMode, Consumer, ConsumerContext},
    error::{KafkaError, RDKafkaErrorCode},
    message::{BorrowedMessage, Headers},
    types::RDKafkaRespErr,
    Message, Offset, TopicPartitionList,
};
use std::{
    collections::{btree_map::Entry, BTreeMap},
    io::Result as StdResult,
    str,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread::Builder,
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{
        oneshot,
        watch::{self, Receiver as WatchReceiver, Sender as WatchSender},
    },
    time::{self, Instant as TokioInstant},
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Poll wakes on native activity and otherwise bounds cancellation observation.
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Bound the coordinator and partition lookup phase of one assignment.
const OFFSET_LOOKUP: Duration = Duration::from_secs(10);
/// Routing and header admission frozen for one active configuration.
#[derive(Clone)]
pub(super) struct ConsumerPlan {
    pub routes: Arc<DownlinkRouteTable>,
    pub headers: KafkaHeaderLimits,
    pub limits: ConsumerLimits,
}

/// The broker can finish enrollment without assigning a partition. That
/// member must keep polling, but cannot authorize a record or publish Ready.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Assignment {
    Enrolling(TokioInstant),
    Standby,
    Positioned,
}

impl Assignment {
    /// Only the first revocation of a completed assignment starts a new
    /// enrollment. More notifications cannot extend a pending deadline.
    fn revoke(&mut self) -> bool {
        if matches!(self, Self::Enrolling(_)) {
            return false;
        }
        *self = Self::Enrolling(TokioInstant::now());
        true
    }

    async fn wait(state: &mut WatchReceiver<Self>, limit: Duration) -> NorthwardResult<()> {
        let stopped = |_| runtime_error("Kafka worker exited before assignment");
        loop {
            let current = *state.borrow_and_update();
            match current {
                Self::Enrolling(started) => time::timeout_at(started + limit, state.changed())
                    .await
                    .map_err(|_| runtime_error("Kafka assignment deadline elapsed"))?
                    .map_err(stopped)?,
                Self::Standby => state.changed().await.map_err(stopped)?,
                Self::Positioned => {
                    if !state.has_changed().map_err(stopped)? {
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Retains the worker through native close and its actual join.
pub(super) struct ConsumerOwner {
    scope: NativeJoinScope,
    exited: Receiver<StdResult<()>>,
    outcome: Receiver<NorthwardResult<()>>,
    failure: Receiver<NorthwardError>,
    assignment: WatchReceiver<Assignment>,
}

impl ConsumerOwner {
    /// Admit one native worker for a downlink attempt before subscribing.
    pub(super) async fn start(
        original: &ByteBudget,
        app_id: i32,
        connection: KafkaConnectionConfig,
        plan: ConsumerPlan,
        ingress: NorthwardEventSender,
        cancel: CancellationToken,
    ) -> NorthwardResult<Self> {
        let runtime = Handle::current();
        let scope = NativeJoinScope::new(&runtime, original, 1)
            .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;
        let (membership, assignment) = watch::channel(Assignment::Enrolling(TokioInstant::now()));
        let worker = ConsumerWorker {
            app_id,
            connection,
            routes: plan.routes,
            headers: plan.headers,
            ingress,
            limits: plan.limits,
            original: original
                .category(plan.limits.max_bytes)
                .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?,
            runtime,
            cancel: cancel.clone(),
        };
        let (complete, outcome) = oneshot::channel();
        let (failed, failure) = oneshot::channel();
        let exited = scope
            .spawn(
                Builder::new().name(format!("ng-kafka-downlink-{app_id}")),
                move || cancel.cancel(),
                move || {
                    let _ = complete.send(worker.run(membership, failed));
                },
            )
            .await
            .map_err(|error| {
                runtime_error(format!("Kafka consumer worker admission failed: {error}"))
            })?;
        Ok(Self {
            scope,
            exited,
            outcome,
            failure,
            assignment,
        })
    }

    /// Only the original consumer callback can signal successful assignment.
    pub(super) async fn wait_ready(&mut self, limit: Duration) -> NorthwardResult<()> {
        tokio::select! {
            biased;
            result = &mut self.failure => Err(result.unwrap_or(NorthwardError::NotConnected)),
            result = Assignment::wait(&mut self.assignment,limit) => result,
        }
    }

    /// Observe the reported operation failure or wait for the worker to exit.
    ///
    /// Use [`Self::shutdown`] to join the worker and obtain the separate
    /// native close result.
    pub(super) async fn finished(&mut self) -> NorthwardResult<()> {
        if let Ok(error) = (&mut self.failure).await {
            return Err(error);
        }
        (&mut self.exited)
            .await
            .map_err(|error| NorthwardError::ShutdownIncomplete {
                reason: format!("Kafka consumer exit unavailable: {error}"),
            })?
            .map_err(|error| NorthwardError::ShutdownIncomplete {
                reason: format!("Kafka consumer worker failed: {error}"),
            })
    }

    /// Wait for the true native join and report unconfirmed consumer closure.
    pub(super) async fn shutdown(&mut self) -> NorthwardResult<()> {
        self.scope
            .shutdown()
            .await
            .map_err(|error| NorthwardError::ShutdownIncomplete {
                reason: format!("Kafka consumer worker join failed: {error}"),
            })?;
        (&mut self.outcome)
            .await
            .map_err(|error| NorthwardError::ShutdownIncomplete {
                reason: format!("Kafka consumer worker outcome unavailable: {error}"),
            })?
    }
}

/// The only consumer poller; no new record can cross a failed durable boundary.
struct ConsumerWorker {
    app_id: i32,
    connection: KafkaConnectionConfig,
    routes: Arc<DownlinkRouteTable>,
    headers: KafkaHeaderLimits,
    ingress: NorthwardEventSender,
    original: ByteBudget,
    limits: ConsumerLimits,
    runtime: Handle,
    cancel: CancellationToken,
}

impl ConsumerWorker {
    fn run(
        self,
        assignment: WatchSender<Assignment>,
        failed: Sender<NorthwardError>,
    ) -> NorthwardResult<()> {
        let mut config = build_client_config_base(self.app_id, &self.connection);
        config
            .set("group.id", format!("ng-gateway-plugin-{}", self.app_id))
            .set("group.protocol", "classic")
            .set("partition.assignment.strategy", "range")
            .set(
                "queued.max.messages.kbytes",
                (self.limits.max_bytes / 1024).to_string(),
            )
            .set("enable.auto.commit", "false")
            .set("enable.auto.offset.store", "false")
            .set("auto.offset.reset", "error");
        let consumer: BaseConsumer<OffsetAssignment> =
            match config.create_with_context(OffsetAssignment {
                routes: Arc::clone(&self.routes),
                cancel: self.cancel.clone(),
                closing: AtomicBool::new(false),
                failure: Mutex::new(None),
                assignment,
                epoch: AtomicU64::new(0),
            }) {
                Ok(consumer) => consumer,
                Err(error) => {
                    let _observer =
                        failed.send(NativeFailure::new("create consumer", error).into());
                    return Ok(());
                }
            };
        let topics: Vec<_> = self.routes.topics().iter().map(String::as_str).collect();
        let result = consumer
            .subscribe(&topics)
            .map_err(|error| NorthwardError::from(NativeFailure::new("subscribe", error)))
            .and_then(|()| self.consume(&consumer));
        if let Err(error) = result {
            let _observer = failed.send(error);
        }
        close_consumer(consumer)
    }

    /// Drive the native poll owner independently of journal latency. There is at most
    /// one unconfirmed offset per partition, so a later response cannot skip a gap.
    fn consume(&self, consumer: &BaseConsumer<OffsetAssignment>) -> NorthwardResult<()> {
        let mut window = PartitionWindow::default();
        let mut waiting = FuturesUnordered::new();
        let mut generation = consumer.context().epoch.load(Ordering::Acquire);
        self.runtime.block_on(async {
            while !self.cancel.is_cancelled() {
                let mut arrived = None;
                if !waiting.is_empty() {
                    arrived = waiting.next().now_or_never().flatten();
                }
                if arrived.is_none() {
                    let delay = if waiting.is_empty() {
                        POLL_INTERVAL
                    } else {
                        Duration::ZERO
                    };
                    let polled = consumer.poll(delay);
                    consumer.context().check_failure()?;
                    let current = consumer.context().epoch.load(Ordering::Acquire);
                    if current != generation {
                        // Eager range revocation retires the entire previous assignment.
                        // Drop observers, never the original accepted Host operations.
                        // A new owner reads the durable cursor and reuses the original intent.
                        if !waiting.is_empty() {
                            tracing::info!(
                                generation,
                                pending = waiting.len(),
                                "Kafka retired pending receipts after partition revocation"
                            );
                        }
                        waiting.clear();
                        window = PartitionWindow::default();
                        generation = current;
                    }
                    match polled {
                        Some(Ok(message)) => {
                            if self.cancel.is_cancelled() {
                                break;
                            }
                            if !consumer.context().can_consume() || consumer.assignment_lost() {
                                // The broker is responsible for redelivery of stale polled data.
                                continue;
                            }
                            let key = (message.topic().to_owned(), message.partition());
                            window.pause(consumer, &key, self.limits.max_records)?;
                            let attempt = self.prepare(&message, key)?;
                            waiting.push(self.forward(attempt));
                            continue;
                        }
                        Some(Err(KafkaError::MessageConsumption(
                            RDKafkaErrorCode::BrokerTransportFailure,
                        ))) => continue,
                        Some(Err(error)) => return Err(NativeFailure::new("poll", error).into()),
                        None if waiting.is_empty() => continue,
                        None => {}
                    }
                    tokio::select! {
                        biased;
                        _ = self.cancel.cancelled() => break,
                        result = waiting.next() => arrived = result,
                        _ = time::sleep(Duration::from_millis(10)) => continue,
                    }
                }
                let Some((offset, disposition)) = arrived else {
                    continue;
                };
                if self.cancel.is_cancelled() {
                    break;
                }
                consumer.context().check_failure()?;
                if consumer.assignment_lost()
                    || !consumer.context().can_consume()
                    || consumer.context().epoch.load(Ordering::Acquire) != generation
                {
                    continue;
                }
                window.settle(consumer, offset, disposition)?;
            }
            Ok(())
        })
    }

    /// Decode once under the original aggregate byte budget. Oversized payloads
    /// retain only their bounded source coordinate and original digest.
    fn prepare(
        &self,
        message: &BorrowedMessage<'_>,
        key: (String, i32),
    ) -> NorthwardResult<PendingOffset> {
        let route = self
            .routes
            .topic(&key.0)
            .ok_or_else(|| runtime_error("record outside the frozen subscription"))?;
        let bytes = message.payload().unwrap_or_default();
        let headers = message.headers();
        let base = PendingOffset::coordinate_bytes(key.0.capacity());
        let needed = base.saturating_add(bytes.len().saturating_mul(4));
        let too_large =
            needed > self.limits.max_bytes || admit_headers(headers, self.headers).is_err();
        let mut credit = self
            .original
            .reserve(base)
            .ok_or_else(NorthwardError::out_of_memory)?;
        let position = BrokerPosition::Kafka {
            group: format!("ng-gateway-plugin-{}", self.app_id),
            topic: key.0.clone(),
            partition: key.1,
            offset: message.offset(),
        };
        let mode = if route.ack_policy == AckPolicy::Never {
            Disposition::External
        } else {
            Disposition::Commit
        };
        let (input, successful) = if too_large {
            if route.reliable() {
                (
                    Some(NorthwardInput::broker(
                        position,
                        bytes,
                        Err(Refusal::Malformed),
                    )?),
                    mode,
                )
            } else {
                (
                    None,
                    if route.failure_policy == FailurePolicy::Error
                        && route.ack_policy == AckPolicy::OnSuccess
                    {
                        Disposition::Retry
                    } else {
                        mode
                    },
                )
            }
        } else if !credit.grow(needed - base) {
            (None, Disposition::Retry)
        } else {
            let meta = DownlinkMessageMeta {
                key: message.key().and_then(|key| str::from_utf8(key).ok()),
                has_property: |key: &str, value: &str| {
                    headers.is_some_and(|headers| {
                        headers.iter().any(|header| {
                            header.key == key && header.value == Some(value.as_bytes())
                        })
                    })
                },
            };
            let control = MappingControl::for_attempt(Cancellation::from(&self.cancel));
            match route.decode(&meta, bytes, &control) {
                Ok(Some(event)) => (
                    Some(NorthwardInput::broker(position, bytes, Ok(event))?),
                    mode,
                ),
                Ok(None) => (None, mode),
                Err(error) if route.reliable() && error.permanent() => (
                    Some(NorthwardInput::broker(
                        position,
                        bytes,
                        Err(Refusal::Malformed),
                    )?),
                    mode,
                ),
                Err(error) => {
                    warn!(topic=%key.0, %error, "Kafka downlink decode was not admitted");
                    (
                        None,
                        if !route.reliable()
                            && (route.ack_policy == AckPolicy::Always
                                || route.failure_policy == FailurePolicy::Drop)
                        {
                            mode
                        } else {
                            Disposition::Retry
                        },
                    )
                }
            }
        };
        Ok(PendingOffset {
            key,
            value: message.offset(),
            input,
            successful,
            credit,
        })
    }

    async fn forward(&self, mut offset: PendingOffset) -> (PendingOffset, Disposition) {
        let action = if let Some(input) = offset.input.take() {
            match time::timeout(
                Duration::from_millis(self.limits.registration_ms as u64),
                self.ingress.forward(input),
            )
            .await
            {
                Ok(Ok(IngressReceipt::Registered(operation))) => {
                    tracing::debug!(%operation,topic=%offset.key.0,partition=offset.key.1,offset=offset.value,
                        "Kafka record linked to a registered operation");
                    offset.successful
                }
                Ok(Ok(
                    IngressReceipt::Rejected(rejection) | IngressReceipt::InvalidPayload(rejection),
                )) => {
                    warn!(%rejection,topic=%offset.key.0,partition=offset.key.1,offset=offset.value,
                        "Kafka refusal retained");
                    offset.successful
                }
                Ok(Ok(IngressReceipt::Queued)) => offset.successful,
                Ok(Ok(IngressReceipt::Unavailable | IngressReceipt::Unknown))
                | Ok(Err(_))
                | Err(_) => Disposition::Retry,
            }
        } else {
            offset.successful
        };
        if action == Disposition::Retry {
            time::sleep(POLL_INTERVAL).await;
        }
        (offset, action)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Disposition {
    Commit,
    Retry,
    External,
}

struct PendingOffset {
    key: (String, i32),
    value: i64,
    input: Option<NorthwardInput>,
    successful: Disposition,
    credit: ByteLease,
}

impl PendingOffset {
    fn coordinate_bytes(topic_capacity: usize) -> usize {
        size_of::<Self>() + 2 * topic_capacity + 512
    }
}

enum PartitionPause {
    Pending,
    AwaitingRevocation { _credit: ByteLease },
}

/// One eager assignment owns both the per-partition pause and the aggregate
/// receive window. A revocation retires both together on the polling thread.
#[derive(Default)]
struct PartitionWindow {
    active: BTreeMap<(String, i32), PartitionPause>,
    saturated: bool,
}

impl PartitionWindow {
    fn pause(
        &mut self,
        consumer: &BaseConsumer<OffsetAssignment>,
        key: &(String, i32),
        maximum: usize,
    ) -> NorthwardResult<()> {
        if self.saturated {
            return Err(runtime_error(
                "Kafka delivered data across a saturated window",
            ));
        }
        let Entry::Vacant(slot) = self.active.entry(key.clone()) else {
            return Err(runtime_error(
                "Kafka delivered data across a paused partition",
            ));
        };
        slot.insert(PartitionPause::Pending);
        let mut one = TopicPartitionList::new();
        one.add_partition(&key.0, key.1);
        consumer
            .pause(&one)
            .map_err(|error| NativeFailure::new("pause pending partition", error))?;
        if self.active.len() >= maximum {
            let all = consumer
                .assignment()
                .map_err(|e| NativeFailure::new("read assignment", e))?;
            consumer
                .pause(&all)
                .map_err(|e| NativeFailure::new("pause saturated assignment", e))?;
            self.saturated = true;
        }
        Ok(())
    }

    fn settle(
        &mut self,
        consumer: &BaseConsumer<OffsetAssignment>,
        offset: PendingOffset,
        disposition: Disposition,
    ) -> NorthwardResult<()> {
        let Some(pause @ PartitionPause::Pending) = self.active.get_mut(&offset.key) else {
            return Err(runtime_error(
                "Kafka receipt does not belong to an active partition",
            ));
        };
        let (topic, partition) = &offset.key;
        let mut released = TopicPartitionList::new();
        match disposition {
            Disposition::Commit => {
                let next = offset
                    .value
                    .checked_add(1)
                    .ok_or_else(|| runtime_error("Kafka offset overflow"))?;
                released
                    .add_partition_offset(topic, *partition, Offset::Offset(next))
                    .map_err(|e| NativeFailure::new("prepare offset commit", e))?;
                match consumer.commit(&released, CommitMode::Sync) {
                    Ok(()) => {}
                    Err(KafkaError::ConsumerCommit(
                        RDKafkaErrorCode::RebalanceInProgress
                        | RDKafkaErrorCode::AssignmentLost
                        | RDKafkaErrorCode::IllegalGeneration
                        | RDKafkaErrorCode::UnknownMemberId,
                    )) => {
                        // Commit can fail before librdkafka reports the revocation.
                        // A different receipt may open the window in the meantime.
                        // Keep the coordinate charged and paused until the epoch changes.
                        let mut credit = offset.credit;
                        if !credit.shrink_to(PendingOffset::coordinate_bytes(topic.capacity())) {
                            return Err(runtime_error("Kafka paused coordinate lacks its charge"));
                        }
                        *pause = PartitionPause::AwaitingRevocation { _credit: credit };
                        return Ok(());
                    }
                    Err(error) => {
                        return Err(NativeFailure::new("commit confirmed offset", error).into())
                    }
                }
            }
            Disposition::Retry => {
                consumer
                    .seek(
                        topic,
                        *partition,
                        Offset::Offset(offset.value),
                        OFFSET_LOOKUP,
                    )
                    .map_err(|e| NativeFailure::new("restore unconfirmed offset", e))?;
                released.add_partition(topic, *partition);
            }
            Disposition::External => {
                released.add_partition(topic, *partition);
            }
        }
        self.active.remove(&offset.key);
        if self.saturated {
            let all = consumer
                .assignment()
                .map_err(|e| NativeFailure::new("read resumed assignment", e))?;
            released = TopicPartitionList::new();
            for part in all.elements() {
                if !self
                    .active
                    .contains_key(&(part.topic().to_owned(), part.partition()))
                {
                    released.add_partition(part.topic(), part.partition());
                }
            }
            self.saturated = false;
        }
        consumer
            .resume(&released)
            .map_err(|e| NativeFailure::new("resume settled partition", e))?;
        Ok(())
    }
}

/// Admit count before iterating and count invalid UTF-8 and null values as native headers.
fn admit_headers(headers: Option<&impl Headers>, limits: KafkaHeaderLimits) -> NorthwardResult<()> {
    let Some(headers) = headers else {
        return Ok(());
    };
    if headers.count() > limits.max_count {
        return Err(NorthwardError::ResourceExhausted {
            resource: "Kafka downlink header count".into(),
        });
    }
    headers.iter().try_fold(0usize, |bytes, header| {
        bytes
            .checked_add(header.key.len())
            .and_then(|bytes| bytes.checked_add(header.value.map_or(0, <[u8]>::len)))
            .filter(|bytes| *bytes <= limits.max_bytes)
            .ok_or_else(|| NorthwardError::ResourceExhausted {
                resource: "Kafka downlink header bytes".into(),
            })
    })?;
    Ok(())
}

/// Establishes a recovery cursor before the first record in a newly assigned partition.
struct OffsetAssignment {
    routes: Arc<DownlinkRouteTable>,
    cancel: CancellationToken,
    closing: AtomicBool,
    failure: Mutex<Option<NorthwardError>>,
    assignment: WatchSender<Assignment>,
    epoch: AtomicU64,
}

impl OffsetAssignment {
    fn can_consume(&self) -> bool {
        *self.assignment.borrow() == Assignment::Positioned
    }

    fn check_failure(&self) -> NorthwardResult<()> {
        match self
            .failure
            .lock()
            .map_err(|_| runtime_error("Kafka assignment failure owner is poisoned"))?
            .take()
        {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn assign(
        &self,
        consumer: &BaseConsumer<Self>,
        partitions: &TopicPartitionList,
    ) -> NorthwardResult<()> {
        if partitions.count() == 0 {
            // A legitimate standby member must not churn the consumer group or
            // expose the initial readiness signal before enrollment is verified.
            consumer
                .assign(partitions)
                .map_err(|e| NativeFailure::new("assign standby member", e))?;
            if self.cancel.is_cancelled() || consumer.assignment_lost() {
                return Err(NorthwardError::NotConnected);
            }
            self.assignment
                .send(Assignment::Standby)
                .map_err(|_| NorthwardError::NotConnected)?;
            info!("Kafka downlink is waiting for partitions on the current consumer");
            return Ok(());
        }
        let deadline = Instant::now() + OFFSET_LOOKUP;
        let remaining = || {
            deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| runtime_error("Kafka assignment lookup deadline elapsed"))
        };
        let committed = consumer
            .committed_offsets(partitions.clone(), remaining()?)
            .map_err(|error| {
                NorthwardError::from(NativeFailure::new("read committed offsets", error))
            })?;
        let mut assignment = partitions.clone();
        let mut initial = TopicPartitionList::new();
        for partition in committed.elements() {
            if self.cancel.is_cancelled() {
                return Err(NorthwardError::NotConnected);
            }
            partition.error().map_err(|error| {
                NorthwardError::from(NativeFailure::new("read partition offset", error))
            })?;
            let topic = partition.topic();
            let index = partition.partition();
            let offset = match partition.offset() {
                offset @ Offset::Offset(_) => offset,
                Offset::Invalid => {
                    let route = self.routes.topic(topic).ok_or_else(|| {
                        runtime_error("Kafka assignment contains an unconfigured topic")
                    })?;
                    if route.ack_policy == AckPolicy::Never {
                        // Manual/external acknowledgement retains the configured no-commit policy.
                        Offset::End
                    } else {
                        let (_, end) = consumer
                            .fetch_watermarks(topic, index, remaining()?)
                            .map_err(|error| {
                                NorthwardError::from(NativeFailure::new(
                                    "read initial partition end",
                                    error,
                                ))
                            })?;
                        let offset = Offset::Offset(end);
                        initial
                            .add_partition_offset(topic, index, offset)
                            .map_err(|error| {
                                NorthwardError::from(NativeFailure::new(
                                    "prepare initial offset",
                                    error,
                                ))
                            })?;
                        offset
                    }
                }
                _ => {
                    return Err(runtime_error(
                        "Kafka returned an invalid committed position",
                    ))
                }
            };
            assignment
                .set_partition_offset(topic, index, offset)
                .map_err(|error| {
                    NorthwardError::from(NativeFailure::new("set assignment offset", error))
                })?;
        }
        consumer.assign(&assignment).map_err(|error| {
            NorthwardError::from(NativeFailure::new("assign partitions", error))
        })?;
        if initial.count() > 0 {
            if self.cancel.is_cancelled() || consumer.assignment_lost() {
                return Err(NorthwardError::NotConnected);
            }
            // Preserve latest-only initial enrollment, then recover from the durable cursor.
            consumer
                .commit(&initial, CommitMode::Sync)
                .map_err(|error| {
                    NorthwardError::from(NativeFailure::new("commit initial offsets", error))
                })?;
            let verified = consumer
                .committed_offsets(initial.clone(), remaining()?)
                .map_err(|error| {
                    NorthwardError::from(NativeFailure::new("verify initial offsets", error))
                })?;
            for seed in initial.elements() {
                let actual = verified
                    .find_partition(seed.topic(), seed.partition())
                    .ok_or_else(|| runtime_error("Kafka initial partition offset is absent"))?;
                actual.error().map_err(|error| {
                    NorthwardError::from(NativeFailure::new(
                        "verify initial partition offset",
                        error,
                    ))
                })?;
                if actual.offset() != seed.offset() {
                    return Err(runtime_error(
                        "Kafka initial partition offset is unconfirmed",
                    ));
                }
            }
        }
        if self.cancel.is_cancelled() || consumer.assignment_lost() {
            return Err(NorthwardError::NotConnected);
        }
        // librdkafka resets only the group pause on reassignment. An application
        // pause for a retired receipt must not strand the new durable cursor.
        consumer
            .resume(&assignment)
            .map_err(|error| NativeFailure::new("resume assigned partitions", error))?;
        self.assignment
            .send(Assignment::Positioned)
            .map_err(|_| NorthwardError::NotConnected)
    }
}

impl ClientContext for OffsetAssignment {}

impl ConsumerContext for OffsetAssignment {
    fn rebalance(
        &self,
        consumer: &BaseConsumer<Self>,
        code: RDKafkaRespErr,
        partitions: &mut TopicPartitionList,
    ) {
        let result = match code {
            RDKafkaRespErr::RD_KAFKA_RESP_ERR__ASSIGN_PARTITIONS
                if self.cancel.is_cancelled() || self.closing.load(Ordering::Acquire) =>
            {
                consumer.unassign().map_err(|error| {
                    NorthwardError::from(NativeFailure::new("decline closing assignment", error))
                })
            }
            RDKafkaRespErr::RD_KAFKA_RESP_ERR__ASSIGN_PARTITIONS => {
                self.assign(consumer, partitions)
            }
            RDKafkaRespErr::RD_KAFKA_RESP_ERR__REVOKE_PARTITIONS => {
                self.assignment.send_if_modified(Assignment::revoke);
                let retired = self
                    .epoch
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1));
                consumer
                    .unassign()
                    .map_err(|error| {
                        NorthwardError::from(NativeFailure::new("revoke assignment", error))
                    })
                    .and_then(|()| {
                        retired
                            .map(|_| ())
                            .map_err(|_| runtime_error("Kafka assignment generation exhausted"))
                    })
            }
            other => {
                let _ = consumer.unassign();
                Err(runtime_error(format!("Kafka rebalance failed: {other:?}")))
            }
        };
        if let Err(error) = result {
            let _ = consumer.unassign();
            if !matches!(error, NorthwardError::NotConnected) || !self.cancel.is_cancelled() {
                if let Ok(mut failure) = self.failure.lock() {
                    *failure = Some(error);
                }
            }
        }
    }
}

/// Drive the C close queue to a terminal state before releasing the owned worker.
fn close_consumer(consumer: BaseConsumer<OffsetAssignment>) -> NorthwardResult<()> {
    consumer.context().closing.store(true, Ordering::Release);
    let close = consumer.close_queue();
    if close.is_ok() {
        while !consumer.closed() {
            consumer.poll(POLL_INTERVAL);
        }
    }
    let rebalance = consumer.context().check_failure();
    drop(consumer);
    close.map_err(|error| NorthwardError::ShutdownIncomplete {
        reason: format!("Kafka consumer close was not confirmed: {error}"),
    })?;
    rebalance.map_err(|error| NorthwardError::ShutdownIncomplete {
        reason: format!("Kafka closing assignment failed: {error}"),
    })
}

fn runtime_error(reason: impl Into<String>) -> NorthwardError {
    NorthwardError::RuntimeError {
        reason: reason.into(),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/assignment.rs"]
mod assignment_tests;

#[cfg(test)]
#[path = "../../tests/unit/partition_window.rs"]
mod partition_window;

#[cfg(test)]
mod header_tests {
    use super::*;
    use rdkafka::message::{Header, OwnedHeaders};

    #[test]
    fn native_header_count_and_bytes_include_null_and_binary_values() -> NorthwardResult<()> {
        let headers = OwnedHeaders::new()
            .insert(Header {
                key: "route",
                value: Some(&b"\xff"[..]),
            })
            .insert(Header {
                key: "kind",
                value: None::<&[u8]>,
            });
        let limits = KafkaHeaderLimits {
            max_count: 2,
            max_bytes: 10,
        };
        admit_headers(Some(&headers), limits)?;
        assert!(matches!(
            admit_headers(Some(&headers), KafkaHeaderLimits { max_count: 1, ..limits }),
            Err(NorthwardError::ResourceExhausted { resource }) if resource == "Kafka downlink header count"
        ));
        assert!(matches!(
            admit_headers(Some(&headers), KafkaHeaderLimits { max_bytes: 9, ..limits }),
            Err(NorthwardError::ResourceExhausted { resource }) if resource == "Kafka downlink header bytes"
        ));
        Ok(())
    }
}
