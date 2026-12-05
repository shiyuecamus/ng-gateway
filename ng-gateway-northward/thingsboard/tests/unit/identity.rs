use super::{ClientIdentities, STORAGE_KEY};
use crate::{
    config::{ConnectionConfig, ProvisionMethod},
    provision::ProvisionCredentials,
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    error::{NorthwardError, NorthwardResult},
    northward::extension::ExtensionStore,
};

use serde_json::Value;
use std::{
    collections::HashMap,
    error::Error,
    io::ErrorKind as StdErrorKind,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};
use tokio::sync::Mutex;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

/// Isolated protocol fixture only: this executes no host actor, SQL or lifecycle workflow.
#[derive(Default)]
pub(crate) struct MemoryStore {
    values: Mutex<HashMap<String, Value>>,
    reads: AtomicUsize,
    writes: AtomicUsize,
    pub(crate) refuse_write: AtomicBool,
    pub(crate) unknown_after_commit: AtomicBool,
    pub(crate) stall_next_ms: AtomicU64,
}

impl MemoryStore {
    pub(crate) fn stall_next_write(&self, millis: u64) {
        self.stall_next_ms.store(millis, Ordering::Release);
    }

    pub(crate) fn shared() -> Arc<dyn ExtensionStore> {
        Arc::new(Self::default())
    }
}

