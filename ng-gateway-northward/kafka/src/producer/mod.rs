//! Native producer ownership, from admission through delivery report and client retirement.

use super::{
    config::{KafkaCompression, KafkaConnectionConfig, KafkaProducerConfig},
    error::NativeFailure,
    handle::OutboundPublish,
    session::build_client_config_base,
};
use mpsc::{error::TryRecvError, Receiver as MpscReceiver};
use ng_gateway_runtime::admission::{native::NativeJoinScope, ByteBudget, ByteLease};
use ng_gateway_sdk::{
    delivery::{output::Output, DeliveryCompletion, DeliveryConfirmation, DeliveryError},
    error::{NorthwardError, NorthwardResult},
    supervision::protocol::{ReconnectHandle, SessionContext},
};
use oneshot::{Receiver, Sender};
use rdkafka::{
    client::ClientContext,
    error::{KafkaError, RDKafkaErrorCode},
    message::{Header, OwnedHeaders},
    producer::{BaseProducer, BaseRecord, DeliveryResult, Producer, ProducerContext, PurgeConfig},
    ClientConfig, Message, Offset,
};
use std::{
    collections::HashMap,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    sync::{Mutex, OnceLock},
    thread::Builder,
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot},
    time,
};
use tokio_util::sync::CancellationToken;

/// Maximum accepted records whose C delivery events have not been retired.
const MAX_PENDING_DELIVERIES: usize = 1024;
/// Bound latency of observing a C delivery event when the mailbox is empty.
const DELIVERY_POLL: Duration = Duration::from_millis(1);
/// Service client diagnostics while no record needs a report.
const IDLE_POLL: Duration = Duration::from_millis(100);

/// Owns one attempt's producer and its original-domain join permission.
pub(super) struct ProducerOwner {
    scope: NativeJoinScope,
    cancel: CancellationToken,
    exited: Receiver<StdResult<()>>,
    outcome: Receiver<NorthwardResult<()>>,
    failure: Receiver<NorthwardError>,
}

impl ProducerOwner {
    /// Confirm creation of the native client before publishing the handle.
    pub(super) async fn start(
        original: &ByteBudget,
        app_id: i32,
        config: ClientConfig,
        rx: MpscReceiver<OutboundPublish>,
        close_timeout: Duration,
        ctx: &SessionContext,
    ) -> NorthwardResult<Self> {
        let runtime = Handle::current();
        let scope = NativeJoinScope::new(&runtime, original, 1)
            .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;
        let cancel = ctx.cancel.child_token();
        let revoke = cancel.clone();
        let worker_cancel = cancel.clone();
        let reconnect = ctx.reconnect.clone();
        let span = ctx.span.clone();
        let (ready, startup) = oneshot::channel();
        let (complete, outcome) = oneshot::channel();
        let (failed, failure) = oneshot::channel();
        let exited = scope
            .spawn(
                Builder::new().name(format!("ng-kafka-uplink-{app_id}")),
                move || revoke.cancel(),
                move || {
                    let _span = span.enter();
                    let result = match NativeProducer::new(&config) {
                        Ok(producer) => {
                            // Native construction proves no broker connection. Require
                            // metadata from this exact client before publishing its handle.
                            let available = producer
                                .client
                                .client()
                                .fetch_metadata(None, Duration::from_secs(10))
                                .map_err(|error| {
                                    NorthwardError::from(NativeFailure::new(
                                        "producer metadata",
                                        error,
                                    ))
                                })
                                .and_then(|metadata| {
                                    if metadata.brokers().is_empty() {
                                        Err(NorthwardError::NotConnected)
                                    } else {
                                        Ok(())
                                    }
                                });
                            let usable = available.is_ok();
                            if ready.send(available).is_ok() && usable {
                                producer.run(
                                    rx,
                                    &runtime,
                                    &reconnect,
                                    &worker_cancel,
                                    close_timeout,
                                    failed,
                                )
                            } else {
                                producer.close(close_timeout)
                            }
                        }
                        Err(error) => {
                            let _ = ready.send(Err(error));
                            Ok(())
                        }
                    };
                    let _ = complete.send(result);
                },
            )
            .await
            .map_err(|error| NorthwardError::RuntimeError {
                reason: format!("Kafka producer worker admission failed: {error}"),
            })?;
        let mut owner = Self {
            scope,
            cancel,
            exited,
            outcome,
            failure,
        };
        let ready = startup.await.unwrap_or_else(|_| {
            Err(NorthwardError::RuntimeError {
                reason: "Kafka producer worker exited during startup".into(),
            })
        });
        if let Err(error) = ready {
            owner.shutdown().await?;
            return Err(error);
        }
        Ok(owner)
    }

