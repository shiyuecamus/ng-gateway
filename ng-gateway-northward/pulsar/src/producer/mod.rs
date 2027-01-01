//! Explicit native producer ownership with bounded topic identities and shutdown.

use crate::{
    config::{PulsarCompression, PulsarProducerConfig},
    error::NativeFailure,
    handle::OutboundMessage,
};
use ng_gateway_sdk::{
    delivery::{
        output::{Output, Recorder},
        DeliveryError,
    },
    error::{NorthwardError, NorthwardResult},
};
use pulsar::{
    compression::Compression,
    producer::{Producer, ProducerOptions, SendFuture},
    routing_policy::RoutingPolicy,
    Error as PulsarError, Executor, Pulsar,
};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    time::{Duration, Instant},
};
use tokio::time;
use tokio_util::sync::CancellationToken;

/// Every native topic producer belongs to exactly one gateway connection attempt.
pub struct ProducerCache<Exe: Executor> {
    client: Pulsar<Exe>,
    config: PulsarProducerConfig,
    /// A scalar count freezes the logical route without expanding partition names.
    routes: BTreeMap<String, u32>,
    producers: BTreeMap<String, Producer<Exe>>,
    topic_bytes: usize,
    closing: bool,
    /// The exact native failure remains with its necessary producers after Session exit.
    pub(crate) close_failure: Option<ProducerCloseFailure>,
}

/// Exact retirement failure, retained by the producer owner rather than a waiter.
#[derive(Debug)]
pub(crate) enum ProducerCloseFailure {
    /// Includes typed original ProducerAssociation when supplied by the native owner.
    Native(PulsarError),
    /// The total monotonic close deadline elapsed without closure proof.
    Deadline,
    /// No representable monotonic deadline could be constructed.
    ClockRange,
}

