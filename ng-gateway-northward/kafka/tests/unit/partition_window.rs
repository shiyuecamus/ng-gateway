//! Run the production pause and settlement logic against librdkafka. The
//! broker rejection and the assignment callback are distinct protocol events.
use super::{Assignment, Disposition, OffsetAssignment, PartitionWindow, PendingOffset};
use ng_gateway_northward_codec::downlink::{DownlinkKind, DownlinkRouteTable, EventDownlink};
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::admission::ByteBudget as SdkBudget;
use rdkafka::{
    consumer::{BaseConsumer, CommitMode, Consumer, ConsumerContext},
    mocking::MockCluster,
    producer::{BaseProducer, BaseRecord, Producer},
    types::{RDKafkaApiKey, RDKafkaRespErr},
    ClientConfig, Message, Offset, TopicPartitionList,
};
use std::{
    error::Error,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{sync::watch, time::Instant as TokioInstant};
use tokio_util::sync::CancellationToken;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
const TOPIC: &str = "receipt-window";
const LIMIT: Duration = Duration::from_secs(5);

fn coordinates(
    consumer: &BaseConsumer<OffsetAssignment>,
    limit: Duration,
) -> TestResult<Option<(i32, i64)>> {
    Ok(consumer
        .poll(limit)
        .transpose()?
        .map(|m| (m.partition(), m.offset())))
}

fn receipt(budget: &ByteBudget, partition: i32) -> TestResult<PendingOffset> {
    Ok(PendingOffset {
        key: (TOPIC.to_owned(), partition),
        value: 0,
        input: None,
        successful: Disposition::Commit,
        credit: budget.reserve(2048).ok_or("missing receipt budget")?,
    })
}

fn settlement_case(refuse: bool, other: Disposition) -> TestResult {
    let cluster = MockCluster::new(1)?;
    cluster.create_topic(TOPIC, 2, 1)?;
    let mut config = ClientConfig::new();
    config.set("bootstrap.servers", cluster.bootstrap_servers());
    let producer: BaseProducer = config.create()?;
    let write = |partition: i32, value: &str| -> TestResult {
        producer
            .send(
                BaseRecord::<(), str>::to(TOPIC)
                    .partition(partition)
                    .payload(value),
            )
            .map_err(|(error, _)| error)?;
        Ok(())
    };
    let original = SdkBudget::try_new(1024 * 1024)?;
    let budget = native_budget(&original)?;
    let rule = EventDownlink {
        enabled: true,
        topic: TOPIC.into(),
        ..Default::default()
    };
    let routes =
        DownlinkRouteTable::compile(true, &[(DownlinkKind::WritePoint, &rule)], &original)?
            .ok_or("no route")?;
    let (assignment, _observations) = watch::channel(Assignment::Enrolling(TokioInstant::now()));
    let consumer: BaseConsumer<OffsetAssignment> = config
        .set("group.id", "receipt-window")
        .set("enable.auto.commit", "false")
        .set("enable.auto.offset.store", "false")
        .set("auto.offset.reset", "error")
        .create_with_context(OffsetAssignment {
            routes,
            cancel: CancellationToken::new(),
            closing: AtomicBool::new(false),
            failure: Mutex::new(None),
            assignment,
            epoch: AtomicU64::new(0),
        })?;
    let context = consumer.context();
    let mut partitions = TopicPartitionList::new();
    for p in [0, 1] {
        partitions.add_partition_offset(TOPIC, p, Offset::Offset(0))?;
    }
    consumer.commit(&partitions, CommitMode::Sync)?;
    context.rebalance(
        &consumer,
        RDKafkaRespErr::RD_KAFKA_RESP_ERR__ASSIGN_PARTITIONS,
        &mut partitions,
    );
    context.check_failure()?;
    assert!(context.can_consume());
    let baseline = budget.used_bytes();
    let mut window = PartitionWindow::default();
    let a = receipt(&budget, 0)?;
    let b = receipt(&budget, 1)?;
    for p in [0, 1] {
        write(p, "first")?;
        producer.flush(LIMIT)?;
        assert_eq!(coordinates(&consumer, LIMIT)?, Some((p, 0)));
        window.pause(&consumer, if p == 0 { &a.key } else { &b.key }, 2)?;
    }
    assert!(window.saturated);
    write(0, "must wait for A")?;
    if other == Disposition::External {
        write(1, "next B")?;
    }
    producer.flush(LIMIT)?;
    let cursor = || -> TestResult<Offset> {
        let mut lookup = TopicPartitionList::new();
        lookup.add_partition(TOPIC, 0);
        let stored = consumer.committed_offsets(lookup, LIMIT)?;
        let position = stored.find_partition(TOPIC, 0).ok_or("A absent")?;
        position.error()?;
        Ok(position.offset())
    };
    if refuse {
        cluster.request_errors(
            RDKafkaApiKey::OffsetCommit,
            &[RDKafkaRespErr::RD_KAFKA_RESP_ERR_REBALANCE_IN_PROGRESS],
        );
    }
    window.settle(&consumer, a, Disposition::Commit)?;
    let expected = if refuse { 0 } else { 1 };
    assert_eq!(cursor()?, Offset::Offset(expected));
    assert!(!consumer.assignment_lost());
    assert_eq!(context.epoch.load(Ordering::Acquire), 0);
    window.settle(&consumer, b, other)?;
    let mut observed = Vec::new();
    let deadline = Instant::now() + LIMIT;
    let next_b = if other == Disposition::Retry { 0 } else { 1 };
    while observed.len() < 2 {
        let done = observed.contains(&(1, next_b));
        let interval = if refuse && done {
            Duration::from_millis(500)
        } else {
            deadline.saturating_duration_since(Instant::now())
        };
        let Some(position) = coordinates(&consumer, interval)? else {
            break;
        };
        observed.push(position);
    }
    observed.sort_unstable();
    assert_eq!(context.epoch.load(Ordering::Acquire), 0);
    assert!(!consumer.assignment_lost());
    assert_eq!(cursor()?, Offset::Offset(expected));
    if refuse {
        assert_eq!(
            observed,
            vec![(1, next_b)],
            "A resumed before the revoke callback"
        );
        assert!(
            budget.used_bytes() > baseline && budget.used_bytes() < baseline + 2048,
            "the frozen coordinate keeps its charge and releases the decoded payload"
        );
        let duplicate = receipt(&budget, 0)?;
        assert!(window
            .settle(&consumer, duplicate, Disposition::Commit)
            .is_err());
        assert_eq!(cursor()?, Offset::Offset(0));
        assert!(window.pause(&consumer, &(TOPIC.to_owned(), 0), 2).is_err());
    } else {
        assert_eq!(observed, vec![(0, 1), (1, next_b)]);
        assert_eq!(budget.used_bytes(), baseline);
    }
    context.rebalance(
        &consumer,
        RDKafkaRespErr::RD_KAFKA_RESP_ERR__REVOKE_PARTITIONS,
        &mut partitions,
    );
    context.check_failure()?;
    assert_eq!(context.epoch.load(Ordering::Acquire), 1);
    drop(window);
    assert_eq!(budget.used_bytes(), baseline);
    let mut next = TopicPartitionList::new();
    next.add_partition(TOPIC, 0);
    context.rebalance(
        &consumer,
        RDKafkaRespErr::RD_KAFKA_RESP_ERR__ASSIGN_PARTITIONS,
        &mut next,
    );
    context.check_failure()?;
    assert_eq!(coordinates(&consumer, LIMIT)?, Some((0, expected)));
    assert_eq!(cursor()?, Offset::Offset(expected));
    Ok(())
}

#[test]
fn settled_commits_can_resume_in_the_same_generation() -> TestResult {
    settlement_case(false, Disposition::Retry)
}
#[test]
fn retry_on_another_partition_cannot_release_a_refused_commit() -> TestResult {
    settlement_case(true, Disposition::Retry)
}
#[test]
fn external_acknowledgement_cannot_release_a_refused_commit() -> TestResult {
    settlement_case(true, Disposition::External)
}
