//! Read one exact position through an independent, non-durable subscription.

use crate::{
    attempt::connect,
    config::{PulsarAuthConfig, PulsarPluginConfig},
};
use futures_util::StreamExt;
use ng_gateway_sdk::{
    capability::Context,
    delivery::readback::{unavailable, Locator, Observation, Request, Sink},
    error::NorthwardResult,
};
use pulsar::{consumer::Message, proto::MessageIdData, ConsumerOptions, SubType};
use std::{collections::BTreeMap, path::Path, time::Duration};
use tokio::{sync::Semaphore, task, time};
use tokio_util::sync::CancellationToken;

static READERS: Semaphore = Semaphore::const_new(2);

/// Use the reader's credentials, never the application's publishing credentials.
pub(super) async fn read(
    installed: &PulsarPluginConfig,
    root: &Path,
    query: Request,
    context: &Context,
) -> NorthwardResult<Observation> {
    context.check()?;
    let Request { reader, locator } = query;
    let Locator::Pulsar {
        topic,
        ledger,
        entry,
        partition,
        batch,
    } = &locator
    else {
        return Err(unavailable());
    };
    if !locator.valid_for(Sink::Pulsar)
        || installed.connection.service_url != reader.endpoint
        || batch.is_some_and(|n| n != -1)
        || (reader.credential_file.is_some() && !reader.endpoint.starts_with("pulsar+ssl://"))
    {
        return Err(unavailable());
    }
    let slot = READERS.try_acquire().map_err(|_| unavailable())?;
    let maximum = reader.max_bytes as usize;
    let mut config = installed.connection.clone();
    config.max_frame_bytes = config.max_frame_bytes.min(maximum.saturating_add(65536));
    // The broker positions this non-durable cursor before the supplied entry.
    let target = MessageIdData {
        ledger_id: *ledger,
        entry_id: *entry,
        partition: *partition,
        batch_index: *batch,
        ..Default::default()
    };
    let remaining = context
        .deadline()
        .saturating_duration_since(std::time::Instant::now());
    let deadline = context.deadline() - (remaining / 4).min(Duration::from_millis(300));
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let (_slot, credential) = if reader.credential_file.is_some() {
        context
            .observe(async move {
                task::spawn_blocking(move || (slot, reader.credential()))
                    .await
                    .map_err(|_| unavailable())
            })
            .await?
    } else {
        (slot, Ok(None))
    };
    config.auth = match credential? {
        Some(bytes) => {
            let text = String::from_utf8(bytes).map_err(|_| unavailable())?;
            let token = text.trim_end();
            if token.is_empty() {
                return Err(unavailable());
            }
            PulsarAuthConfig::Token {
                token: token.to_owned(),
            }
        }
        None => PulsarAuthConfig::None,
    };
    let mut active = None;
    let read_one = async {
        let client = connect(&config, root, &cancel)
            .await
            .map_err(|_| unavailable())?;
        context.check()?;
        // A standard Reader auto-acknowledges on poll and has no explicit close.
        let consumer = client
            .consumer()
            .with_topic(topic)
            .with_subscription_type(SubType::Exclusive)
            .with_batch_size(1)
            .with_options(
                ConsumerOptions::default()
                    .durable(false)
                    .with_receiver_queue_size(1)
                    .starting_on_message(target),
            )
            .build_exact::<Vec<u8>>()
            .await
            .map_err(|_| unavailable())?;
        let consumer = active.insert(consumer);
        match consumer.next().await {
            Some(Ok(message)) => observe(&locator, &message, maximum),
            None => Ok(Observation::Absent),
            Some(Err(_)) => Err(unavailable()),
        }
    };
    let observed = tokio::select! {
        biased;
        _ = context.cancellation().cancelled() => Err(unavailable()),
        _ = time::sleep_until(deadline.into()) => Err(unavailable()),
        result = read_one => result,
    };
    if let Some(mut consumer) = active {
        time::timeout_at(context.deadline().into(), consumer.close())
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())?;
    }
    observed
}

fn observe(
    target: &Locator,
    message: &Message<Vec<u8>>,
    maximum: usize,
) -> NorthwardResult<Observation> {
    let meta = message.metadata();
    if meta.num_messages_in_batch.is_some_and(|count| count != 1) {
        return Err(unavailable());
    }
    let id = message.message_id();
    let location = Locator::Pulsar {
        topic: message.topic.clone(),
        ledger: id.ledger_id,
        entry: id.entry_id,
        partition: id.partition,
        batch: id.batch_index,
    };
    if !target.same_position(&location) {
        return Ok(Observation::Absent);
    }
    if message.payload.data.len() > maximum
        || meta.properties.len() > 64
        || message.has_base64_encoded_key()
    {
        return Err(unavailable());
    }
    let properties = meta
        .properties
        .iter()
        .map(|p| (p.key.as_str(), p.value.as_str()))
        .collect::<BTreeMap<_, _>>();
    if properties.len() != meta.properties.len() {
        return Ok(Observation::Ambiguous);
    }
    let event_ms = meta
        .event_time
        .and_then(|v| i64::try_from(v).ok())
        .ok_or_else(unavailable)?;
    Observation::record(
        location,
        &message.payload.data,
        meta.partition_key
            .as_ref()
            .ok_or_else(unavailable)?
            .as_bytes(),
        &properties,
        event_ms,
    )
}