    /// Observe the reported operation failure or wait for the worker to exit.
    ///
    /// The producer reports an operation failure before it starts closing the
    /// native client. Use [`Self::shutdown`] to join and confirm cleanup.
    pub(super) async fn finished(&mut self) -> NorthwardResult<()> {
        if let Ok(error) = (&mut self.failure).await {
            return Err(error);
        }
        (&mut self.exited)
            .await
            .map_err(|error| shutdown_error(format!("Kafka producer exit unavailable: {error}")))?
            .map_err(|error| shutdown_error(format!("Kafka producer worker failed: {error}")))
    }

    /// Stop new submission and wait for the callback drain, client destruction and OS join.
    pub(super) async fn shutdown(&mut self) -> NorthwardResult<()> {
        self.cancel.cancel();
        self.scope.shutdown().await.map_err(|error| {
            shutdown_error(format!("Kafka producer worker join failed: {error}"))
        })?;
        (&mut self.outcome)
            .await
            .map_err(|_| shutdown_error("Kafka producer worker outcome unavailable"))?
    }
}

impl Drop for ProducerOwner {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// A delivery token is an integer, so native destruction without a report
/// cannot leak a Rust pointer or the budget owner behind it.
struct NativeProducer {
    /// Field order keeps pending credit live through native client destruction.
    client: BaseProducer<DeliveryContext>,
    pending: HashMap<usize, PendingDelivery>,
    next_token: usize,
}

struct PendingDelivery {
    completion: DeliveryCompletion,
    credit: ByteLease,
}

struct DeliveryReport {
    token: usize,
    position: Option<(i32, i64)>,
    error: Option<KafkaError>,
}

struct Reports {
    ready: Vec<DeliveryReport>,
    overflowed: bool,
    /// First static native refusal remains available through callback retirement.
    failure: Option<NativeFailure>,
}

struct DeliveryContext {
    reports: Mutex<Reports>,
    /// Optional observation of the native broker's confirmed record coordinates.
    observe_ack: OnceLock<Box<dyn Fn(i32, i64) + Send + Sync>>,
}

impl ClientContext for DeliveryContext {
    fn error(&self, error: KafkaError, reason: &str) {
        let failure = NativeFailure::reported(error, reason);
        if failure.is_terminal() {
            // The owner detects a poisoned mutex after polling, as for delivery reports.
            if let Ok(mut reports) = self.reports.lock() {
                if reports.failure.is_none() {
                    reports.failure = Some(failure);
                }
            }
        } else {
            tracing::warn!(reason, "Kafka native producer connection advisory");
        }
    }
}

impl ProducerContext for DeliveryContext {
    type DeliveryOpaque = usize;