#[async_trait::async_trait]
impl ExtensionStore for MemoryStore {
    async fn delete(&self, key: &str) -> NorthwardResult<bool> {
        Ok(self.values.lock().await.remove(key).is_some())
    }
    async fn delete_many(&self, keys: &[&str]) -> NorthwardResult<u64> {
        let mut values = self.values.lock().await;
        Ok(keys.iter().filter_map(|key| values.remove(*key)).count() as u64)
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
    async fn get_raw(&self, key: &str) -> NorthwardResult<Option<Value>> {
        self.reads.fetch_add(1, Ordering::AcqRel);
        Ok(self.values.lock().await.get(key).cloned())
    }
    async fn set_raw(&self, key: &str, value: Value) -> NorthwardResult<()> {
        self.writes.fetch_add(1, Ordering::AcqRel);
        if self.refuse_write.load(Ordering::Acquire) {
            return Err(NorthwardError::QueueFull);
        }
        self.values.lock().await.insert(key.to_owned(), value);
        // Controlled non-yielding completion fault, never a production storage path.
        let stall = self.stall_next_ms.swap(0, Ordering::AcqRel);
        if stall > 0 {
            thread::sleep(Duration::from_millis(stall));
        }
        if self.unknown_after_commit.swap(false, Ordering::AcqRel) {
            return Err(NorthwardError::Timeout {
                operation: "fixture committed write".into(),
                timeout_ms: 1,
            });
        }
        Ok(())
    }
}

fn direct(id: Option<String>) -> ConnectionConfig {
    ConnectionConfig::None {
        host: "127.0.0.1".into(),
        port: 1883,
        client_id: id,
    }
}

#[tokio::test]
async fn configured_and_provision_identities_preserve_exact_bytes_and_refuse_invalid_values(
) -> TestResult {
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let concrete = Arc::new(MemoryStore::default());
    let copy = Arc::clone(&concrete);
    let store: Arc<dyn ExtensionStore> = copy;
    let exact = "原始-id-with-more-than-23-characters";
    let configs = [
        direct(Some(exact.into())),
        ConnectionConfig::Token {
            host: "localhost".into(),
            port: 1883,
            client_id: Some(exact.into()),
            access_token: "fixture".into(),
        },
        ConnectionConfig::UsernamePassword {
            host: "localhost".into(),
            port: 1883,
            client_id: Some(exact.into()),
            username: "fixture".into(),
            password: "fixture".into(),
        },
        ConnectionConfig::X509Certificate {
            host: "localhost".into(),
            tls_port: 8883,
            client_id: Some(exact.into()),
            cert_path: "unused".into(),
            private_key_path: "unused".into(),
        },
    ];
    for config in configs {
        let identity = ClientIdentities::default()
            .resolve(&original, &config, &ProvisionCredentials::None, &store)
            .await?;
        assert_eq!(identity.as_ref(), exact);
        assert!(identity.value.is_admitted_by(&original));
        drop(identity);
        assert_eq!(original.used_bytes(), baseline);
    }
    let provision = ConnectionConfig::Provision {
        host: "localhost".into(),
        port: 1883,
        tls_port: 8883,
        timeout_ms: 1000,
        max_retries: 1,
        retry_delay_ms: 1,
        provision_device_key: "fixture".into(),
        provision_device_secret: "fixture".into(),
        provision_method: ProvisionMethod::MqttBasic,
        cert_path: None,
        private_key_path: None,
    };
    let credentials = ProvisionCredentials::MqttBasic {
        client_id: exact.into(),
        username: "fixture".into(),
        password: "fixture".into(),
    };
    let identity = ClientIdentities::default()
        .resolve(&original, &provision, &credentials, &store)
        .await?;
    assert_eq!(identity.as_ref(), exact);
    drop(identity);
    for invalid in [String::new(), "bad\0id".into(), "x".repeat(65536)] {
        assert!(matches!(
            ClientIdentities::default()
                .resolve(&original, &direct(Some(invalid)), &credentials, &store)
                .await,
            Err(NorthwardError::ConfigurationError { .. })
        ));
        assert_eq!(original.used_bytes(), baseline);
    }
    assert_eq!(concrete.reads.load(Ordering::Acquire), 0);
    assert_eq!(concrete.writes.load(Ordering::Acquire), 0);
    Ok(())
}

#[tokio::test]
async fn default_identity_survives_attempt_and_resolver_recreation_and_native_ownership_is_exclusive(
) -> TestResult {
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let concrete = Arc::new(MemoryStore::default());
    let copy = Arc::clone(&concrete);
    let store: Arc<dyn ExtensionStore> = copy;
    let manager = ClientIdentities::default();
    let config = direct(None);
    let identity = manager
        .resolve(&original, &config, &ProvisionCredentials::None, &store)
        .await?;
    let expected = identity.as_ref().to_owned();
    assert_eq!(expected.len(), 22);
    assert!(expected.bytes().all(|byte| byte.is_ascii_alphanumeric()));
    assert!(matches!(
        manager
            .resolve(&original, &config, &ProvisionCredentials::None, &store)
            .await,
        Err(NorthwardError::QueueFull)
    ));
    let held = original.used_bytes();
    drop(identity);
    assert_eq!(
        original.used_bytes(),
        held,
        "cached source and single native-use capacity stay owned"
    );
    let other = ByteBudget::try_new(original.limit())?;
    assert!(matches!(
        manager
            .resolve(&other, &config, &ProvisionCredentials::None, &store)
            .await,
        Err(NorthwardError::MemoryAdmission {
            kind: StdErrorKind::InvalidInput
        })
    ));
    let identity = manager
        .resolve(&original, &config, &ProvisionCredentials::None, &store)
        .await?;
    assert_eq!(identity.as_ref(), expected);
    assert_eq!(concrete.reads.load(Ordering::Acquire), 1);
    assert_eq!(concrete.writes.load(Ordering::Acquire), 1);
    drop(manager);
    assert_eq!(
        original.used_bytes(),
        held,
        "native owner outlives the resolver"
    );
    drop(identity);
    assert_eq!(original.used_bytes(), baseline);
    let identity = ClientIdentities::default()
        .resolve(&original, &config, &ProvisionCredentials::None, &store)
        .await?;
    assert_eq!(identity.as_ref(), expected);
    assert_eq!(concrete.writes.load(Ordering::Acquire), 1);
    drop(identity);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn unknown_committed_identity_write_is_read_back_without_a_second_write_or_new_id(
) -> TestResult {
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let concrete = Arc::new(MemoryStore::default());
    concrete.unknown_after_commit.store(true, Ordering::Release);
    let copy = Arc::clone(&concrete);
    let store: Arc<dyn ExtensionStore> = copy;
    let manager = ClientIdentities::default();
    let config = direct(None);
    assert!(matches!(
        manager
            .resolve(&original, &config, &ProvisionCredentials::None, &store)
            .await,
        Err(NorthwardError::Timeout { .. })
    ));
    assert_eq!(original.used_bytes(), baseline);
    let committed = concrete
        .values
        .lock()
        .await
        .get(STORAGE_KEY)
        .cloned()
        .ok_or("missing committed identity")?;
    let identity = manager
        .resolve(&original, &config, &ProvisionCredentials::None, &store)
        .await?;
    assert_eq!(Some(identity.as_ref()), committed.as_str());
    assert_eq!(concrete.reads.load(Ordering::Acquire), 2);
    assert_eq!(concrete.writes.load(Ordering::Acquire), 1);
    drop(identity);
    drop(manager);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn quota_storage_refusal_and_malformed_stored_identity_fail_without_leaking_a_native_permit(
) -> TestResult {
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let concrete = Arc::new(MemoryStore::default());
    let copy = Arc::clone(&concrete);
    let store: Arc<dyn ExtensionStore> = copy;
    let manager = ClientIdentities::default();
    let config = direct(None);
    let pressure = original
        .reserve(original.limit() - baseline)
        .ok_or("fixture pressure admission")?;
    assert!(matches!(
        manager
            .resolve(&original, &config, &ProvisionCredentials::None, &store)
            .await,
        Err(NorthwardError::MemoryAdmission { .. })
    ));
    assert_eq!(concrete.reads.load(Ordering::Acquire), 0);
    drop(pressure);
    assert_eq!(original.used_bytes(), baseline);
    concrete.refuse_write.store(true, Ordering::Release);
    assert!(matches!(
        manager
            .resolve(&original, &config, &ProvisionCredentials::None, &store)
            .await,
        Err(NorthwardError::QueueFull)
    ));
    assert_eq!(original.used_bytes(), baseline);
    assert!(concrete.values.lock().await.is_empty());
    concrete.refuse_write.store(false, Ordering::Release);
    concrete
        .values
        .lock()
        .await
        .insert(STORAGE_KEY.into(), Value::Bool(false));
    assert!(matches!(
        manager
            .resolve(&original, &config, &ProvisionCredentials::None, &store)
            .await,
        Err(NorthwardError::ConfigurationError { .. })
    ));
    assert_eq!(original.used_bytes(), baseline);
    concrete
        .values
        .lock()
        .await
        .insert(STORAGE_KEY.into(), Value::String("confirmed-id".into()));
    let identity = manager
        .resolve(&original, &config, &ProvisionCredentials::None, &store)
        .await?;
    assert_eq!(identity.as_ref(), "confirmed-id");
    drop(identity);
    drop(manager);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
