//! One separately owned, non-durable reader pinned to an actual physical topic.
//! Consumer acknowledgements, durable subscription names and shared offsets are not used.

use crate::{
    attempt::PulsarAttempt,
    config::{PulsarAuthConfig, PulsarPluginConfig},
    executor::PulsarExecutor,
};
use futures_util::StreamExt;
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_sdk::{
    capability::Context,
    delivery::readback::{unavailable, Locator, Observation, Request},
    error::NorthwardResult,
};
use pulsar::{
    consumer::ExactConsumerBuild, message::proto::MessageIdData, Consumer, ConsumerMessageLimits,
    ConsumerOptions, Pulsar, SubType,
};
use std::{collections::BTreeMap, mem, path::Path, time::Duration};
use tokio::{
    runtime::{Handle, RuntimeFlavor},
    sync::Semaphore,
    task, time,
};
use tokio_util::sync::CancellationToken;

static READERS: Semaphore = Semaphore::const_new(2);

pub(super) async fn read(
    installed: &PulsarPluginConfig,
    root: &Path,
    query: Request,
    context: &Context,
) -> NorthwardResult<Observation> {
    let _slot = READERS.try_acquire().map_err(|_| unavailable())?;
    let Locator::Pulsar {
        topic,
        ledger,
        entry,
        partition,
        batch,
    } = query.locator
    else {
        return Err(unavailable());
    };
    let reader = query.reader;
    let runtime = Handle::current();
    if runtime.runtime_flavor() != RuntimeFlavor::MultiThread
        || installed.connection.service_url != reader.endpoint
        || topic.is_empty()
        || topic.len() > 4096
        || partition.is_some_and(|n| n < -1)
        || batch.is_some_and(|n| n != -1)
    {
        return Err(unavailable());
    }
    let maximum = reader.max_bytes as usize;
    let original = native_budget(context.allocation_budget()).map_err(|_| unavailable())?;
    let _credit = original
        .reserve(maximum * 4 + 512 * 1024)
        .ok_or_else(unavailable)?;
    let mut config = installed.connection.clone();
    config.max_frame_bytes = config.max_frame_bytes.min(maximum + 65536);
    config.max_async_tasks = config.max_async_tasks.min(32);
    config.max_blocking_tasks = config.max_blocking_tasks.min(4);
    let target = MessageIdData {
        ledger_id: ledger,
        entry_id: entry,
        partition,
        batch_index: batch,
        ..Default::default()
    };
    // A cancelled capability cannot drop the executor while it owns a native DNS job
    // or a consumer build rollback. The two-per-process gate bounds blocking owners.
    task::block_in_place(|| {
        config.auth = if let Some(bytes) = reader.credential()? {
            if !reader.endpoint.starts_with("pulsar+ssl://") {
                return Err(unavailable());
            }
            let token = String::from_utf8(bytes).map_err(|_| unavailable())?;
            PulsarAuthConfig::Token {
                token: token.trim_end().to_owned(),
            }
        } else {
            PulsarAuthConfig::None
        };
        runtime.block_on(async{
            context.check()?;
            let attempt=PulsarAttempt::new(&original,&config,CancellationToken::new()).await?;
            let mut build=ExactConsumerBuild::default();
            let mut active=None;
            let deadline=context.deadline().checked_sub(Duration::from_millis(300)).ok_or_else(unavailable)?;
            let result=time::timeout_at(deadline.into(),async{
                let client=attempt.connect(&config,&installed.uplink.producer,root).await?;
                context.check()?;
                let stream=subscribe(client,&topic,&target,maximum,&mut build).await?;
                let consumer=active.insert(stream);
                match consumer.next().await{
                    Some(Ok(message))=>{
                        let id=message.message_id();
                        if message.topic!=topic || id.ledger_id!=ledger || id.entry_id!=entry ||
                            id.partition.unwrap_or(-1)!=partition.unwrap_or(-1)||id.batch_index.unwrap_or(-1)!=batch.unwrap_or(-1){
                            tracing::warn!(same_topic=message.topic==topic,expected_ledger=ledger,expected_entry=entry,
                                actual_ledger=id.ledger_id,actual_entry=id.entry_id,
                                expected_partition=?partition,actual_partition=?id.partition,actual_batch=?id.batch_index,
                                "Output readback original is not at the requested position");
                            return Ok(Observation::Absent);
                        }
                        let meta=message.metadata();
                        if message.payload.data.len()>maximum||meta.properties.len()>64||message.has_base64_encoded_key(){return Err(unavailable());}
                        let properties=meta.properties.iter().map(|p|(p.key.as_str(),p.value.as_str())).collect::<BTreeMap<_,_>>();
                        if properties.len()!=meta.properties.len(){return Ok(Observation::Ambiguous);}
                        let event_ms=meta.event_time.and_then(|v|i64::try_from(v).ok()).ok_or_else(unavailable)?;
                        Observation::record(Locator::Pulsar{topic:message.topic.to_string(),ledger:id.ledger_id,entry:id.entry_id,partition:id.partition,batch:id.batch_index},
                            &message.payload.data,meta.partition_key.as_ref().ok_or_else(unavailable)?.as_bytes(),&properties,event_ms)
                    }
                    None=>Ok(Observation::Absent),
                    Some(Err(cause))=>{
                        tracing::warn!(category=?mem::discriminant(&cause),"Output readback native consumer failure");
                        Err(unavailable())
                    }
                }
            }).await;
            let closed=time::timeout_at(context.deadline().into(),async{
                let rolled_back=build.retire().await;
                let closed=if let Some(reader)=active.as_mut(){reader.close().await}else{Ok(())};
                rolled_back.is_ok()&&closed.is_ok()
            }).await;
            drop(active);
            attempt.shutdown().await?;
            if !matches!(closed,Ok(true)){return Err(unavailable());}
            result.map_err(|_|unavailable())?
        })
    })
}

async fn subscribe(
    client: Pulsar<PulsarExecutor>,
    topic: &str,
    id: &MessageIdData,
    maximum: usize,
    build: &mut ExactConsumerBuild,
) -> NorthwardResult<Consumer<Vec<u8>, PulsarExecutor>> {
    let limits = ConsumerMessageLimits::new(maximum, 1, maximum).map_err(|_| unavailable())?;
    // ServerCnx decodes the start position as BatchMessageIdImpl, including the
    // non-batched form. PersistentTopic positions the cursor before that entry.
    // Subtracting one here would skip back twice and break every nonzero entry.
    let options = ConsumerOptions::default()
        .durable(false)
        .with_receiver_queue_size(1)
        .with_message_limits(limits)
        .starting_on_message(id.clone());
    let builder = client
        .reader()
        .with_topic(topic)
        .with_subscription_type(SubType::Exclusive)
        .with_batch_size(1)
        .with_options(options);
    build.build(builder).await.map_err(|_| unavailable())
}
