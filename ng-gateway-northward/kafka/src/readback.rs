//! A separately authorized Kafka consumer reads one exact producer location.
//! It has no subscription, automatic commit, offset store or topic creation.

use crate::{
    config::{KafkaConnectionConfig, KafkaSecurityConfig},
    session::build_client_config_base,
};
use ng_gateway_sdk::{
    capability::Context,
    delivery::readback::{unavailable, Locator, Observation, Request},
    error::NorthwardResult,
};
use rdkafka::{
    consumer::{BaseConsumer, Consumer},
    error::KafkaError,
    message::Headers,
    Message, Offset, TopicPartitionList,
};
use std::{
    collections::BTreeMap,
    str,
    time::{Duration, Instant},
};
use tokio::{
    runtime::{Handle, RuntimeFlavor},
    sync::Semaphore,
    task,
};

static READERS: Semaphore = Semaphore::const_new(2);

pub(super) async fn read(
    installed: &KafkaConnectionConfig,
    query: Request,
    context: &Context,
) -> NorthwardResult<Observation> {
    let _permit = READERS.try_acquire().map_err(|_| unavailable())?;
    let max = query.reader.max_bytes as usize;
    let _memory = context
        .allocation_budget()
        .reserve(1024 * 1024 + max * 3)
        .ok_or_else(unavailable)?;
    if query.reader.endpoint != installed.bootstrap_servers
        || Handle::current().runtime_flavor() != RuntimeFlavor::MultiThread
    {
        return Err(unavailable());
    }
    task::block_in_place(|| receive(installed, query, context))
}

fn receive(
    installed: &KafkaConnectionConfig,
    query: Request,
    context: &Context,
) -> NorthwardResult<Observation> {
    context.check()?;
    let Locator::Kafka {
        topic,
        partition,
        offset,
    } = query.locator
    else {
        return Err(unavailable());
    };
    if !(1..=249).contains(&topic.len()) || partition < 0 || offset < 0 {
        return Err(unavailable());
    }
    let reader = query.reader;
    let security = match reader.credential()? {
        Some(config) => {
            serde_json::from_slice::<KafkaSecurityConfig>(&config).map_err(|_| unavailable())?
        }
        None => KafkaSecurityConfig::default(),
    };
    if security.protocol != installed.security.protocol {
        return Err(unavailable());
    }
    let connection = KafkaConnectionConfig {
        bootstrap_servers: reader.endpoint,
        client_id: Some(reader.identity),
        security,
    };
    let mut config = build_client_config_base(reader.app_id, &connection);
    config
        .set("group.id", format!("ng-readback-{}", reader.app_id))
        .set("enable.auto.commit", "false")
        .set("enable.auto.offset.store", "false")
        .set("allow.auto.create.topics", "false")
        .set("auto.offset.reset", "error")
        .set("queued.min.messages", "1")
        .set(
            "queued.max.messages.kbytes",
            reader.max_bytes.div_ceil(1024).to_string(),
        )
        // librdkafka validates fetch.max.bytes against message.max.bytes. Keep
        // both within the declared reader limit and reserve framing separately.
        .set("message.max.bytes", reader.max_bytes.to_string())
        .set("fetch.message.max.bytes", reader.max_bytes.to_string())
        .set("fetch.max.bytes", reader.max_bytes.to_string())
        .set(
            "receive.message.max.bytes",
            (reader.max_bytes + 65536).to_string(),
        )
        .set("socket.timeout.ms", reader.timeout_ms.max(1000).to_string())
        .set("fetch.wait.max.ms", "75")
        .set("enable.partition.eof", "true");
    let consumer:BaseConsumer=config.create().map_err(|cause|{
        tracing::warn!(category=?cause.rdkafka_error_code(),"Output readback client creation failed");
        unavailable()
    })?;
    let mut target = TopicPartitionList::new();
    target
        .add_partition_offset(&topic, partition, Offset::Offset(offset))
        .map_err(|_| unavailable())?;
    consumer.assign(&target).map_err(|_| unavailable())?;
    loop {
        context.check()?;
        let remaining = context.deadline().saturating_duration_since(Instant::now());
        let Some(result) = consumer.poll(remaining.min(Duration::from_millis(100))) else {
            continue;
        };
        let message = match result {
            Ok(message) => message,
            Err(KafkaError::PartitionEOF(_)) => return Ok(Observation::Absent),
            Err(_) => return Err(unavailable()),
        };
        if message.partition() != partition
            || message.topic() != topic
            || message.offset() != offset
        {
            return Ok(Observation::Absent);
        }
        let payload = message.payload().ok_or_else(unavailable)?;
        let key = message.key().ok_or_else(unavailable)?;
        let declared = message.headers().ok_or_else(unavailable)?;
        if payload.len() > reader.max_bytes as usize || key.len() > 4096 || declared.count() > 64 {
            return Err(unavailable());
        }
        let mut headers = BTreeMap::new();
        for header in declared.iter() {
            let value = header
                .value
                .and_then(|v| str::from_utf8(v).ok())
                .ok_or_else(unavailable)?;
            if headers.insert(header.key, value).is_some() {
                return Ok(Observation::Ambiguous);
            }
        }
        return Observation::record(
            Locator::Kafka {
                topic: message.topic().to_owned(),
                partition: message.partition(),
                offset: message.offset(),
            },
            payload,
            key,
            &headers,
            message.timestamp().to_millis().ok_or_else(unavailable)?,
        );
    }
}