    fn delivery(&self, result: &DeliveryResult<'_>, token: usize) {
        // Only the BaseProducer owner drives this callback. A poisoned report
        // buffer is also detected by that owner immediately after polling.
        let Ok(mut reports) = self.reports.lock() else {
            return;
        };
        if reports.ready.len() == MAX_PENDING_DELIVERIES {
            reports.overflowed = true;
            return;
        }
        reports.ready.push(DeliveryReport {
            token,
            position: result
                .as_ref()
                .ok()
                .map(|message| (message.partition(), message.offset())),
            error: result.as_ref().err().map(|(error, _)| error.clone()),
        });
        if let (Some(observe), Ok(message)) = (self.observe_ack.get(), result) {
            observe(message.partition(), message.offset());
        }
    }
}

impl NativeProducer {
    fn new(config: &ClientConfig) -> NorthwardResult<Self> {
        let refused = |_| NorthwardError::MemoryAdmission {
            kind: StdErrorKind::OutOfMemory,
        };
        let mut pending = HashMap::new();
        pending
            .try_reserve(MAX_PENDING_DELIVERIES)
            .map_err(refused)?;
        let mut ready = Vec::new();
        ready
            .try_reserve_exact(MAX_PENDING_DELIVERIES)
            .map_err(refused)?;
        let client = config
            .create_with_context(DeliveryContext {
                reports: Mutex::new(Reports {
                    ready,
                    overflowed: false,
                    failure: None,
                }),
                observe_ack: OnceLock::new(),
            })
            .map_err(|error| NorthwardError::from(NativeFailure::new("create producer", error)))?;
        Ok(Self {
            client,
            pending,
            next_token: 1,
        })
    }

    fn enqueue(&mut self, request: OutboundPublish) -> Result<(), KafkaError> {
        if self.pending.len() >= MAX_PENDING_DELIVERIES {
            request.completion.complete(Err(queue_refused()));
            return Err(KafkaError::MessageProduction(RDKafkaErrorCode::QueueFull));
        }
        // Never reuse a still-owned token, including at integer wraparound.
        while self.pending.contains_key(&self.next_token) {
            self.next_token = self.next_token.wrapping_add(1);
        }
        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1);

        let OutboundPublish {
            message,
            queued,
            native,
            completion,
            deadline,
        } = request;
        let mut headers = OwnedHeaders::new_with_capacity(message.headers.len());
        for (name, value) in &message.headers {
            headers = headers.insert(Header {
                key: name.as_str(),
                value: Some(value.as_bytes()),
            });
        }
        let mut record = BaseRecord::with_opaque_to(&message.topic, token)
            .key(message.key.as_str())
            .payload(message.payload.as_slice())
            .headers(headers);
        if let Some(timestamp) = message.ts_ms {
            record = record.timestamp(timestamp);
        }
        if Instant::now() >= deadline {
            completion.complete(Err(DeliveryError::TimedOut));
            return Ok(());
        }
        // On refusal rdkafka returns the same record, including its headers.
        let result = self.client.send(record).map_err(|(error, _)| error);
        drop(message);
        drop(queued);
        match result {
            Ok(()) => {
                self.pending.insert(
                    token,
                    PendingDelivery {
                        completion,
                        credit: native,
                    },
                );
                Ok(())
            }
            Err(error) => {
                drop(native);
                let failure = match error {
                    KafkaError::MessageProduction(RDKafkaErrorCode::QueueFull) => queue_refused(),
                    KafkaError::MessageProduction(RDKafkaErrorCode::MessageSizeTooLarge) => {
                        DeliveryError::UnsentPayloadTooLarge
                    }
                    _ => NativeFailure::new("enqueue", error.clone()).into(),
                };
                completion.complete(Err(failure));
                Err(error)
            }
        }
    }

    fn poll(
        &mut self,
        timeout: Duration,
        reconnect: Option<&ReconnectHandle>,
    ) -> NorthwardResult<()> {
        self.client.poll(timeout);
        self.settle_reports(reconnect)
    }