impl From<&ProducerCloseFailure> for NorthwardError {
    /// Project a borrowed typed retirement failure into the SDK's shutdown contract.
    fn from(failure: &ProducerCloseFailure) -> Self {
        let reason = match failure {
            ProducerCloseFailure::Native(error) => {
                format!("Pulsar native close was not confirmed: {error}")
            }
            ProducerCloseFailure::Deadline => "Pulsar native close deadline elapsed".into(),
            ProducerCloseFailure::ClockRange => {
                "Pulsar close deadline exceeds the monotonic clock range".into()
            }
        };
        Self::ShutdownIncomplete { reason }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/producer_peer/mod.rs"]
mod peer_tests;

impl<Exe: Executor> ProducerCache<Exe> {
    /// Establish resource budgets without creating background batching workers.
    pub(crate) fn new(client: Pulsar<Exe>, config: PulsarProducerConfig) -> NorthwardResult<Self> {
        config.validate()?;
        Ok(Self {
            client,
            config,
            routes: BTreeMap::new(),
            producers: BTreeMap::new(),
            topic_bytes: 0,
            closing: false,
            close_failure: None,
        })
    }

    /// Create a bounded topic producer and submit one already-batched host payload.
    pub(crate) async fn send(
        &mut self,
        deadline: Instant,
        cancel: &CancellationToken,
        topic: String,
        message: OutboundMessage,
        observer: Option<&Recorder>,
    ) -> Result<SendFuture, DeliveryError> {
        if self.closing {
            return Err(DeliveryError::Disconnected);
        }
        let authorized = || {
            if cancel.is_cancelled() {
                return Err(DeliveryError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(DeliveryError::TimedOut);
            }
            Ok(())
        };
        authorized()?;
        let key = message
            .partition_key
            .as_deref()
            .filter(|key| !key.trim().is_empty())
            .ok_or_else(|| {
                DeliveryError::ConfigurationRejected(
                    "Pulsar stream key must be nonempty and stable".into(),
                )
            })?;
        let partitions = match self.routes.get(&topic) {
            Some(partitions) => *partitions,
            None => {
                self.check_budget(
                    self.routes.len(),
                    self.config.max_cached_topics,
                    topic.len(),
                    "logical route",
                )?;
                let partitions = self
                    .client
                    .lookup_partitioned_topic_number(&topic)
                    .await
                    .map_err(NativeFailure::from)?;
                self.topic_bytes += topic.len();
                self.routes.insert(topic.clone(), partitions);
                partitions
            }
        };
        authorized()?;
        let physical_topic = if partitions == 0 {
            topic
        } else {
            let partition =
                RoutingPolicy::compute_partition_index_for_key(key, partitions as usize);
            format!("{topic}-partition-{partition}")
        };
        if !self.producers.contains_key(&physical_topic) {
            // Reserve both the cache key and the native TopicProducer's own name.
            let physical_bytes = physical_topic.len().checked_mul(2).ok_or_else(|| {
                DeliveryError::ConfigurationRejected(
                    "Pulsar topic name byte budget overflow".into(),
                )
            })?;
            self.check_budget(
                self.producers.len(),
                self.config.max_physical_producers,
                physical_bytes,
                "physical producer",
            )?;
            let producer = self
                .client
                .producer()
                .with_topic(&physical_topic)
                .with_options(self.options())
                .build_single_topic()
                .await
                .map_err(NativeFailure::from)?;
            self.topic_bytes += physical_bytes;
            self.producers.insert(physical_topic.clone(), producer);
        }
        // Keep an uncancellable producer construction owned until it returns,
        // including when the caller's send deadline expired during the lookup.
        authorized()?;
        if let Some(observer) = observer {
            observer.retain(Output::PulsarTopic {
                topic: Cow::Borrowed(&physical_topic),
            });
        }
        let producer = self.producers.get_mut(&physical_topic).ok_or_else(|| {
            DeliveryError::ConfigurationRejected("native topic cache lost its producer".into())
        })?;
        authorized()?;
        match producer
            .submit_once(message, deadline, &|| authorized().is_ok())
            .await
        {
            Ok(receipt) => Ok(receipt),
            Err(error) => {
                authorized()?;
                Err(NativeFailure::from(error).into())
            }
        }
    }

    fn check_budget(
        &self,
        count: usize,
        count_limit: usize,
        additional_bytes: usize,
        resource: &str,
    ) -> Result<(), DeliveryError> {
        if count >= count_limit
            || additional_bytes
                > self
                    .config
                    .max_cached_topic_bytes
                    .saturating_sub(self.topic_bytes)
        {
            return Err(DeliveryError::ConfigurationRejected(format!(
                "Pulsar {resource} count/topic-name byte quota exceeded"
            )));
        }
        Ok(())
    }

    /// A replacement attempt is allowed only after every native close succeeds.
    pub(crate) async fn close(&mut self) -> NorthwardResult<()> {
        self.closing = true;
        let Some(deadline) =
            Instant::now().checked_add(Duration::from_millis(self.config.close_timeout_ms))
        else {
            let failure = ProducerCloseFailure::ClockRange;
            let error = NorthwardError::from(&failure);
            self.close_failure = Some(failure);
            return Err(error);
        };
        for producer in self.producers.values_mut() {
            let failure = match time::timeout_at(deadline.into(), producer.close()).await {
                Ok(Ok(())) => continue,
                Ok(Err(error)) => ProducerCloseFailure::Native(error),
                Err(_) => ProducerCloseFailure::Deadline,
            };
            let error = NorthwardError::from(&failure);
            self.close_failure = Some(failure);
            return Err(error);
        }
        self.close_failure = None;
        self.producers.clear();
        self.routes.clear();
        self.topic_bytes = 0;
        Ok(())
    }

    /// Disable the SDK's detached batch send/retry tasks; core owns payload batches.
    fn options(&self) -> ProducerOptions {
        let compression = match self.config.compression {
            PulsarCompression::None => Compression::None,
            PulsarCompression::Lz4 => Compression::Lz4(Default::default()),
            PulsarCompression::Zlib => Compression::Zlib(Default::default()),
            PulsarCompression::Zstd => Compression::Zstd(Default::default()),
            PulsarCompression::Snappy => Compression::Snappy(Default::default()),
        };
        ProducerOptions {
            compression: Some(compression),
            batch_size: None,
            batch_byte_size: None,
            batch_timeout: None,
            block_queue_if_full: false,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ProducerCache;
    use crate::{config::PulsarProducerConfig, executor::PulsarExecutor, handle::OutboundMessage};
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::{delivery::DeliveryError, error::NorthwardError};
    use pulsar::{routing_policy::RoutingPolicy, Pulsar, TokioExecutor};
    use reqwest::{Client, StatusCode};
    use serde_json::Value;
    use std::{
        collections::HashMap,
        env,
        error::Error,
        process::Command,
        str as std_str,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };
    use tokio::time;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn removed_native_batching_configuration_is_rejected() {
        assert!(serde_json::from_value::<PulsarProducerConfig>(
            serde_json::json!({"batchingEnabled":true})
        )
        .is_err());
    }

    /// Requires the isolated local broker started by the P4 verification run.
    #[tokio::test]
    #[ignore = "requires an isolated Pulsar broker on 127.0.0.1:16650"]
    async fn broker_receipt_close_and_cache_quota_are_native_boundaries(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder("pulsar://127.0.0.1:16650", work.clone())
            .build()
            .await?;
        let config = PulsarProducerConfig {
            max_cached_topics: 1,
            ..PulsarProducerConfig::default()
        };
        let mut cache = ProducerCache::new(client.clone(), config.clone())?;
        let topic = format!(
            "persistent://public/default/ng-p4-native-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        );
        let message = || OutboundMessage {
            data_owner: None,
            payload: b"state".to_vec(),
            partition_key: Some("device-1".into()),
            properties: HashMap::new(),
            event_time: None,
        };
        let receipt = cache
            .send(
                Instant::now() + Duration::from_secs(10),
                &CancellationToken::new(),
                topic.clone(),
                message(),
                None,
            )
            .await?;
        time::timeout(Duration::from_secs(10), receipt).await??;
        assert!(matches!(
            cache
                .send(
                    Instant::now() + Duration::from_secs(10),
                    &CancellationToken::new(),
                    format!("{topic}-second"),
                    message(),
                    None
                )
                .await,
            Err(DeliveryError::ConfigurationRejected(_))
        ));
        cache.close().await?;
        assert!(cache.producers.is_empty());
        assert!(matches!(
            cache
                .send(
                    Instant::now() + Duration::from_secs(10),
                    &CancellationToken::new(),
                    topic.clone(),
                    message(),
                    None
                )
                .await,
            Err(DeliveryError::Disconnected)
        ));
        let mut replacement = ProducerCache::new(client, config)?;
        time::timeout(
            Duration::from_secs(10),
            replacement
                .send(
                    Instant::now() + Duration::from_secs(10),
                    &CancellationToken::new(),
                    topic,
                    message(),
                    None,
                )
                .await?,
        )
        .await??;
        replacement.close().await?;
        let mut bytes_limited = ProducerCache::new(
            replacement.client.clone(),
            PulsarProducerConfig {
                max_cached_topic_bytes: 1,
                ..PulsarProducerConfig::default()
            },
        )?;
        assert!(matches!(
            bytes_limited
                .send(
                    Instant::now() + Duration::from_secs(10),
                    &CancellationToken::new(),
                    "persistent://public/default/too-long".into(),
                    message(),
                    None
                )
                .await,
            Err(DeliveryError::ConfigurationRejected(_))
        ));
        assert!(bytes_limited.producers.is_empty());
        bytes_limited.close().await?;
        drop(bytes_limited);
        drop(replacement);
        drop(cache);
        work.shutdown().await?;
        drop(work);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    /// The guard always resumes the test-owned broker, including assertion unwinds.
    struct PausedBroker {
        /// Explicit Docker context; no user's default context is silently selected.
        context: String,
        /// Immutable container identity supplied by the isolated test owner.
        container: String,
        /// This run's independently recorded ownership label.
        owner: String,
        /// Only this successful pause transaction grants this guard resume responsibility.
        paused_by_guard: bool,
    }

    impl PausedBroker {
        fn pause() -> Result<Self, Box<dyn Error>> {
            let mut broker = Self {
                context: env::var("NG_TEST_PULSAR_DOCKER_CONTEXT")?,
                container: env::var("NG_TEST_PULSAR_CONTAINER_ID")?,
                owner: env::var("NG_TEST_PULSAR_OWNER")?,
                paused_by_guard: false,
            };
            if broker.context.is_empty()
                || broker.context.len() > 128
                || broker.container.len() != 64
                || !broker
                    .container
                    .bytes()
                    .all(|value| value.is_ascii_hexdigit())
                || broker.owner.is_empty()
                || broker.owner.len() > 128
            {
                return Err("invalid explicitly owned Pulsar test broker identity".into());
            }
            broker.check_identity(false)?;
            let result = Command::new("docker")
                .args(["--context", &broker.context, "pause", &broker.container])
                .output()?;
            if !result.status.success() {
                return Err("failed to pause isolated test broker".into());
            }
            broker.paused_by_guard = true;
            broker.check_identity(true)?;
            Ok(broker)
        }

        /// Reject a foreign, stopped or unexpectedly paused container before any mutation.
        fn check_identity(&self, paused: bool) -> Result<(), Box<dyn Error>> {
            let result = Command::new("docker")
                .args(["--context", &self.context, "inspect", "--format",
                    "{{.Id}} {{index .Config.Labels \"com.nodegrove.uc11-owner\"}} {{.State.Running}} {{.State.Paused}}",
                    &self.container])
                .output()?;
            if !result.status.success() {
                return Err("cannot inspect the explicitly owned Pulsar test broker".into());
            }
            let text = std_str::from_utf8(&result.stdout)?;
            let fields: Vec<_> = text.split_whitespace().collect();
            if fields.len() != 4
                || fields[0] != self.container
                || fields[1] != self.owner
                || fields[2] != "true"
                || fields[3] != if paused { "true" } else { "false" }
            {
                return Err("Pulsar test broker ownership or lifecycle mismatch".into());
            }
            Ok(())
        }
    }

    impl Drop for PausedBroker {
        fn drop(&mut self) {
            if !self.paused_by_guard {
                return;
            }
            if let Err(error) = self.check_identity(true) {
                eprintln!("refused to resume a mismatched Pulsar test broker: {error}");
                return;
            }
            match Command::new("docker")
                .args(["--context", &self.context, "unpause", &self.container])
                .output()
            {
                Ok(result) if result.status.success() => {}
                result => eprintln!("failed to resume isolated test broker: {result:?}"),
            }
        }
    }

    #[tokio::test]
    #[ignore = "pauses the explicitly owned NG_TEST_PULSAR_CONTAINER_ID broker; supply context/owner and run alone"]
    async fn unconfirmed_native_close_retains_producers_and_rejects_new_sends(
    ) -> Result<(), Box<dyn Error>> {
        let client = Pulsar::builder("pulsar://127.0.0.1:16650", TokioExecutor)
            .build()
            .await?;
        let mut cache = ProducerCache::new(
            client,
            PulsarProducerConfig {
                close_timeout_ms: 30,
                ..PulsarProducerConfig::default()
            },
        )?;
        let message = || OutboundMessage {
            data_owner: None,
            payload: b"state".to_vec(),
            partition_key: Some("device-1".into()),
            properties: HashMap::new(),
            event_time: None,
        };
        let topic = format!(
            "persistent://public/default/ng-p4-close-failure-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        );
        time::timeout(
            Duration::from_secs(10),
            cache
                .send(
                    Instant::now() + Duration::from_secs(10),
                    &CancellationToken::new(),
                    topic.clone(),
                    message(),
                    None,
                )
                .await?,
        )
        .await??;
        let paused = PausedBroker::pause()?;
        assert!(matches!(
            cache.close().await,
            Err(NorthwardError::ShutdownIncomplete { .. })
        ));
        assert_eq!(cache.producers.len(), 1);
        assert!(matches!(
            cache
                .send(
                    Instant::now() + Duration::from_secs(10),
                    &CancellationToken::new(),
                    topic,
                    message(),
                    None
                )
                .await,
            Err(DeliveryError::Disconnected)
        ));
        drop(paused);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the isolated Pulsar broker/admin on 127.0.0.1:16650/18080"]
    async fn partitioned_topics_create_only_budgeted_physical_producers_and_freeze_routes(
    ) -> Result<(), Box<dyn Error>> {
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let name = format!("ng-p4-partitions-{suffix}");
        let topic = format!("persistent://public/default/{name}");
        let admin = Client::new();
        let admin_topic =
            format!("http://127.0.0.1:18080/admin/v2/persistent/public/default/{name}");
        admin
            .put(format!("{admin_topic}/partitions"))
            .json(&64)
            .send()
            .await?
            .error_for_status()?;
        let original = ByteBudget::try_new(1024 * 1024)?;
        let root = original.used_bytes();
        let work = PulsarExecutor::new(&original, 64, 2)?;
        let client = Pulsar::builder("pulsar://127.0.0.1:16650", work.clone())
            .build()
            .await?;
        let config = PulsarProducerConfig {
            max_cached_topics: 1,
            max_physical_producers: 1,
            ..PulsarProducerConfig::default()
        };
        let mut cache = ProducerCache::new(client.clone(), config.clone())?;
        let key = (0..1024)
            .map(|index| format!("device-{index}"))
            .find(|key| RoutingPolicy::compute_partition_index_for_key(key, 128) >= 64)
            .ok_or("missing deterministic key fixture")?;
        let selected = RoutingPolicy::compute_partition_index_for_key(&key, 64);
        let second_key = (0..1024)
            .map(|index| format!("second-{index}"))
            .find(|key| RoutingPolicy::compute_partition_index_for_key(key, 64) != selected)
            .ok_or("missing second key fixture")?;
        let message = |key: &str| OutboundMessage {
            data_owner: None,
            payload: b"state".to_vec(),
            partition_key: Some(key.into()),
            properties: HashMap::new(),
            event_time: None,
        };
        for _ in 0..3 {
            time::timeout(
                Duration::from_secs(10),
                cache
                    .send(
                        Instant::now() + Duration::from_secs(10),
                        &CancellationToken::new(),
                        topic.clone(),
                        message(&key),
                        None,
                    )
                    .await?,
            )
            .await??;
        }
        assert_eq!(cache.routes.get(&topic), Some(&64));
        assert_eq!(cache.producers.len(), 1);
        assert!(cache
            .producers
            .values()
            .all(|producer| producer.partitions().is_none()));
        let physical = format!("{topic}-partition-{selected}");
        assert!(cache.producers.contains_key(&physical));
        assert_eq!(cache.topic_bytes, topic.len() + 2 * physical.len());
        let stats: Value = admin
            .get(format!("{admin_topic}-partition-{selected}/stats"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(stats["publishers"].as_array().map(Vec::len), Some(1));
        assert!(matches!(
            cache
                .send(
                    Instant::now() + Duration::from_secs(10),
                    &CancellationToken::new(),
                    topic.clone(),
                    message(&second_key),
                    None
                )
                .await,
            Err(DeliveryError::ConfigurationRejected(_))
        ));
        assert_eq!(cache.producers.len(), 1);
        let second = RoutingPolicy::compute_partition_index_for_key(&second_key, 64);
        let response = admin
            .get(format!("{admin_topic}-partition-{second}/stats"))
            .send()
            .await?;
        if response.status() != StatusCode::NOT_FOUND {
            let stats: Value = response.error_for_status()?.json().await?;
            assert_eq!(stats["publishers"].as_array().map(Vec::len), Some(0));
        }
        admin
            .post(format!("{admin_topic}/partitions"))
            .json(&128)
            .send()
            .await?
            .error_for_status()?;
        time::timeout(
            Duration::from_secs(10),
            cache
                .send(
                    Instant::now() + Duration::from_secs(10),
                    &CancellationToken::new(),
                    topic.clone(),
                    message(&key),
                    None,
                )
                .await?,
        )
        .await??;
        assert_eq!(cache.routes.get(&topic), Some(&64));
        assert!(cache.producers.contains_key(&physical));
        cache.close().await?;
        let mut replacement = ProducerCache::new(client.clone(), config)?;
        time::timeout(
            Duration::from_secs(10),
            replacement
                .send(
                    Instant::now() + Duration::from_secs(10),
                    &CancellationToken::new(),
                    topic.clone(),
                    message(&key),
                    None,
                )
                .await?,
        )
        .await??;
        let next = RoutingPolicy::compute_partition_index_for_key(&key, 128);
        assert_eq!(replacement.routes.get(&topic), Some(&128));
        assert!(replacement
            .producers
            .contains_key(&format!("{topic}-partition-{next}")));
        replacement.close().await?;
        let name_bytes = topic.len() + 2 * format!("{topic}-partition-{next}").len();
        let mut byte_limited = ProducerCache::new(
            client,
            PulsarProducerConfig {
                max_cached_topic_bytes: name_bytes - 1,
                ..PulsarProducerConfig::default()
            },
        )?;
        assert!(matches!(
            byte_limited
                .send(
                    Instant::now() + Duration::from_secs(10),
                    &CancellationToken::new(),
                    topic.clone(),
                    message(&key),
                    None
                )
                .await,
            Err(DeliveryError::ConfigurationRejected(_))
        ));
        assert!(byte_limited.producers.is_empty());
        assert_eq!(byte_limited.topic_bytes, topic.len());
        byte_limited.close().await?;
        drop(replacement);
        drop(cache);
        drop(byte_limited);
        work.shutdown().await?;
        drop(work);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }
}
