//! Kafka downlink owns each assignment, durable receipt, and offset commit on one native worker.

use super::{
    config::{KafkaConnectionConfig, KafkaHeaderLimits},
    error::{classify, NativeFailure},
    session::build_client_config_base,
};
use ng_gateway_northward_codec::downlink::{
    AckPolicy, DownlinkMessageMeta, DownlinkRouteTable, FailurePolicy,
};
use ng_gateway_runtime::admission::{native::NativeJoinScope, ByteBudget};
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    northward::event_ingress::NorthwardEventSender,
    northward::{NorthwardEvent, NorthwardIngress},
    retry::{RetryController, RetryDecision},
    supervision::state::FailureKind,
};

use rdkafka::{
    client::ClientContext,
    consumer::{BaseConsumer, CommitMode, Consumer, ConsumerContext},
    error::{KafkaError, RDKafkaErrorCode},
    message::{BorrowedMessage, Headers},
    types::RDKafkaRespErr,
    Message, Offset, TopicPartitionList,
};
use std::{
    io, str,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::Builder,
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::oneshot};
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Poll wakes on native activity and otherwise bounds cancellation observation.
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Bound the coordinator and partition lookup phase of one assignment.
const OFFSET_LOOKUP: Duration = Duration::from_secs(10);
/// Limit the delivery observer independently of Core's admitted operation lifetime.
const CONTROL_RECEIPT_WAIT: Duration = Duration::from_secs(120);

/// Routing and header admission frozen for one active configuration.
#[derive(Clone)]
pub(super) struct ConsumerPlan {
    pub routes: Arc<DownlinkRouteTable>,
    pub headers: KafkaHeaderLimits,
}

/// Retains the worker through native close and its actual join.
pub(super) struct ConsumerOwner {
    scope: NativeJoinScope,
    exited: oneshot::Receiver<io::Result<()>>,
    outcome: oneshot::Receiver<NorthwardResult<()>>,
    failure: oneshot::Receiver<NorthwardError>,
}

impl ConsumerOwner {
    /// Admit one native worker for a downlink attempt before subscribing.
    pub(super) async fn start(
        original: &ByteBudget,
        app_id: i32,
        connection: KafkaConnectionConfig,
        plan: ConsumerPlan,
        ingress: NorthwardEventSender,
        retry: RetryController,
        cancel: CancellationToken,
    ) -> NorthwardResult<Self> {
        let runtime = Handle::current();
        let scope = NativeJoinScope::new(&runtime, original, 1)
            .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;
        let worker = ConsumerWorker {
            app_id,
            connection,
            routes: plan.routes,
            headers: plan.headers,
            ingress,
            retry,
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
                    let _ = complete.send(worker.run(failed));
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
        })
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
    retry: RetryController,
    runtime: Handle,
    cancel: CancellationToken,
}

