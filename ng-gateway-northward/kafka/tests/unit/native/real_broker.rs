//! Owned real-broker fault qualification; the native mock omits nontransactional sequence checks.
use super::{build_producer_config, request, wait_for_ack, AckCapture, NativeProducer};
use crate::config::{KafkaConnectionConfig, KafkaProducerConfig};
use ng_gateway_runtime::admission::ByteBudget;
use rdkafka::{
    admin::{AdminClient, AdminOptions, NewTopic, TopicReplication},
    client::DefaultClientContext,
    consumer::{Consumer, StreamConsumer},
    ClientConfig, Message, Offset, TopicPartitionList,
};
use std::{
    error::Error,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinSet,
    time,
};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

#[derive(Clone, Copy, Debug)]
enum FaultMode {
    BeforeProduce,
    AfterProduceReply,
}
#[derive(Default)]
struct Fault {
    claimed: AtomicBool,
    completed: AtomicUsize,
    reply_held: Notify,
    release_reply: Notify,
}
async fn fault_connection(client: TcpStream, fault: Arc<Fault>, mode: FaultMode) -> StdResult<()> {
    let upstream = TcpStream::connect("127.0.0.1:19093").await?;
    let (mut client_read, mut client_write) = client.into_split();
    let (mut server_read, mut server_write) = upstream.into_split();
    let pending = AtomicI32::new(-1);
    let requests = async {
        loop {
            let size = client_read.read_u32().await? as usize;
            if !(8..=1_048_576).contains(&size) {
                return Err(IoError::other("fixture request exceeds bounds"));
            }
            let mut body = vec![0; size];
            client_read.read_exact(&mut body).await?;
            if body[..2] == [0, 0] && !fault.claimed.swap(true, Ordering::AcqRel) {
                match mode {
                    FaultMode::BeforeProduce => {
                        fault.completed.fetch_add(1, Ordering::AcqRel);
                        return Ok(());
                    }
                    FaultMode::AfterProduceReply => pending.store(
                        i32::from_be_bytes([body[4], body[5], body[6], body[7]]),
                        Ordering::Release,
                    ),
                }
            }
            server_write.write_u32(size as u32).await?;
            server_write.write_all(&body).await?;
        }
    };
    let replies = async {
        loop {
            let size = server_read.read_u32().await? as usize;
            if !(4..=1_048_576).contains(&size) {
                return Err(IoError::other("fixture response exceeds bounds"));
            }
            let mut body = vec![0; size];
            server_read.read_exact(&mut body).await?;
            if pending.load(Ordering::Acquire)
                == i32::from_be_bytes([body[0], body[1], body[2], body[3]])
            {
                fault.reply_held.notify_one();
                fault.release_reply.notified().await;
                fault.completed.fetch_add(1, Ordering::AcqRel);
                return Ok(());
            }
            client_write.write_u32(size as u32).await?;
            client_write.write_all(&body).await?;
        }
    };
    tokio::select! {result=requests=>result,result=replies=>result}
}