    fn settle_reports(&mut self, reconnect: Option<&ReconnectHandle>) -> NorthwardResult<()> {
        // The C delivery event still owns the record during the callback.
        // Only settle once poll/flush has returned and destroyed that event.
        let mut reports = self
            .client
            .context()
            .reports
            .lock()
            .map_err(|_| shutdown_error("Kafka delivery report buffer unavailable"))?;
        let mut incomplete = reports.overflowed;
        let failure = reports.failure.clone();
        for report in reports.ready.drain(..) {
            let Some(PendingDelivery { completion, credit }) = self.pending.remove(&report.token)
            else {
                incomplete = true;
                continue;
            };
            if let (Some(log), Some((partition, offset))) = (&completion.observer, report.position)
            {
                match Offset::from_raw(offset) {
                    Offset::Offset(n) if n >= 0 => log.retain(Output::Kafka {
                        partition,
                        offset: Some(n),
                    }),
                    Offset::Invalid => log.retain(Output::Kafka {
                        partition,
                        offset: None,
                    }),
                    _ => log.mark_gap(),
                }
            }
            let outcome = match report.error {
                None => Ok(DeliveryConfirmation::BrokerAcknowledged),
                // This one was already handed to librdkafka. The error is a
                // terminal payload verdict, never proof for automatic splitting.
                Some(error)
                    if error.rdkafka_error_code()
                        == Some(RDKafkaErrorCode::MessageSizeTooLarge) =>
                {
                    Err(DeliveryError::PayloadRejected(error.to_string()))
                }
                Some(error) => {
                    let native = NativeFailure::new("delivery", error.clone());
                    if failure.is_none() && !native.is_terminal() {
                        if let Some(reconnect) = reconnect {
                            let _ = reconnect.try_request_reconnect(error.to_string());
                        }
                    }
                    match (failure.as_ref(), error.rdkafka_error_code()) {
                        // A producer-wide refusal can stop the client but does
                        // not disprove an earlier broker-side effect.
                        (
                            _,
                            Some(
                                RDKafkaErrorCode::PurgeInflight | RDKafkaErrorCode::MessageTimedOut,
                            ),
                        ) => Err(DeliveryError::OutcomeUnknown),
                        (Some(failure), _) => Err(failure.clone().into()),
                        (_, Some(RDKafkaErrorCode::PurgeQueue)) => Err(DeliveryError::Disconnected),
                        _ => Err(native.into()),
                    }
                }
            };
            drop(credit);
            completion.complete(outcome);
        }
        if incomplete {
            return Err(shutdown_error(
                "Kafka delivery report does not match an accepted record",
            ));
        }
        Ok(())
    }

    fn run(
        mut self,
        mut rx: MpscReceiver<OutboundPublish>,
        runtime: &Handle,
        reconnect: &ReconnectHandle,
        cancel: &CancellationToken,
        close_timeout: Duration,
        failed: Sender<NorthwardError>,
    ) -> NorthwardResult<()> {
        let result = self.publish(&mut rx, runtime, reconnect, cancel);
        rx.close();
        while let Ok(request) = rx.try_recv() {
            request
                .completion
                .complete(Err(DeliveryError::Disconnected));
        }
        if let Err(error) = result {
            let _ = failed.send(error);
        }
        self.close(close_timeout)
    }

