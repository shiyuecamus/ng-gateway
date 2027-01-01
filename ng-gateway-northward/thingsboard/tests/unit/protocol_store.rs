use super::{
    journal::CHUNK_BYTES, layout::DecodeLayout, Checkpoint, Encoding, LaneRecord, ProtocolJournal,
    ReplayAuthority,
};
use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
use ng_gateway_sdk::{
    admission::ByteBudget,
    error::{NorthwardError, NorthwardResult},
    northward::extension::ExtensionStore,
};

use rumqttc::{
    PersistedAckMode, PersistedFilter, PersistedIncomingQos2, PersistedPubRel, PersistedPublish,
    PersistedQoS, PersistedRequest, PersistedSession, PersistedSubscribe, PersistedUnsubscribe,
    SessionStoreKey,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    error::Error,
    io::ErrorKind as StdErrorKind,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

/// Isolated app-store fault fixture. It runs no real host actor, SQL or platform workflow.
#[derive(Default)]
struct Backend {
    values: Mutex<HashMap<String, Value>>,
    mutations: AtomicUsize,
    reads: AtomicUsize,
    failure: Mutex<Option<(usize, bool)>>,
    pause: Mutex<Option<usize>>,
    entered: Notify,
    release: Notify,
    largest_request: AtomicUsize,
    batch_key_limit: AtomicUsize,
}

impl Backend {
    async fn mutate<T>(
        &self,
        change: impl FnOnce(&mut HashMap<String, Value>) -> NorthwardResult<T> + Send,
    ) -> NorthwardResult<T> {
        let nth = self.mutations.fetch_add(1, Ordering::AcqRel) + 1;
        let fault = *self.failure.lock().await;
        if fault == Some((nth, false)) {
            return Err(NorthwardError::QueueFull);
        }
        let output = {
            let mut values = self.values.lock().await;
            change(&mut values)?
        };
        if *self.pause.lock().await == Some(nth) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        if fault == Some((nth, true)) {
            return Err(NorthwardError::Timeout {
                operation: "fixture mutation may have committed".into(),
                timeout_ms: 1,
            });
        }
        Ok(output)
    }

    fn erased(self: &Arc<Self>) -> Arc<dyn ExtensionStore> {
        Arc::clone(self) as Arc<dyn ExtensionStore>
    }
}

#[async_trait::async_trait]
impl ExtensionStore for Backend {
    async fn delete(&self, key: &str) -> NorthwardResult<bool> {
        self.mutate(|values| Ok(values.remove(key).is_some())).await
    }
    async fn delete_many(&self, keys: &[&str]) -> NorthwardResult<u64> {
        let limit = self.batch_key_limit.load(Ordering::Acquire);
        if limit != 0 && keys.len() > limit {
            return Err(NorthwardError::ResourceExhausted {
                resource: "fixture extension key budget".into(),
            });
        }
        self.mutate(|values| Ok(keys.iter().filter_map(|key| values.remove(*key)).count() as u64))
            .await
    }
    async fn get_raw(&self, key: &str) -> NorthwardResult<Option<Value>> {
        self.reads.fetch_add(1, Ordering::AcqRel);
        Ok(self.values.lock().await.get(key).cloned())
    }
    async fn set_raw(&self, key: &str, value: Value) -> NorthwardResult<()> {
        self.mutate(|values| {
            let bytes =
                serde_json::to_vec(&value).map_err(|error| NorthwardError::SerializationError {
                    reason: error.to_string(),
                })?;
            self.largest_request
                .fetch_max(bytes.len() + key.len() + 64, Ordering::AcqRel);
            values.insert(key.to_owned(), value);
            Ok(())
        })
        .await
    }
    async fn exists(&self, _: &str) -> NorthwardResult<bool> {
        Err(NorthwardError::NotConnected)
    }
    async fn keys(&self) -> NorthwardResult<Vec<String>> {
        Err(NorthwardError::NotConnected)
    }
    async fn clear(&self) -> NorthwardResult<u64> {
        Err(NorthwardError::NotConnected)
    }
    async fn len(&self) -> NorthwardResult<usize> {
        Err(NorthwardError::NotConnected)
    }
    async fn get_many_raw(&self, _: &[&str]) -> NorthwardResult<HashMap<String, Value>> {
        Err(NorthwardError::NotConnected)
    }
}

fn snapshot(payload: usize) -> PersistedSession {
    PersistedSession {
        format_version: 1,
        client_id: "fixture-client".into(),
        clean_session: false,
        max_inflight: 100,
        ack_mode: PersistedAckMode::Automatic,
        last_pkid: 4,
        last_puback: 0,
        replay: vec![
            PersistedRequest::Publish(PersistedPublish {
                dup: true,
                qos: PersistedQoS::ExactlyOnce,
                retain: false,
                topic: b"v1/gateway/telemetry".to_vec(),
                pkid: 1,
                payload: vec![b'x'; payload],
            }),
            PersistedRequest::PubRel(PersistedPubRel { pkid: 2 }),
            PersistedRequest::Subscribe(PersistedSubscribe {
                pkid: 3,
                filters: vec![PersistedFilter {
                    path: "v1/gateway/rpc".into(),
                    qos: PersistedQoS::AtLeastOnce,
                }],
            }),
            PersistedRequest::Unsubscribe(PersistedUnsubscribe {
                pkid: 4,
                topics: vec!["old/topic".into()],
            }),
        ],
        incoming_qos2: vec![
            PersistedIncomingQos2 { pkid: 41 },
            PersistedIncomingQos2 { pkid: 42 },
        ],
    }
}

fn lanes() -> [LaneRecord; 2] {
    [
        LaneRecord {
            packet_id: 1,
            reply: false,
        },
        LaneRecord {
            packet_id: 2,
            reply: true,
        },
    ]
}
fn key() -> SessionStoreKey {
    SessionStoreKey::new("fixture-broker:1883", "fixture-client")
}
fn authority(original: &ByteBudget) -> ReplayAuthority {
    ReplayAuthority::new(original.clone(), Instant::now() + Duration::from_secs(600))
}

fn assert_state(checkpoint: &Checkpoint, expected: &PersistedSession) {
    assert_eq!(&checkpoint.native, expected);
    assert_eq!(checkpoint.lanes, lanes());
}

#[tokio::test]
async fn complete_native_checkpoint_roundtrips_inline_and_chunks_and_retires_at_last_owner(
) -> TestResult {
    for payload in [1, 2 * CHUNK_BYTES, 8 * CHUNK_BYTES] {
        let original = ByteBudget::try_new(32 * 1024 * 1024)?;
        let baseline = original.used_bytes();
        let backend = Arc::new(Backend::default());
        let journal = ProtocolJournal::new(original.clone(), backend.erased(), 1024 * 1024)?;
        let owner = authority(&original);
        let native = snapshot(payload);
        journal
            .save(&key(), &native, &lanes(), Some(&owner))
            .await?;
        if payload == 8 * CHUNK_BYTES {
            let values = backend.values.lock().await;
            let record = values
                .get("mqtt.protocol.v1.root")
                .ok_or("missing large publication")?;
            assert!(
                record["data"]["bytes"]
                    .as_u64()
                    .ok_or("missing large size")?
                    > 256 * 1024
            );
        }
        let loaded = journal
            .load(&key(), Some(&owner))
            .await?
            .ok_or("missing checkpoint")?;
        assert_state(&loaded, &native);
        assert!(loaded.retained().is_admitted_by(&original));
        let held = original.used_bytes();
        let alias = loaded.retained().clone();
        drop(loaded);
        assert_eq!(original.used_bytes(), held);
        drop(alias);
        assert_eq!(original.used_bytes(), baseline);
        assert!(backend.largest_request.load(Ordering::Acquire) < 256 * 1024);
        journal.clear(&key()).await?;
        assert!(journal.load(&key(), None).await?.is_none());
        assert_eq!(
            backend.values.lock().await.len(),
            1,
            "only the atomic tombstone remains"
        );
        assert_eq!(original.used_bytes(), baseline);
    }
    Ok(())
}

#[tokio::test]
async fn every_chunk_publication_failure_before_or_after_commit_returns_one_complete_generation(
) -> TestResult {
    // Mutation cuts include marker, every new chunk, publication, old cleanup and marker removal.
    let mutation_count = {
        let original = ByteBudget::try_new(32 * 1024 * 1024)?;
        let backend = Arc::new(Backend::default());
        let journal = ProtocolJournal::new(original.clone(), backend.erased(), 1024 * 1024)?;
        let owner = authority(&original);
        journal
            .save(&key(), &snapshot(CHUNK_BYTES), &lanes(), Some(&owner))
            .await?;
        backend.mutations.store(0, Ordering::Release);
        journal
            .save(&key(), &snapshot(2 * CHUNK_BYTES), &lanes(), Some(&owner))
            .await?;
        backend.mutations.load(Ordering::Acquire)
    };
    for after in [false, true] {
        for cut in 1..=mutation_count {
            let original = ByteBudget::try_new(32 * 1024 * 1024)?;
            let baseline = original.used_bytes();
            let backend = Arc::new(Backend::default());
            let journal = ProtocolJournal::new(original.clone(), backend.erased(), 1024 * 1024)?;
            let owner = authority(&original);
            let old = snapshot(CHUNK_BYTES);
            let new = snapshot(2 * CHUNK_BYTES);
            journal.save(&key(), &old, &lanes(), Some(&owner)).await?;
            backend.mutations.store(0, Ordering::Release);
            *backend.failure.lock().await = Some((cut, after));
            let result = journal.save(&key(), &new, &lanes(), Some(&owner)).await;
            assert!(
                result.is_err(),
                "the requested publication cut must be reached"
            );
            assert_eq!(backend.mutations.load(Ordering::Acquire), cut);
            assert_eq!(
                result.err().ok_or("missing injected error")?.kind(),
                if after {
                    StdErrorKind::TimedOut
                } else {
                    StdErrorKind::WouldBlock
                }
            );
            *backend.failure.lock().await = None;
            let loaded = journal
                .load(&key(), Some(&owner))
                .await?
                .ok_or("missing prior or committed generation")?;
            assert!(
                loaded.native == old || loaded.native == new,
                "a torn checkpoint must never be observable"
            );
            drop(loaded);
            let values = backend.values.lock().await;
            assert!(!values.contains_key("mqtt.protocol.v1.pending"));
            let root = values
                .get("mqtt.protocol.v1.root")
                .ok_or("missing publication")?;
            let parts = root["data"]["parts"].as_u64().ok_or("missing part count")? as usize;
            assert_eq!(
                values.len(),
                parts + 1,
                "unpublished and superseded chunks must retire"
            );
            drop(values);
            assert_eq!(original.used_bytes(), baseline);
        }
    }
    Ok(())
}

#[tokio::test]
async fn durable_replay_preserves_identity() -> TestResult {
    let original = ByteBudget::try_new(32 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    for size in [1, 2 * CHUNK_BYTES] {
        let backend = Arc::new(Backend::default());
        let journal = ProtocolJournal::new(original.clone(), backend.erased(), 1024 * 1024)?;
        let owner = authority(&original);
        let marked = snapshot(size);
        let mut draft = marked.clone();
        let Some(PersistedRequest::Publish(first_publish)) = draft.replay.first_mut() else {
            return Err("fixture missing original MQTT publish".into());
        };
        first_publish.dup = false;
        journal.save(&key(), &draft, &lanes(), Some(&owner)).await?;
        let first_mutations = backend.mutations.load(Ordering::Acquire);
        assert!(first_mutations > 0);

        journal
            .save(&key(), &marked, &lanes(), Some(&owner))
            .await?;
        assert_eq!(backend.mutations.load(Ordering::Acquire), first_mutations);

        journal
            .save(&key(), &marked, &lanes(), Some(&owner))
            .await?;
        assert!(backend.mutations.load(Ordering::Acquire) > first_mutations);

        let stored = journal
            .load(&key(), Some(&owner))
            .await?
            .ok_or("missing durable MQTT replay image")?;
        assert_state(&stored, &marked);
        assert_ne!(stored.native, draft);
        drop(stored);
        assert_eq!(original.used_bytes(), baseline);
    }
    Ok(())
}

#[tokio::test]
async fn retry_reads_uncertain_publication() -> TestResult {
    let original = ByteBudget::try_new(32 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let backend = Arc::new(Backend::default());
    let journal = ProtocolJournal::new(original.clone(), backend.erased(), 1024 * 1024)?;
    let owner = authority(&original);
    let inline = snapshot(1);
    let chunked = snapshot(CHUNK_BYTES);
    journal
        .save(&key(), &inline, &lanes(), Some(&owner))
        .await?;
    let initial_reads = backend.reads.load(Ordering::Acquire);
    assert!(initial_reads > 0);
    journal
        .save(&key(), &inline, &lanes(), Some(&owner))
        .await?;
    assert_eq!(backend.reads.load(Ordering::Acquire), initial_reads);

    // Persist the marker and an unpublished chunk, then lose the original completion.
    let interrupted = backend.mutations.load(Ordering::Acquire) + 2;
    *backend.failure.lock().await = Some((interrupted, true));
    assert_eq!(
        journal
            .save(&key(), &chunked, &lanes(), Some(&owner))
            .await
            .err()
            .ok_or("checkpoint unexpectedly confirmed")?
            .kind(),
        StdErrorKind::TimedOut
    );
    *backend.failure.lock().await = None;

    // Retry publication before any load or explicit recovery can refresh the in-memory head.
    journal
        .save(&key(), &inline, &lanes(), Some(&owner))
        .await?;
    assert!(backend.reads.load(Ordering::Acquire) > initial_reads);
    let loaded = journal
        .load(&key(), Some(&owner))
        .await?
        .ok_or("missing complete retried checkpoint")?;
    assert_state(&loaded, &inline);
    drop(loaded);
    assert_eq!(backend.values.lock().await.len(), 1);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn cancelled_publication_is_joined_and_resolved_from_the_confirmed_record() -> TestResult {
    let original = ByteBudget::try_new(32 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let backend = Arc::new(Backend::default());
    let journal = Arc::new(ProtocolJournal::new(
        original.clone(),
        backend.erased(),
        1024 * 1024,
    )?);
    let owner = authority(&original);
    let old = snapshot(CHUNK_BYTES);
    journal.save(&key(), &old, &lanes(), Some(&owner)).await?;
    backend.mutations.store(0, Ordering::Release);
    *backend.pause.lock().await = Some(2);
    let task = tokio::spawn({
        let journal = Arc::clone(&journal);
        let original = original.clone();
        let instance = owner.instance;
        let deadline = owner.deadline;
        async move {
            let owner = ReplayAuthority {
                instance,
                deadline,
                original,
            };
            journal
                .save(&key(), &snapshot(2 * CHUNK_BYTES), &lanes(), Some(&owner))
                .await
        }
    });
    backend.entered.notified().await;
    task.abort();
    assert!(task.await.is_err_and(|error| error.is_cancelled()));
    *backend.pause.lock().await = None;
    let loaded = journal
        .load(&key(), Some(&owner))
        .await?
        .ok_or("missing original checkpoint")?;
    assert_state(&loaded, &old);
    drop(loaded);
    assert!(!backend
        .values
        .lock()
        .await
        .contains_key("mqtt.protocol.v1.pending"));
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn clear_unknown_commit_never_resurrects_a_checkpoint() -> TestResult {
    let mutation_count = {
        let original = ByteBudget::try_new(32 * 1024 * 1024)?;
        let backend = Arc::new(Backend::default());
        let journal = ProtocolJournal::new(original.clone(), backend.erased(), 1024 * 1024)?;
        let owner = authority(&original);
        journal
            .save(&key(), &snapshot(CHUNK_BYTES), &lanes(), Some(&owner))
            .await?;
        backend.mutations.store(0, Ordering::Release);
        journal.clear(&key()).await?;
        backend.mutations.load(Ordering::Acquire)
    };
    for after in [false, true] {
        for cut in 1..=mutation_count {
            let original = ByteBudget::try_new(32 * 1024 * 1024)?;
            let baseline = original.used_bytes();
            let backend = Arc::new(Backend::default());
            let journal = ProtocolJournal::new(original.clone(), backend.erased(), 1024 * 1024)?;
            let owner = authority(&original);
            let native = snapshot(CHUNK_BYTES);
            journal
                .save(&key(), &native, &lanes(), Some(&owner))
                .await?;
            backend.mutations.store(0, Ordering::Release);
            *backend.failure.lock().await = Some((cut, after));
            let result = journal.clear(&key()).await;
            assert!(result.is_err(), "the requested clear cut must be reached");
            assert_eq!(backend.mutations.load(Ordering::Acquire), cut);
            *backend.failure.lock().await = None;
            let empty = backend
                .values
                .lock()
                .await
                .get("mqtt.protocol.v1.root")
                .is_some_and(|root| root["data"].is_null());
            let loaded = journal.load(&key(), Some(&owner)).await?;
            if result.is_ok() || empty {
                assert!(loaded.is_none());
            } else {
                let loaded = loaded.ok_or("original checkpoint lost")?;
                assert_state(&loaded, &native);
            }
            assert_eq!(original.used_bytes(), baseline);
        }
    }
    Ok(())
}

#[tokio::test]
async fn original_outgoing_authority_deadline_scope_and_quota_cannot_be_replaced() -> TestResult {
    let original = ByteBudget::try_new(32 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let backend = Arc::new(Backend::default());
    let journal = ProtocolJournal::new(original.clone(), backend.erased(), 1024 * 1024)?;
    let owner = authority(&original);
    let native = snapshot(1);
    assert_eq!(
        journal
            .save(&key(), &native, &lanes(), None)
            .await
            .err()
            .ok_or("missing authority accepted")?
            .kind(),
        StdErrorKind::PermissionDenied
    );
    journal
        .save(&key(), &native, &lanes(), Some(&owner))
        .await?;
    for wrong in [
        ReplayAuthority {
            instance: Uuid::new_v4(),
            deadline: owner.deadline,
            original: original.clone(),
        },
        ReplayAuthority {
            instance: owner.instance,
            deadline: Instant::now() - Duration::from_secs(1),
            original: original.clone(),
        },
        ReplayAuthority {
            instance: owner.instance,
            deadline: owner.deadline,
            original: ByteBudget::try_new(original.limit())?,
        },
    ] {
        assert_eq!(
            journal
                .load(&key(), Some(&wrong))
                .await
                .err()
                .ok_or("replacement authority accepted")?
                .kind(),
            StdErrorKind::PermissionDenied
        );
        assert_eq!(original.used_bytes(), baseline);
    }
    assert_eq!(
        journal
            .load(
                &SessionStoreKey::new("other-broker", "fixture-client"),
                Some(&owner)
            )
            .await
            .err()
            .ok_or("wrong scope accepted")?
            .kind(),
        StdErrorKind::InvalidData
    );
    let pressure = original
        .reserve(original.limit() - baseline)
        .ok_or("fixture pressure admission")?;
    assert_eq!(
        journal
            .save(&key(), &native, &lanes(), Some(&owner))
            .await
            .err()
            .ok_or("quota bypass")?
            .kind(),
        StdErrorKind::OutOfMemory
    );
    drop(pressure);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn incoming_only_state_survives_owner_loss_without_replaying_outgoing_work() -> TestResult {
    let original = ByteBudget::try_new(32 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let backend = Arc::new(Backend::default());
    let journal = ProtocolJournal::new(original.clone(), backend.erased(), 1024 * 1024)?;
    let mut native = snapshot(1);
    native.replay.clear();
    journal.save(&key(), &native, &[], None).await?;
    let loaded = journal
        .load(&key(), None)
        .await?
        .ok_or("lost incoming dedup")?;
    assert_eq!(loaded.native, native);
    assert!(loaded.lanes.is_empty());
    drop(loaded);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn forged_canonical_collection_count_fails_before_native_vector_allocation() -> TestResult {
    let original = ByteBudget::try_new(32 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let backend = Arc::new(Backend::default());
    let journal = ProtocolJournal::new(original.clone(), backend.erased(), 1024 * 1024)?;
    let mut native = snapshot(1);
    native.replay.clear();
    native.incoming_qos2.clear();
    let mut raw = native.encode()?;
    let count_at = 12 + 4 + native.client_id.len() + 8;
    raw[count_at..count_at + 4].copy_from_slice(&1_000_000u32.to_be_bytes());
    assert!(DecodeLayout::inspect(&raw).is_err());
    let encoded = STANDARD_NO_PAD.encode(raw);
    let bytes = serde_json::to_vec(&Encoding {
        version: 2,
        scope: super::scope_digest(&key()),
        owner: None,
        lanes: &[],
        native: &encoded,
    })?;
    journal.journal.publish(&bytes, false).await?;
    let error = journal
        .load(&key(), None)
        .await
        .err()
        .ok_or("forged allocation declaration accepted")?;
    assert_eq!(error.kind(), StdErrorKind::InvalidData);
    assert!(error.to_string().contains("allocation layout"));
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn corrupt_new_publication_keeps_previous_chunks_until_explicit_reset() -> TestResult {
    let original = ByteBudget::try_new(32 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let backend = Arc::new(Backend::default());
    let journal = ProtocolJournal::new(original.clone(), backend.erased(), 1024 * 1024)?;
    let owner = authority(&original);
    journal
        .save(&key(), &snapshot(CHUNK_BYTES), &lanes(), Some(&owner))
        .await?;
    let old_id = {
        let values = backend.values.lock().await;
        let root = values
            .get("mqtt.protocol.v1.root")
            .ok_or("missing old publication")?;
        Uuid::parse_str(root["data"]["id"].as_str().ok_or("missing old id")?)?
    };
    backend.mutations.store(0, Ordering::Release);
    *backend.failure.lock().await = Some((5, true));
    assert!(journal
        .save(&key(), &snapshot(2 * CHUNK_BYTES), &lanes(), Some(&owner))
        .await
        .is_err());
    *backend.failure.lock().await = None;
    {
        let mut values = backend.values.lock().await;
        assert!(values.contains_key("mqtt.protocol.v1.pending"));
        let root = values
            .get("mqtt.protocol.v1.root")
            .ok_or("missing new publication")?;
        let id = Uuid::parse_str(root["data"]["id"].as_str().ok_or("missing new id")?)?;
        assert_ne!(id, old_id);
        let chunk = values
            .get_mut(&format!("mqtt.protocol.v1.{}.0", id.simple()))
            .ok_or("missing current chunk")?;
        let original = chunk.as_str().ok_or("chunk is not text")?;
        *chunk = Value::String(format!("!{}", &original[1..]));
    }
    let error = journal
        .load(&key(), Some(&owner))
        .await
        .err()
        .ok_or("corrupt checkpoint accepted")?;
    assert_eq!(error.kind(), StdErrorKind::InvalidData);
    {
        let values = backend.values.lock().await;
        assert!(
            values.contains_key(&format!("mqtt.protocol.v1.{}.0", old_id.simple())),
            "failed integrity verification must preserve previous recovery data"
        );
        assert!(values.contains_key("mqtt.protocol.v1.pending"));
    }
    journal.clear(&key()).await?;
    assert!(journal.load(&key(), None).await?.is_none());
    assert_eq!(backend.values.lock().await.len(), 1);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn retired_chunks_obey_key_budget() -> TestResult {
    let original = ByteBudget::try_new(32 * 1024 * 1024)?;
    let backend = Arc::new(Backend::default());
    let journal = ProtocolJournal::new(original.clone(), backend.erased(), 1024 * 1024)?;
    let owner = authority(&original);
    let replacement = snapshot(1);
    journal
        .save(&key(), &snapshot(2 * CHUNK_BYTES), &lanes(), Some(&owner))
        .await?;
    backend.batch_key_limit.store(1, Ordering::Release);
    journal
        .save(&key(), &replacement, &lanes(), Some(&owner))
        .await?;
    let loaded = journal
        .load(&key(), Some(&owner))
        .await?
        .ok_or("missing replacement checkpoint")?;
    assert_state(&loaded, &replacement);
    let values = backend.values.lock().await;
    assert_eq!(values.len(), 1);
    assert!(values.contains_key("mqtt.protocol.v1.root"));
    Ok(())
}

/// An old automatic-ACK checkpoint must not be silently resumed under the
/// new policy, even when its outer journal digest and client scope are valid.
#[tokio::test]
async fn automatic_ack_checkpoint_requires_explicit_retirement(
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let backend = Arc::new(Backend::default());
    let journal = ProtocolJournal::new(original, backend.erased(), 1024 * 1024)?;
    let mut native = snapshot(1);
    native.replay.clear();
    native.incoming_qos2.clear();
    let encoded = STANDARD_NO_PAD.encode(native.encode()?);
    let bytes = serde_json::to_vec(&Encoding {
        version: 1,
        scope: super::scope_digest(&key()),
        owner: None,
        lanes: &[],
        native: &encoded,
    })?;
    journal.journal.publish(&bytes, false).await?;
    let failure = journal
        .load(&key(), None)
        .await
        .err()
        .ok_or("automatic session resumed")?;
    assert!(failure.to_string().contains("acknowledgement mode"));
    assert!(journal.journal.read().await?.is_some());
    Ok(())
}
