//! Verify the linked Kafka client and exercise producer delivery at the wire boundary.

use super::{
    apply_producer_config, build_producer_config, DeliveryReport, NativeProducer, PendingDelivery,
    MAX_PENDING_DELIVERIES,
};
use crate::{
    config::{KafkaCompression, KafkaConnectionConfig, KafkaProducerConfig},
    handle::{OutboundMessage, OutboundPublish},
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    delivery::{DeliveryConfirmation, DeliveryError, DeliveryTicket},
    error::NorthwardError,
};
use rdkafka::{
    admin::{AdminClient, AdminOptions, NewTopic, TopicReplication},
    bindings::rd_kafka_resp_err_t,
    client::{ClientContext, DefaultClientContext},
    consumer::{Consumer, StreamConsumer},
    error::{KafkaError, RDKafkaErrorCode},
    message::Headers,
    mocking::MockCluster,
    producer::Producer,
    types::RDKafkaApiKey,
    util, ClientConfig, Message, Offset, TopicPartitionList,
};
use std::{
    error::Error,
    pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::time;

/// A static C refusal keeps its original cause and credit until callback retirement.
#[tokio::test]
async fn first_native_security_failure_survives_callback_retirement_without_false_close_failure(
) -> Result<(), Box<dyn Error>> {
    let cluster = MockCluster::new(1)?;
    let topic = "ng-native-security-failure";
    cluster.create_topic(topic, 1, 1)?;
    cluster.broker_down(1)?;
    let connection = KafkaConnectionConfig {
        bootstrap_servers: cluster.bootstrap_servers(),
        client_id: None,
        security: Default::default(),
    };
    let config = build_producer_config(1, &connection, &KafkaProducerConfig::default());
    let mut producer = NativeProducer::new(&config)?;
    let original = ByteBudget::try_new(65536)?;
    let baseline = original.used_bytes();
    let (publish, observer) = request(&original, 1, topic, "device", "retained")?;
    let retained = publish.native.bytes();
    producer.enqueue(publish)?;
    producer.client.context().error(
        KafkaError::Global(RDKafkaErrorCode::SSL),
        "first certificate refusal",
    );
    producer.client.context().error(
        KafkaError::Global(RDKafkaErrorCode::Authentication),
        "later authentication notice",
    );
    let failure = producer
        .client
        .context()
        .reports
        .lock()
        .map_err(|_| "native failure state poisoned")?
        .failure
        .clone()
        .ok_or("original native security refusal missing")?;
    assert!(matches!(
        NorthwardError::from(failure),
        NorthwardError::TlsError { reason, .. }
            if reason.contains("first certificate refusal")
                && !reason.contains("later authentication notice")
    ));
    assert_eq!(original.used_bytes(), baseline + retained);
    // Failed work cannot turn confirmed native purge/drain into failed closure.
    producer.close(Duration::from_secs(2))?;
    assert!(matches!(
        observer.wait().await,
        Err(DeliveryError::ConfigurationRejected(reason))
            if reason.contains("first certificate refusal")
    ));
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// A client-wide failure can stop future submissions, but cannot tell
/// whether an individual in-flight record reached the broker.
#[tokio::test]
async fn per_record_uncertainty_survives_concurrent_client_failure() -> Result<(), Box<dyn Error>> {
    let cluster = MockCluster::new(1)?;
    let connection = KafkaConnectionConfig {
        bootstrap_servers: cluster.bootstrap_servers(),
        client_id: None,
        security: Default::default(),
    };
    let config = build_producer_config(1, &connection, &KafkaProducerConfig::default());
    let mut producer = NativeProducer::new(&config)?;
    let original = ByteBudget::try_new(65536)?;
    let baseline = original.used_bytes();
    let mut tickets = Vec::new();
    for (token, error) in [
        Some(RDKafkaErrorCode::PurgeInflight),
        Some(RDKafkaErrorCode::MessageTimedOut),
        Some(RDKafkaErrorCode::PurgeQueue),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        let (publish, ticket) = request(&original, token + 1, "reports", "device", "known")?;
        let OutboundPublish {
            native, completion, ..
        } = publish;
        assert!(producer
            .pending
            .insert(
                token,
                PendingDelivery {
                    completion,
                    credit: native
                }
            )
            .is_none());
        tickets.push(ticket);
        producer
            .client
            .context()
            .reports
            .lock()
            .map_err(|_| "poisoned delivery reports")?
            .ready
            .push(DeliveryReport {
                token,
                position: None,
                error: error.map(KafkaError::MessageProduction),
            });
    }
    producer.client.context().error(
        KafkaError::Global(RDKafkaErrorCode::Authentication),
        "terminal client error",
    );
    assert!(original.used_bytes() > baseline);
    producer.settle_reports(None)?;
    assert!(producer.pending.is_empty());
    assert!(producer
        .client
        .context()
        .reports
        .lock()
        .map_err(|_| "poisoned delivery reports")?
        .failure
        .is_some());
    assert_eq!(original.used_bytes(), baseline);
    let mut outcomes = Vec::new();
    for ticket in tickets {
        outcomes.push(ticket.wait().await.map(|receipt| receipt.confirmation));
    }
    producer.close(Duration::from_secs(2))?;
    assert_eq!(outcomes[0], Err(DeliveryError::OutcomeUnknown));
    assert_eq!(outcomes[1], Err(DeliveryError::OutcomeUnknown));
    assert!(matches!(
        &outcomes[2],
        Err(DeliveryError::ConfigurationRejected(_))
    ));
    assert_eq!(outcomes[3], Ok(DeliveryConfirmation::BrokerAcknowledged));
    Ok(())
}

#[path = "real_broker.rs"]
mod real_broker;

#[test]
fn linked_native_build_supports_the_advertised_kafka_configuration() -> Result<(), Box<dyn Error>> {
    let (version, release) = util::get_rdkafka_version();
    assert_eq!((version, release.as_str()), (0x020c01ff, "2.12.1"));
    let features = ClientConfig::new()
        .create_native_config()?
        .get("builtin.features")?;
    eprintln!("librdkafka runtime {release}: {features}");
    ClientConfig::new()
        .set(
            "builtin.features",
            "gzip,snappy,ssl,sasl,lz4,zstd,sasl_plain,sasl_scram",
        )
        .create_native_config()?;
    for (compression, expected) in [
        (KafkaCompression::None, "none"),
        (KafkaCompression::Gzip, "gzip"),
        (KafkaCompression::Snappy, "snappy"),
        (KafkaCompression::Lz4, "lz4"),
        (KafkaCompression::Zstd, "zstd"),
    ] {
        let mut config = ClientConfig::new();
        apply_producer_config(
            &mut config,
            &KafkaProducerConfig {
                compression,
                ..KafkaProducerConfig::default()
            },
        );
        let native = config.create_native_config()?;
        assert_eq!(native.get("compression.type")?, expected);
        assert_eq!(
            native.get("queue.buffering.max.messages")?,
            MAX_PENDING_DELIVERIES.to_string()
        );
    }
    assert!(matches!(
        ClientConfig::new()
            .set("compression.type", "unsupported-codec")
            .create_native_config(),
        Err(KafkaError::ClientConfig(..))
    ));
    Ok(())
}

fn request(
    original: &ByteBudget,
    number: usize,
    topic: &str,
    key: &str,
    payload: &str,
) -> Result<(OutboundPublish, DeliveryTicket), Box<dyn Error>> {
    let id = format!("00000000-0000-4000-8000-{number:012x}").parse()?;
    let (ticket, completion) = DeliveryTicket::pair(id, None);
    let publish = OutboundMessage {
        topic: topic.into(),
        key: key.into(),
        payload: payload.as_bytes().to_vec(),
        headers: [("event_kind".into(), "telemetry".into())].into(),
        ts_ms: None,
    }
    .admit(
        original,
        completion,
        Instant::now() + Duration::from_secs(10),
    )?;
    Ok((publish, ticket))
}

#[derive(Default)]
struct AckCapture(Arc<Mutex<Option<(i32, i64)>>>);

impl AckCapture {
    fn install(producer: &NativeProducer) -> Result<Self, Box<dyn Error>> {
        let capture = Self::default();
        let state = Arc::clone(&capture.0);
        producer
            .client
            .context()
            .observe_ack
            .set(Box::new(move |partition, offset| {
                if let Ok(mut last) = state.lock() {
                    *last = Some((partition, offset));
                }
            }))
            .map_err(|_| "Kafka acknowledgement capture already installed")?;
        Ok(capture)
    }
}

async fn wait_for_ack(
    producer: &mut NativeProducer,
    capture: &AckCapture,
    ticket: DeliveryTicket,
    timeout: Duration,
) -> Result<(i32, i64), Box<dyn Error>> {
    let id = ticket.delivery_id;
    let mut wait = pin::pin!(ticket.wait());
    let receipt = time::timeout(timeout, async {
        loop {
            producer.poll(Duration::ZERO, None)?;
            tokio::select! {
                biased;
                result = &mut wait => break Ok::<_, Box<dyn Error>>(result?),
                _ = time::sleep(Duration::from_millis(1)) => {}
            }
        }
    })
    .await??;
    assert_eq!(receipt.delivery_id, id);
    assert_eq!(
        receipt.confirmation,
        DeliveryConfirmation::BrokerAcknowledged
    );
    capture
        .0
        .lock()
        .map_err(|_| "Kafka acknowledgement capture poisoned")?
        .take()
        .ok_or_else(|| "missing native ack offset".into())
}

#[tokio::test]
#[ignore = "requires an isolated Apache Kafka broker on 127.0.0.1:9092"]
async fn actual_broker_ack_and_consumed_record_match_the_native_delivery_receipt(
) -> Result<(), Box<dyn Error>> {
    assert_actual_broker_delivery(
        KafkaCompression::default(),
        "ng-r04-native",
        "confirmed-state",
    )
    .await
}

#[tokio::test]
#[ignore = "requires an isolated Apache Kafka broker on 127.0.0.1:9092"]
async fn actual_broker_persists_configured_gzip_delivery() -> Result<(), Box<dyn Error>> {
    let payload = "bounded-gzip-payload".repeat(1024);
    assert_actual_broker_delivery(KafkaCompression::Gzip, "ng-r04-gzip", &payload).await
}

async fn assert_actual_broker_delivery(
    compression: KafkaCompression,
    topic_prefix: &str,
    payload: &str,
) -> Result<(), Box<dyn Error>> {
    let broker = "127.0.0.1:9092";
    let topic = format!(
        "{topic_prefix}-{}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let admin: AdminClient<DefaultClientContext> = ClientConfig::new()
        .set("bootstrap.servers", broker)
        .create()?;
    for result in admin
        .create_topics(
            &[NewTopic::new(&topic, 1, TopicReplication::Fixed(1))],
            &AdminOptions::new(),
        )
        .await?
    {
        result.map_err(|(name, error)| format!("create Kafka topic {name}: {error}"))?;
    }
    let connection = KafkaConnectionConfig {
        bootstrap_servers: broker.into(),
        client_id: Some("ng-r04-native-real-broker".into()),
        security: Default::default(),
    };
    let mut producer = NativeProducer::new(&build_producer_config(
        1,
        &connection,
        &KafkaProducerConfig {
            compression,
            ..KafkaProducerConfig::default()
        },
    ))?;
    let capture = AckCapture::install(&producer)?;
    let original = ByteBudget::try_new(1024 * 1024)?;
    let baseline = original.used_bytes();
    let (publish, ticket) = request(&original, 1, &topic, "device-1", payload)?;
    producer.enqueue(publish)?;
    let (partition, offset) =
        wait_for_ack(&mut producer, &capture, ticket, Duration::from_secs(10)).await?;
    assert_eq!(original.used_bytes(), baseline);
    let consumer: StreamConsumer = ClientConfig::new()
        .set("bootstrap.servers", broker)
        .set("group.id", "ng-r04-real-broker-reader")
        .set("enable.auto.commit", "false")
        .set("auto.offset.reset", "earliest")
        .create()?;
    let mut assignment = TopicPartitionList::new();
    assignment.add_partition_offset(&topic, partition, Offset::Beginning)?;
    consumer.assign(&assignment)?;
    let message = time::timeout(Duration::from_secs(10), consumer.recv()).await??;
    assert_eq!(message.topic(), topic);
    assert_eq!(message.partition(), partition);
    assert_eq!(message.offset(), offset);
    assert_eq!(message.payload(), Some(payload.as_bytes()));
    assert_eq!(message.key(), Some(b"device-1".as_slice()));
    let header = message
        .headers()
        .and_then(|headers| headers.try_get(0))
        .ok_or("missing retained Kafka header")?;
    assert_eq!(
        (header.key, header.value),
        ("event_kind", Some(b"telemetry".as_slice()))
    );
    producer.close(Duration::from_secs(2))?;
    Ok(())
}

#[tokio::test]
async fn native_serialized_retries_keep_stream_order_when_old_delivery_receiver_is_dropped(
) -> Result<(), Box<dyn Error>> {
    let cluster = MockCluster::new(1)?;
    cluster.create_topic("ng-state-order", 3, 1)?;
    let connection = KafkaConnectionConfig {
        bootstrap_servers: cluster.bootstrap_servers(),
        client_id: Some("ng-native-test".into()),
        security: Default::default(),
    };
    let mut producer = NativeProducer::new(&build_producer_config(
        1,
        &connection,
        &KafkaProducerConfig {
            max_inflight: 1,
            linger_ms: 0,
            batch_num_messages: 1,
            ..KafkaProducerConfig::default()
        },
    ))?;
    let capture = AckCapture::install(&producer)?;
    cluster.request_errors(
        RDKafkaApiKey::Produce,
        &[rd_kafka_resp_err_t::RD_KAFKA_RESP_ERR__TRANSPORT],
    );
    let original = ByteBudget::try_new(65536)?;
    let (old_publish, old) = request(
        &original,
        1,
        "ng-state-order",
        "stable-device-1",
        "old-state",
    )?;
    producer.enqueue(old_publish)?;
    // A dropped receipt receiver does not cancel the native request. The stream
    // key and serialized in-flight lease preserve old-before-new retry order here.
    // The native mock validates sequence numbers only for TransactionalId;
    // the default five-in-flight nontransactional contract is qualified with the real broker.
    drop(old);
    let (latest_publish, latest) = request(
        &original,
        2,
        "ng-state-order",
        "stable-device-1",
        "latest-state",
    )?;
    producer.enqueue(latest_publish)?;
    let (partition, offset) =
        wait_for_ack(&mut producer, &capture, latest, Duration::from_secs(10)).await?;
    let consumer: StreamConsumer = ClientConfig::new()
        .set("bootstrap.servers", cluster.bootstrap_servers())
        .set("group.id", "ng-order-test")
        .set("enable.auto.commit", "false")
        .set("auto.offset.reset", "earliest")
        .set("fetch.wait.max.ms", "10")
        .set("fetch.error.backoff.ms", "10")
        .create()?;
    let mut assignment = TopicPartitionList::new();
    assignment.add_partition_offset("ng-state-order", partition, Offset::Beginning)?;
    consumer.assign(&assignment)?;
    let first = time::timeout(Duration::from_secs(5), consumer.recv())
        .await
        .map_err(|error| format!("first fetch partition={partition}: {error}"))??;
    let second = time::timeout(Duration::from_secs(5), consumer.recv())
        .await
        .map_err(|error| format!("second fetch after {:?}: {error}", first.payload()))??;
    assert_eq!(first.payload(), Some(b"old-state".as_slice()));
    assert_eq!(second.payload(), Some(b"latest-state".as_slice()));
    assert!(first.offset() < second.offset());
    assert_eq!(second.offset(), offset);
    producer.close(Duration::from_secs(2))?;
    Ok(())
}

#[tokio::test]
async fn native_close_purges_unsent_records_before_a_replacement_can_send(
) -> Result<(), Box<dyn Error>> {
    let cluster = MockCluster::new(1)?;
    cluster.create_topic("ng-state-close", 1, 1)?;
    cluster.broker_down(1)?;
    let connection = KafkaConnectionConfig {
        bootstrap_servers: cluster.bootstrap_servers(),
        client_id: Some("ng-close-test".into()),
        security: Default::default(),
    };
    let config = build_producer_config(1, &connection, &KafkaProducerConfig::default());
    let mut producer = NativeProducer::new(&config)?;
    let original = ByteBudget::try_new(65536)?;
    let baseline = original.used_bytes();
    let (old_publish, old) = request(&original, 1, "ng-state-close", "device-1", "old-unsent")?;
    producer.enqueue(old_publish)?;
    producer.close(Duration::from_secs(2))?;
    assert_eq!(old.wait().await, Err(DeliveryError::Disconnected));
    assert_eq!(original.used_bytes(), baseline);
    cluster.broker_up(1)?;
    let mut replacement = NativeProducer::new(&config)?;
    let capture = AckCapture::install(&replacement)?;
    let (latest_publish, latest) =
        request(&original, 2, "ng-state-close", "device-1", "new-state")?;
    replacement.enqueue(latest_publish)?;
    let (_, offset) =
        wait_for_ack(&mut replacement, &capture, latest, Duration::from_secs(10)).await?;
    assert_eq!(
        offset, 0,
        "the purged old request must not reach the broker"
    );
    replacement.close(Duration::from_secs(2))?;
    Ok(())
}

#[tokio::test]
async fn observer_timeout_keeps_native_credit_and_c_queuefull_refuses_only_the_new_record(
) -> Result<(), Box<dyn Error>> {
    let cluster = MockCluster::new(1)?;
    let topic = "ng-native-retention";
    cluster.create_topic(topic, 1, 1)?;
    cluster.broker_down(1)?;
    let connection = KafkaConnectionConfig {
        bootstrap_servers: cluster.bootstrap_servers(),
        client_id: None,
        security: Default::default(),
    };
    let mut config = build_producer_config(1, &connection, &KafkaProducerConfig::default());
    config.set("queue.buffering.max.messages", "1");
    let mut producer = NativeProducer::new(&config)?;
    let capture = AckCapture::install(&producer)?;
    let original = ByteBudget::try_new(65536)?;
    let baseline = original.used_bytes();
    let (first, observer) = request(&original, 1, topic, "device", "retained")?;
    let retained = first.native.bytes();
    producer.enqueue(first)?;
    assert!(time::timeout(Duration::from_millis(25), observer.wait())
        .await
        .is_err());
    producer.poll(Duration::ZERO, None)?;
    assert_eq!(producer.pending.len(), 1);
    assert_eq!(original.used_bytes(), baseline + retained);
    let (second, observer) = request(&original, 2, topic, "device", "refused")?;
    assert_eq!(
        producer.enqueue(second),
        Err(KafkaError::MessageProduction(RDKafkaErrorCode::QueueFull))
    );
    assert!(
        matches!(observer.wait().await, Err(DeliveryError::Transient(message)) if message.contains("QueueFull"))
    );
    assert_eq!(producer.pending.len(), 1);
    assert_eq!(original.used_bytes(), baseline + retained);
    cluster.broker_up(1)?;
    let reader: StreamConsumer = ClientConfig::new()
        .set("bootstrap.servers", cluster.bootstrap_servers())
        .set("group.id", "ng-retention-reader")
        .set("enable.auto.commit", "false")
        .create()?;
    let mut partitions = TopicPartitionList::new();
    partitions.add_partition_offset(topic, 0, Offset::Beginning)?;
    reader.assign(&partitions)?;
    let first = time::timeout(Duration::from_secs(5), reader.recv()).await??;
    assert_eq!(first.payload(), Some(b"retained".as_slice()));
    assert_eq!(first.offset(), 0);
    // Only processing the delivery report returns the still-live credit.
    assert_eq!(original.used_bytes(), baseline + retained);
    time::timeout(Duration::from_secs(5), async {
        while !producer.pending.is_empty() {
            producer.poll(Duration::ZERO, None)?;
            time::sleep(Duration::from_millis(1)).await;
        }
        Ok::<_, NorthwardError>(())
    })
    .await??;
    assert_eq!(original.used_bytes(), baseline);
    let (latest, observer) = request(&original, 3, topic, "device", "after-refusal")?;
    producer.enqueue(latest)?;
    let (_, offset) =
        wait_for_ack(&mut producer, &capture, observer, Duration::from_secs(5)).await?;
    assert_eq!(
        offset, 1,
        "the refused second record must not reach the broker"
    );
    producer.close(Duration::from_secs(2))?;
    Ok(())
}

#[test]
fn close_without_confirmed_drain_preserves_failure_through_native_destruction(
) -> Result<(), Box<dyn Error>> {
    let cluster = MockCluster::new(1)?;
    let topic = "ng-close-unconfirmed";
    cluster.create_topic(topic, 1, 1)?;
    cluster.broker_down(1)?;
    let connection = KafkaConnectionConfig {
        bootstrap_servers: cluster.bootstrap_servers(),
        client_id: None,
        security: Default::default(),
    };
    let config = build_producer_config(1, &connection, &KafkaProducerConfig::default());
    let mut producer = NativeProducer::new(&config)?;
    let original = ByteBudget::try_new(65536)?;
    let baseline = original.used_bytes();
    let (publish, ticket) = request(&original, 1, topic, "device", "pending")?;
    producer.enqueue(publish)?;
    assert!(original.used_bytes() > baseline);
    assert!(matches!(
        producer.close(Duration::ZERO),
        Err(NorthwardError::ShutdownIncomplete { .. })
    ));
    assert_eq!(original.used_bytes(), baseline);
    drop(ticket);
    Ok(())
}

#[tokio::test]
async fn a_later_partition_ack_completes_only_its_original_delivery() -> Result<(), Box<dyn Error>>
{
    let cluster = MockCluster::new(2)?;
    let held_topic = "ng-held-partition";
    let ready_topic = "ng-ready-partition";
    cluster.create_topic(held_topic, 1, 1)?;
    cluster.create_topic(ready_topic, 1, 1)?;
    cluster.partition_leader(held_topic, 0, Some(1))?;
    cluster.partition_leader(ready_topic, 0, Some(2))?;
    cluster.broker_down(1)?;
    let connection = KafkaConnectionConfig {
        bootstrap_servers: cluster.bootstrap_servers(),
        client_id: None,
        security: Default::default(),
    };
    let config = build_producer_config(1, &connection, &KafkaProducerConfig::default());
    let mut producer = NativeProducer::new(&config)?;
    let original = ByteBudget::try_new(65536)?;
    let baseline = original.used_bytes();
    let capture = AckCapture::install(&producer)?;
    let (held, first) = request(&original, 1, held_topic, "device", "held")?;
    let held_credit = held.native.bytes();
    producer.enqueue(held)?;
    let (ready, second) = request(&original, 2, ready_topic, "device", "ready")?;
    producer.enqueue(ready)?;
    assert_eq!(
        wait_for_ack(&mut producer, &capture, second, Duration::from_secs(5)).await?,
        (0, 0)
    );
    assert_eq!(original.used_bytes(), baseline + held_credit);
    assert_eq!(producer.pending.len(), 1);
    cluster.broker_up(1)?;
    assert_eq!(
        wait_for_ack(&mut producer, &capture, first, Duration::from_secs(5)).await?,
        (0, 0)
    );
    assert_eq!(original.used_bytes(), baseline);
    producer.close(Duration::from_secs(2))?;
    Ok(())
}

#[tokio::test]
async fn kafka_local_and_broker_size_refusals_have_distinct_ownership() -> Result<(), Box<dyn Error>>
{
    let cluster = MockCluster::new(1)?;
    let topic = "ng-size-qualification";
    cluster.create_topic(topic, 1, 1)?;
    let connection = KafkaConnectionConfig {
        bootstrap_servers: cluster.bootstrap_servers(),
        client_id: None,
        security: Default::default(),
    };
    let mut config = build_producer_config(
        1,
        &connection,
        &KafkaProducerConfig {
            linger_ms: 0,
            ..Default::default()
        },
    );
    config.set("message.max.bytes", "1000");
    let mut producer = NativeProducer::new(&config)?;
    let capture = AckCapture::install(&producer)?;
    let budget = ByteBudget::try_new(128 * 1024)?;
    let baseline = budget.used_bytes();
    let (too_big, ticket) = request(&budget, 1, topic, "a", &"x".repeat(2048))?;
    assert!(matches!(
        producer.enqueue(too_big),
        Err(KafkaError::MessageProduction(
            RDKafkaErrorCode::MessageSizeTooLarge
        ))
    ));
    assert_eq!(
        ticket.wait().await,
        Err(DeliveryError::UnsentPayloadTooLarge)
    );
    assert!(producer.pending.is_empty());
    assert_eq!(budget.used_bytes(), baseline);
    cluster.request_errors(
        RDKafkaApiKey::Produce,
        &[rd_kafka_resp_err_t::RD_KAFKA_RESP_ERR_MSG_SIZE_TOO_LARGE],
    );
    let (allowed, ticket) = request(&budget, 2, topic, "a", "valid")?;
    producer.enqueue(allowed)?;
    let mut reply = pin::pin!(ticket.wait());
    let refusal = time::timeout(Duration::from_secs(5), async {
        loop {
            producer.poll(Duration::ZERO, None)?;
            tokio::select! {
                terminal=&mut reply=>break Ok::<_,Box<dyn Error>>(terminal),
                _=time::sleep(Duration::from_millis(2))=>{}
            }
        }
    })
    .await??;
    assert!(matches!(refusal, Err(DeliveryError::PayloadRejected(_))));
    assert!(producer.pending.is_empty());
    assert_eq!(budget.used_bytes(), baseline);
    let (valid, ticket) = request(&budget, 3, topic, "a", "next")?;
    producer.enqueue(valid)?;
    let (partition, offset) =
        wait_for_ack(&mut producer, &capture, ticket, Duration::from_secs(5)).await?;
    assert_eq!((partition, offset), (0, 0));
    producer.close(Duration::from_secs(2))?;
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}