    fn publish(
        &mut self,
        rx: &mut MpscReceiver<OutboundPublish>,
        runtime: &Handle,
        reconnect: &ReconnectHandle,
        cancel: &CancellationToken,
    ) -> NorthwardResult<()> {
        while !cancel.is_cancelled() {
            let full = self.pending.len() == MAX_PENDING_DELIVERIES;
            self.poll(
                if full { DELIVERY_POLL } else { Duration::ZERO },
                Some(reconnect),
            )?;
            let failure = self
                .client
                .context()
                .reports
                .lock()
                .map_err(|_| shutdown_error("Kafka native failure buffer unavailable"))?
                .failure
                .clone();
            if let Some(failure) = failure {
                return Err(failure.into());
            }
            if self.pending.len() == MAX_PENDING_DELIVERIES {
                continue;
            }
            let request = match rx.try_recv() {
                Ok(request) => request,
                Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) => {
                    let interval = if self.pending.is_empty() {
                        IDLE_POLL
                    } else {
                        DELIVERY_POLL
                    };
                    let next = runtime.block_on(async {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => Ok(None),
                            next = time::timeout(interval, rx.recv()) => next,
                        }
                    });
                    match next {
                        Ok(Some(request)) => request,
                        Ok(None) => break,
                        Err(_) => continue,
                    }
                }
            };
            if cancel.is_cancelled() {
                request
                    .completion
                    .complete(Err(DeliveryError::Disconnected));
                break;
            }
            if Instant::now() >= request.deadline {
                request.completion.complete(Err(DeliveryError::TimedOut));
                continue;
            }
            if let Err(error) = self.enqueue(request) {
                if !matches!(
                    error,
                    KafkaError::MessageProduction(
                        RDKafkaErrorCode::QueueFull | RDKafkaErrorCode::MessageSizeTooLarge
                    )
                ) {
                    let failure = NativeFailure::new("enqueue", error);
                    if failure.is_terminal() {
                        return Err(failure.into());
                    }
                    let _ =
                        reconnect.try_request_reconnect(NorthwardError::from(failure).to_string());
                }
            }
        }
        Ok(())
    }

    fn close(mut self, timeout: Duration) -> NorthwardResult<()> {
        // Complete the broker-thread purge before flush can wake producers
        // and bypass linger. The native join remains owned if stop times out.
        self.client.purge(PurgeConfig::default().queue().inflight());
        let flushed = self.client.flush(timeout);
        self.settle_reports(None)?;
        flushed.map_err(|error| {
            shutdown_error(format!(
                "Kafka native purge/flush was not confirmed: {error}"
            ))
        })?;
        if !self.pending.is_empty() {
            return Err(shutdown_error(format!(
                "Kafka producer has {} accepted records without a delivery report",
                self.pending.len()
            )));
        }
        // The client destructor joins librdkafka's threads. If close failed,
        // field order still retains unresolved credits through destruction.
        Ok(())
    }
}

fn shutdown_error(reason: impl Into<String>) -> NorthwardError {
    NorthwardError::ShutdownIncomplete {
        reason: reason.into(),
    }
}

fn queue_refused() -> DeliveryError {
    DeliveryError::Transient("Kafka producer queue refused the record (QueueFull)".into())
}

pub(super) fn build_producer_config(
    app_id: i32,
    connection: &KafkaConnectionConfig,
    producer: &KafkaProducerConfig,
) -> ClientConfig {
    let mut config = build_client_config_base(app_id, connection);
    apply_producer_config(&mut config, producer);
    config
}

fn apply_producer_config(config: &mut ClientConfig, producer: &KafkaProducerConfig) {
    config
        .set("acks", "all")
        .set("enable.idempotence", "true")
        .set(
            "queue.buffering.max.messages",
            MAX_PENDING_DELIVERIES.to_string(),
        )
        .set(
            "compression.type",
            match producer.compression {
                KafkaCompression::None => "none",
                KafkaCompression::Gzip => "gzip",
                KafkaCompression::Snappy => "snappy",
                KafkaCompression::Lz4 => "lz4",
                KafkaCompression::Zstd => "zstd",
            },
        )
        .set("linger.ms", producer.linger_ms.to_string())
        .set(
            "batch.num.messages",
            producer.batch_num_messages.to_string(),
        )
        .set("batch.size", producer.batch_size_bytes.to_string())
        .set(
            "message.timeout.ms",
            producer.message_timeout_ms.to_string(),
        )
        .set(
            "request.timeout.ms",
            producer.request_timeout_ms.to_string(),
        )
        .set(
            "max.in.flight.requests.per.connection",
            producer.max_inflight.to_string(),
        );
}

#[cfg(test)]
#[path = "../../tests/unit/native/mod.rs"]
mod native_tests;