#[tokio::test]
#[ignore = "requires the owned Apache Kafka 4.2.1 fixture on 127.0.0.1:19093 advertising :19092"]
async fn real_broker_preserves_default_idempotent_order_after_one_native_produce_disconnect(
) -> Result<(), Box<dyn Error>> {
    for mode in [FaultMode::BeforeProduce, FaultMode::AfterProduceReply] {
        real_broker_fault_case(mode).await?;
    }
    Ok(())
}
async fn real_broker_fault_case(mode: FaultMode) -> Result<(), Box<dyn Error>> {
    let listener = TcpListener::bind("127.0.0.1:19092").await?;
    let dropped = Arc::new(Fault::default());
    let cancel = CancellationToken::new();
    let owner_cancel = cancel.clone();
    let fault = Arc::clone(&dropped);
    let owner = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                _ = owner_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let (client, _) = accepted?;
                    if clients.len() >= 32 { return Err(IoError::other("fixture connection capacity exhausted")); }
                    let fault = Arc::clone(&fault);
                    clients.spawn(async move { fault_connection(client, fault, mode).await });
                }
                Some(result) = clients.join_next(), if !clients.is_empty() => {
                    match result? {
                        Ok(()) => {},
                        Err(error) if matches!(error.kind(), StdErrorKind::UnexpectedEof | StdErrorKind::BrokenPipe | StdErrorKind::ConnectionReset | StdErrorKind::ConnectionAborted) => {},
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        clients.abort_all();
        while let Some(result) = clients.join_next().await {
            if let Err(error) = result {
                if !error.is_cancelled() {
                    return Err(error.into());
                }
            }
        }
        Ok::<_, IoError>(())
    }));
    let outcome = async {
        let broker = "127.0.0.1:19092";
        let topic = format!(
            "ng-order-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        );
        let admin: AdminClient<DefaultClientContext> = ClientConfig::new()
            .set("bootstrap.servers", broker)
            .create()?;
        for result in admin
            .create_topics(
                &[NewTopic::new(&topic, 3, TopicReplication::Fixed(1))],
                &AdminOptions::new(),
            )
            .await?
        {
            result.map_err(|(topic, error)| format!("create {topic}: {error}"))?;
        }
        let connection = KafkaConnectionConfig {
            bootstrap_servers: broker.into(),
            client_id: Some("owned-order-fault-probe".into()),
            security: Default::default(),
        };
        let mut producer = NativeProducer::new(&build_producer_config(
            1,
            &connection,
            &KafkaProducerConfig {
                linger_ms: 0,
                batch_num_messages: 1,
                ..KafkaProducerConfig::default()
            },
        ))?;
        let capture = AckCapture::install(&producer)?;
        let original = ByteBudget::try_new(65536)?;
        let baseline = original.used_bytes();
        let (old_publish, old) = request(&original, 1, &topic, "one-stream", "old-state")?;
        let old_credit = old_publish.native.bytes();
        producer.enqueue(old_publish)?;
        drop(old);
        assert_eq!(original.used_bytes(), baseline + old_credit);
        let (latest_publish, latest) = request(&original, 2, &topic, "one-stream", "latest-state")?;
        let latest_credit = latest_publish.native.bytes();
        producer.enqueue(latest_publish)?;
        if matches!(mode, FaultMode::AfterProduceReply) {
            time::timeout(Duration::from_secs(10), dropped.reply_held.notified()).await?;
            let observer: StreamConsumer = ClientConfig::new()
                .set("bootstrap.servers",broker)
                .set("group.id",format!("{topic}-before-ack-loss"))
                .set("enable.auto.commit","false").create()?;
            let mut partitions=TopicPartitionList::new();
            for partition in 0..3 { partitions.add_partition_offset(&topic,partition,Offset::Beginning)?; }
            observer.assign(&partitions)?;
            let committed=time::timeout(Duration::from_secs(10),observer.recv()).await??;
            assert_eq!(committed.payload(),Some(b"old-state".as_slice()));
            assert_eq!(committed.offset(),0);
            assert_eq!(original.used_bytes(), baseline + old_credit + latest_credit);
            eprintln!("real Kafka commit observed before ACK loss: oldOffset={}", committed.offset());
            dropped.release_reply.notify_one();
        }
        let (partition, offset) = wait_for_ack(&mut producer, &capture, latest, Duration::from_secs(20)).await?;
        assert_eq!(original.used_bytes(), baseline);
        let consumer: StreamConsumer = ClientConfig::new()
            .set("bootstrap.servers", broker)
            .set("group.id", &topic)
            .set("enable.auto.commit", "false")
            .set("auto.offset.reset", "earliest")
            .create()?;
        let mut assignment = TopicPartitionList::new();
        assignment.add_partition_offset(&topic, partition, Offset::Beginning)?;
        consumer.assign(&assignment)?;
        let first = time::timeout(Duration::from_secs(10), consumer.recv()).await??;
        let second = time::timeout(Duration::from_secs(10), consumer.recv()).await??;
        assert_eq!(first.payload(), Some(b"old-state".as_slice()));
        assert_eq!(second.payload(), Some(b"latest-state".as_slice()));
        assert_eq!((first.offset(), second.offset()), (0, 1));
        assert_eq!(second.offset(), offset);
        assert_eq!(dropped.completed.load(Ordering::Acquire), 1);
        eprintln!(
            "real Kafka retry ordering: mode={mode:?} dropped=1 oldOffset={} latestOffset={} partition={}",
            first.offset(),
            second.offset(),
            partition
        );
        producer.close(Duration::from_secs(2))?;
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    cancel.cancel();
    owner.await??;
    outcome
}
