//! Exercise the real librdkafka producer against its native protocol test broker.

use super::{close_kafka_producer, connect_kafka_producer};
use crate::config::{KafkaConnectionConfig, KafkaProducerConfig};
use rdkafka::{
    admin::{AdminClient, AdminOptions, NewTopic, TopicReplication},
    bindings::rd_kafka_resp_err_t,
    client::DefaultClientContext,
    consumer::{Consumer, StreamConsumer},
    mocking::MockCluster,
    producer::FutureRecord,
    types::RDKafkaApiKey,
    ClientConfig, Message, Offset, TopicPartitionList,
};
use std::{
    error::Error,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[path = "native_tests/real_broker.rs"]
mod real_broker;

#[tokio::test]
#[ignore = "requires an isolated Apache Kafka broker on 127.0.0.1:9092"]
async fn actual_broker_ack_and_consumed_record_match_the_native_delivery_receipt(
) -> Result<(), Box<dyn Error>> {
    let broker = "127.0.0.1:9092";
    let topic = format!(
        "ng-r04-native-{}",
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
    let producer = connect_kafka_producer(1, &connection, &KafkaProducerConfig::default()).await?;
    let receipt = producer
        .send_result(
            FutureRecord::to(&topic)
                .key("device-1")
                .payload("confirmed-state"),
        )
        .map_err(|failure| failure.0)?;
    let delivery = tokio::time::timeout(Duration::from_secs(10), receipt)
        .await??
        .map_err(|failure| failure.0)?;
    let consumer: StreamConsumer = ClientConfig::new()
        .set("bootstrap.servers", broker)
        .set("group.id", "ng-r04-real-broker-reader")
        .set("enable.auto.commit", "false")
        .set("auto.offset.reset", "earliest")
        .create()?;
    let mut assignment = TopicPartitionList::new();
    assignment.add_partition_offset(&topic, delivery.partition, Offset::Beginning)?;
    consumer.assign(&assignment)?;
    let message = tokio::time::timeout(Duration::from_secs(10), consumer.recv()).await??;
    assert_eq!(message.topic(), topic);
    assert_eq!(message.partition(), delivery.partition);
    assert_eq!(message.offset(), delivery.offset);
    assert_eq!(message.payload(), Some(b"confirmed-state".as_slice()));
    close_kafka_producer(producer, Duration::from_secs(2)).await?;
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
    let producer = connect_kafka_producer(
        1,
        &connection,
        &KafkaProducerConfig {
            max_inflight: 1,
            linger_ms: 0,
            batch_num_messages: 1,
            ..KafkaProducerConfig::default()
        },
    )
    .await?;
    cluster.request_errors(
        RDKafkaApiKey::Produce,
        &[rd_kafka_resp_err_t::RD_KAFKA_RESP_ERR__TRANSPORT],
    );
    let old = producer
        .send_result(
            FutureRecord::to("ng-state-order")
                .key("stable-device-1")
                .payload("old-state"),
        )
        .map_err(|(error, _)| error)?;
    // A dropped receipt receiver does not cancel the native request. The stream
    // key and serialized in-flight lease preserve old-before-new retry order here.
    // librdkafka 2.10.0's mock validates sequence numbers only for TransactionalId;
    // the default five-in-flight nontransactional contract is qualified with the real broker.
    drop(old);
    let latest = producer
        .send_result(
            FutureRecord::to("ng-state-order")
                .key("stable-device-1")
                .payload("latest-state"),
        )
        .map_err(|(error, _)| error)?;
    let delivery = tokio::time::timeout(Duration::from_secs(10), latest)
        .await
        .map_err(|error| format!("latest broker receipt: {error}"))??
        .map_err(|(error, _)| error)?;
    let consumer: StreamConsumer = ClientConfig::new()
        .set("bootstrap.servers", cluster.bootstrap_servers())
        .set("group.id", "ng-order-test")
        .set("enable.auto.commit", "false")
        .set("auto.offset.reset", "earliest")
        .set("fetch.wait.max.ms", "10")
        .set("fetch.error.backoff.ms", "10")
        .create()?;
    let mut assignment = TopicPartitionList::new();
    assignment.add_partition_offset("ng-state-order", delivery.partition, Offset::Beginning)?;
    consumer.assign(&assignment)?;
    let first = tokio::time::timeout(Duration::from_secs(5), consumer.recv())
        .await
        .map_err(|error| format!("first fetch partition={}: {error}", delivery.partition))??;
    let second = tokio::time::timeout(Duration::from_secs(5), consumer.recv())
        .await
        .map_err(|error| format!("second fetch after {:?}: {error}", first.payload()))??;
    assert_eq!(first.payload(), Some(b"old-state".as_slice()));
    assert_eq!(second.payload(), Some(b"latest-state".as_slice()));
    assert!(first.offset() < second.offset());
    close_kafka_producer(producer, Duration::from_secs(2)).await?;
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
    let producer = connect_kafka_producer(1, &connection, &KafkaProducerConfig::default()).await?;
    let old = producer
        .send_result(
            FutureRecord::to("ng-state-close")
                .key("device-1")
                .payload("old-unsent"),
        )
        .map_err(|(error, _)| error)?;
    close_kafka_producer(producer, Duration::from_secs(2)).await?;
    assert!(tokio::time::timeout(Duration::from_secs(2), old)
        .await??
        .is_err());
    cluster.broker_up(1)?;
    let replacement =
        connect_kafka_producer(1, &connection, &KafkaProducerConfig::default()).await?;
    let latest = replacement
        .send_result(
            FutureRecord::to("ng-state-close")
                .key("device-1")
                .payload("new-state"),
        )
        .map_err(|(error, _)| error)?;
    let delivery = tokio::time::timeout(Duration::from_secs(10), latest)
        .await??
        .map_err(|(error, _)| error)?;
    assert_eq!(
        delivery.offset, 0,
        "the purged old request must not reach the broker"
    );
    close_kafka_producer(replacement, Duration::from_secs(2)).await?;
    Ok(())
}