impl ConsumerWorker {
    fn run(mut self, failed: oneshot::Sender<NorthwardError>) -> NorthwardResult<()> {
        while !self.cancel.is_cancelled() {
            let (operation, closed) = self.subscribe();
            let error = match operation {
                Ok(()) => return closed,
                Err(error) => error,
            };
            if closed.is_err() || classify(&error) != FailureKind::Retryable {
                let _ = failed.send(error);
                return closed;
            }
            warn!(app_id=self.app_id, %error, "Kafka downlink attempt failed");
            let RetryDecision::RetryAfter(delay) = self.retry.on_failure() else {
                let _ = failed.send(error);
                return Ok(());
            };
            self.runtime.block_on(async {
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => {},
                    _ = tokio::time::sleep(delay) => {},
                }
            });
        }
        Ok(())
    }

    fn subscribe(&self) -> (NorthwardResult<()>, NorthwardResult<()>) {
        let mut config = build_client_config_base(self.app_id, &self.connection);
        config
            .set("group.id", format!("ng-gateway-plugin-{}", self.app_id))
            .set("group.protocol", "classic")
            .set("partition.assignment.strategy", "range")
            .set("enable.auto.commit", "false")
            .set("enable.auto.offset.store", "false")
            .set("auto.offset.reset", "error");
        let consumer: BaseConsumer<OffsetAssignment> =
            match config.create_with_context(OffsetAssignment {
                routes: Arc::clone(&self.routes),
                cancel: self.cancel.clone(),
                closing: AtomicBool::new(false),
                failure: Mutex::new(None),
            }) {
                Ok(consumer) => consumer,
                Err(error) => {
                    return (
                        Err(NativeFailure::new("create consumer", error).into()),
                        Ok(()),
                    );
                }
            };
        let topics: Vec<_> = self.routes.topics().iter().map(String::as_str).collect();
        let result = consumer
            .subscribe(&topics)
            .map_err(|error| NorthwardError::from(NativeFailure::new("subscribe", error)))
            .and_then(|()| self.consume(&consumer));
        let closed = close_consumer(consumer);
        (result, closed)
    }

    fn consume(&self, consumer: &BaseConsumer<OffsetAssignment>) -> NorthwardResult<()> {
        while !self.cancel.is_cancelled() {
            let polled = consumer.poll(POLL_INTERVAL);
            consumer.context().check_failure()?;
            let message = match polled {
                Some(Ok(message)) => message,
                // librdkafka reports these connection advisories before trying
                // another broker address. Keep its address and reconnect state.
                Some(Err(KafkaError::MessageConsumption(
                    RDKafkaErrorCode::BrokerTransportFailure | RDKafkaErrorCode::AllBrokersDown,
                )))
                | None => continue,
                Some(Err(error)) => {
                    return Err(NorthwardError::from(NativeFailure::new("poll", error)))
                }
            };
            if self.cancel.is_cancelled() {
                break;
            }
            if consumer.assignment_lost() {
                return Err(runtime_error("Kafka assignment lost before processing"));
            }
            if self.process(&message)? && !self.cancel.is_cancelled() {
                // A classic range assignment changes through this worker's poll callbacks.
                // The broker also fences the synchronous commit against its current generation.
                if consumer.assignment_lost() {
                    return Err(runtime_error("Kafka assignment lost before commit"));
                }
                consumer
                    .commit_message(&message, CommitMode::Sync)
                    .map_err(|error| {
                        NorthwardError::from(NativeFailure::new("commit message", error))
                    })?;
            }
        }
        Ok(())
    }

    fn process(&self, message: &BorrowedMessage<'_>) -> NorthwardResult<bool> {
        let route = self
            .routes
            .topic(message.topic())
            .ok_or_else(|| runtime_error("Kafka delivered a topic outside the active routes"))?;
        let commit = route.ack_policy != AckPolicy::Never;
        let headers = message.headers();
        let decoded = admit_headers(headers, self.headers).and_then(|()| {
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
            let control = ng_gateway_northward_codec::mapping::control::MappingControl::for_attempt(
                ng_gateway_sdk::cancellation::Cancellation::from(&self.cancel),
            );
            route
                .decode(&meta, message.payload().unwrap_or(&[]), &control)
                .map_err(|error| runtime_error(format!("Kafka downlink decode failed: {error}")))
        });
        match decoded {
            Ok(Some(event)) => self.forward(event).map(|forwarded| forwarded && commit),
            Ok(None) => Ok(commit),
            Err(error)
                if route.ack_policy == AckPolicy::OnSuccess
                    && route.failure_policy == FailurePolicy::Error =>
            {
                Err(error)
            }
            Err(error) => {
                warn!(topic=message.topic(), %error, "Kafka downlink refused a record");
                Ok(commit)
            }
        }
    }

    fn forward(&self, event: NorthwardEvent) -> NorthwardResult<bool> {
        let (event, receipt) = NorthwardIngress::awaiting_durable_control(event);
        self.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => Ok(false),
                result = tokio::time::timeout(CONTROL_RECEIPT_WAIT, async {
                    self.ingress.send(event).await.map_err(|_| NorthwardError::NotConnected)?;
                    if let Some(receipt) = receipt {
                        receipt.await.map_err(|_| runtime_error("Kafka control was not durably accepted"))?;
                    }
                    Ok::<_, NorthwardError>(())
                }) => {
                    result.map_err(|_| runtime_error("Kafka durable control receipt timed out"))??;
                    Ok(true)
                }
            }
        })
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
}

impl OffsetAssignment {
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
            return consumer.assign(partitions).map_err(|error| {
                NorthwardError::from(NativeFailure::new("assign empty partition list", error))
            });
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
        Ok(())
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
                consumer.unassign().map_err(|error| {
                    NorthwardError::from(NativeFailure::new("revoke assignment", error))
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
