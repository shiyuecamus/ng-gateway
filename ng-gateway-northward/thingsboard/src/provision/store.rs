//! App-local, scoped one-shot registration and credential publication.

use super::ProvisionCredentials;
use crate::{
    config::{ConnectionConfig, ProvisionMethod, ThingsBoardPluginConfig},
    mqtt::ScopeDigest,
    payload,
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
    error::{NorthwardError, NorthwardResult},
    northward::extension::ExtensionStore,
};
use serde_json::Value;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::ErrorKind as StdErrorKind,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

pub(crate) const STORAGE_KEY: &str = "provision_credentials";

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Record<T> {
    Uncertain {
        version: u8,
        scope: [u8; 32],
    },
    Complete {
        version: u8,
        scope: [u8; 32],
        credentials: T,
    },
}

/// A confirmed marker must precede native request admission. It is never cleared
/// by cancellation, retry, parse failure, or an unknown completion write.
pub(crate) struct CredentialStore<'a> {
    backend: &'a Arc<dyn ExtensionStore>,
    original: &'a ByteBudget,
    uncertain: &'a AtomicBool,
    method: &'a ProvisionMethod,
    scope: [u8; 32],
    limit: usize,
}

impl<'a> CredentialStore<'a> {
    pub(crate) fn new(
        config: &'a ThingsBoardPluginConfig,
        device_name: &str,
        material: [u8; 32],
        backend: &'a Arc<dyn ExtensionStore>,
        original: &'a ByteBudget,
        uncertain: &'a AtomicBool,
    ) -> NorthwardResult<Self> {
        let ConnectionConfig::Provision {
            provision_device_key,
            provision_device_secret,
            provision_method,
            ..
        } = &config.connection
        else {
            return Err(invalid("scoped credential storage requires provision mode"));
        };
        let mut digest = Sha256::new();
        // Only authentication identity belongs to the cache scope. Retry and
        // resource tunables may change without silently rebinding credentials.
        serde_json::to_writer(
            ScopeDigest(&mut digest),
            &(
                "ng-thingsboard-provision-v1",
                config.host(),
                config.port(),
                config.uses_tls(),
                config
                    .communication
                    .transport
                    .server_name
                    .as_deref()
                    .unwrap_or(config.host()),
                device_name,
                provision_device_key,
                provision_device_secret,
                provision_method,
                material,
            ),
        )
        .map_err(|_| invalid("credential scope encoding failed"))?;
        let limit = config
            .communication
            .max_incoming_packet_bytes
            .checked_add(1024)
            .ok_or_else(memory)?;
        Ok(Self {
            backend,
            original,
            uncertain,
            method: provision_method,
            scope: digest.finalize().into(),
            limit,
        })
    }

    pub(crate) async fn load(&self) -> NorthwardResult<Option<ProvisionCredentials>> {
        let Some(raw) = self.backend.get_raw(STORAGE_KEY).await? else {
            return if self.started() {
                Err(unknown())
            } else {
                Ok(None)
            };
        };
        // Validate the bounded public JSON before moving into its typed form.
        let _encoded = payload::encode(self.original, self.limit, &raw)?;
        let record:Record<ProvisionCredentials>=serde_json::from_value(raw).map_err(|_|invalid("legacy or invalid provision credentials have no proven endpoint/profile/material association; verify and migrate the existing value explicitly before reconnecting"))?;
        let (version, scope) = match &record {
            Record::Uncertain { version, scope } | Record::Complete { version, scope, .. } => {
                (*version, *scope)
            }
        };
        if version != 1 || scope != self.scope {
            return Err(invalid("provision credential scope changed; verify the previous registration and migrate or explicitly reset it before connecting"));
        }
        match record {
            Record::Uncertain { .. } => Err(unknown()),
            Record::Complete { credentials, .. } => {
                credentials.validate_for(self.method)?;
                self.uncertain.store(false, Ordering::Release);
                Ok(Some(credentials))
            }
        }
    }

    /// Any unknown storage outcome quarantines this connector too, including a
    /// canceled marker write not yet visible through the host's read path.
    pub(crate) async fn begin(&self) -> NorthwardResult<()> {
        // Encoding/admission refusal is known to precede every persistence and
        // network effect, so releasing pressure can safely retry this step.
        let pending = self.encode(&Record::<&ProvisionCredentials>::Uncertain {
            version: 1,
            scope: self.scope,
        })?;
        self.uncertain
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| unknown())?;
        pending
            .consume(|raw| self.backend.set_raw(STORAGE_KEY, raw))
            .await
            .map_err(|_| unknown())
    }

    pub(crate) fn started(&self) -> bool {
        self.uncertain.load(Ordering::Acquire)
    }

    pub(crate) async fn complete(&self, credentials: &ProvisionCredentials) -> NorthwardResult<()> {
        if !self.started() {
            return Err(invalid(
                "provision response has no original registration marker",
            ));
        }
        credentials.validate_for(self.method)?;
        self.write(&Record::Complete {
            version: 1,
            scope: self.scope,
            credentials,
        })
        .await
        .map_err(|_| unknown())?;
        self.uncertain.store(false, Ordering::Release);
        Ok(())
    }

    fn encode<T: Serialize>(
        &self,
        record: &Record<T>,
    ) -> NorthwardResult<BackingOwner<Value, ByteLease>> {
        let encoded = payload::encode(self.original, self.limit, record)?;
        let work = self.limit.checked_mul(8).ok_or_else(memory)?;
        let work = self.original.reserve(work).ok_or_else(memory)?;
        let raw = serde_json::from_slice(&encoded)
            .map_err(|_| invalid("credential record encoding failed"))?;
        Ok(BackingOwner::new(raw, work))
    }

    async fn write<T: Serialize>(&self, record: &Record<T>) -> NorthwardResult<()> {
        self.encode(record)?
            .consume(|raw| self.backend.set_raw(STORAGE_KEY, raw))
            .await
    }
}

pub(crate) fn unknown() -> NorthwardError {
    invalid("provision registration or credential publication is uncertain; automatic registration replay is refused; verify the ThingsBoard device and recover scoped credentials or explicitly reset both platform provisioning and this app record")
}
fn invalid(message: &'static str) -> NorthwardError {
    NorthwardError::ConfigurationError {
        message: message.into(),
    }
}
fn memory() -> NorthwardError {
    NorthwardError::MemoryAdmission {
        kind: StdErrorKind::OutOfMemory,
    }
}

#[cfg(test)]
mod tests {
    use super::{CredentialStore, STORAGE_KEY};
    use crate::{
        config::{CommunicationConfig, ConnectionConfig, ProvisionMethod, ThingsBoardPluginConfig},
        identity::tests::MemoryStore,
        provision::ProvisionCredentials,
    };
    use ng_gateway_sdk::{
        admission::ByteBudget, error::NorthwardError, northward::extension::ExtensionStore,
    };

    use serde_json::json;
    use std::{
        error::Error,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
    };
    type TestResult = Result<(), Box<dyn Error + Send + Sync>>;
    fn config() -> ThingsBoardPluginConfig {
        ThingsBoardPluginConfig {
            connection: ConnectionConfig::Provision {
                host: "127.0.0.1".into(),
                port: 1883,
                tls_port: 8883,
                timeout_ms: 1000,
                max_retries: 2,
                retry_delay_ms: 10,
                provision_device_key: "profile-key".into(),
                provision_device_secret: "profile-secret".into(),
                provision_method: ProvisionMethod::AccessToken,
                cert_path: None,
                private_key_path: None,
            },
            communication: CommunicationConfig::default(),
        }
    }
    fn credential() -> ProvisionCredentials {
        ProvisionCredentials::AccessToken {
            token: "confirmed-fixture-token".into(),
        }
    }

    #[tokio::test]
    async fn pending_registration_survives_owner_recreation_without_replay_or_overwrite(
    ) -> TestResult {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let config = config();
        let backend = MemoryStore::shared();
        let uncertain = AtomicBool::new(false);
        let records =
            CredentialStore::new(&config, "fixture", [7; 32], &backend, &original, &uncertain)?;
        assert!(records.load().await?.is_none());
        records.begin().await?;
        let pending = backend
            .get_raw(STORAGE_KEY)
            .await?
            .ok_or("missing pending record")?;
        assert_eq!(pending["state"], "uncertain");
        assert!(matches!(
            records.begin().await,
            Err(NorthwardError::ConfigurationError { .. })
        ));
        assert!(matches!(
            records.load().await,
            Err(NorthwardError::ConfigurationError { .. })
        ));
        let recreated = AtomicBool::new(false);
        let recovered =
            CredentialStore::new(&config, "fixture", [7; 32], &backend, &original, &recreated)?;
        assert!(matches!(
            recovered.load().await,
            Err(NorthwardError::ConfigurationError { .. })
        ));
        assert_eq!(backend.get_raw(STORAGE_KEY).await?, Some(pending));
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[tokio::test]
    async fn marker_before_or_after_commit_failure_quarantines_the_current_owner() -> TestResult {
        for after_commit in [false, true] {
            let original = ByteBudget::try_new(1024 * 1024)?;
            let baseline = original.used_bytes();
            let config = config();
            let concrete = Arc::new(MemoryStore::default());
            let copy = Arc::clone(&concrete);
            let backend: Arc<dyn ExtensionStore> = copy;
            let uncertain = AtomicBool::new(false);
            concrete
                .refuse_write
                .store(!after_commit, Ordering::Release);
            concrete
                .unknown_after_commit
                .store(after_commit, Ordering::Release);
            let records =
                CredentialStore::new(&config, "fixture", [7; 32], &backend, &original, &uncertain)?;
            assert!(matches!(
                records.begin().await,
                Err(NorthwardError::ConfigurationError { .. })
            ));
            assert!(records.started());
            concrete.refuse_write.store(false, Ordering::Release);
            assert!(
                matches!(
                    records.load().await,
                    Err(NorthwardError::ConfigurationError { .. })
                ),
                "even a missing marker cannot override this owner's unknown write"
            );
            assert_eq!(backend.get_raw(STORAGE_KEY).await?.is_some(), after_commit);
            assert_eq!(original.used_bytes(), baseline);
        }
        Ok(())
    }

    #[tokio::test]
    async fn unknown_completed_write_is_recovered_only_by_confirmed_scoped_readback() -> TestResult
    {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let config = config();
        let concrete = Arc::new(MemoryStore::default());
        let copy = Arc::clone(&concrete);
        let backend: Arc<dyn ExtensionStore> = copy;
        let uncertain = AtomicBool::new(false);
        let records =
            CredentialStore::new(&config, "fixture", [7; 32], &backend, &original, &uncertain)?;
        records.begin().await?;
        concrete.unknown_after_commit.store(true, Ordering::Release);
        assert!(matches!(
            records.complete(&credential()).await,
            Err(NorthwardError::ConfigurationError { .. })
        ));
        assert!(records.started());
        let restored = records
            .load()
            .await?
            .ok_or("missing recovered complete record")?;
        assert!(
            matches!(restored,ProvisionCredentials::AccessToken {token} if token=="confirmed-fixture-token")
        );
        assert!(!records.started());
        let fresh = AtomicBool::new(false);
        let records =
            CredentialStore::new(&config, "fixture", [7; 32], &backend, &original, &fresh)?;
        assert!(records.load().await?.is_some());
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[tokio::test]
    async fn complete_cache_refuses_endpoint_profile_identity_and_material_rebinding_but_preserves_tunables(
    ) -> TestResult {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let config = config();
        let backend = MemoryStore::shared();
        let uncertain = AtomicBool::new(false);
        let records =
            CredentialStore::new(&config, "fixture", [7; 32], &backend, &original, &uncertain)?;
        records.begin().await?;
        records.complete(&credential()).await?;
        let confirmed = backend.get_raw(STORAGE_KEY).await?;
        for change in 0..9 {
            let mut changed = config.clone();
            let mut name = "fixture";
            let mut material = [7; 32];
            let ConnectionConfig::Provision {
                host,
                port,
                provision_device_key,
                provision_device_secret,
                provision_method,
                ..
            } = &mut changed.connection
            else {
                return Err("invalid fixture mode".into());
            };
            match change {
                0 => *host = "other.fixture".into(),
                1 => *port = 2883,
                2 => *provision_device_key = "other-key".into(),
                3 => *provision_device_secret = "other-secret".into(),
                4 => *provision_method = ProvisionMethod::MqttBasic,
                5 => name = "other-device",
                6 => material = [8; 32],
                7 => changed.communication.transport.tls = true,
                _ => changed.communication.transport.server_name = Some("other.fixture".into()),
            }
            let flag = AtomicBool::new(false);
            let changed =
                CredentialStore::new(&changed, name, material, &backend, &original, &flag)?;
            assert!(matches!(
                changed.load().await,
                Err(NorthwardError::ConfigurationError { .. })
            ));
            assert_eq!(backend.get_raw(STORAGE_KEY).await?, confirmed);
        }
        let mut tuned = config.clone();
        let ConnectionConfig::Provision {
            timeout_ms,
            max_retries,
            retry_delay_ms,
            ..
        } = &mut tuned.connection
        else {
            return Err("invalid fixture mode".into());
        };
        *timeout_ms = 2000;
        *max_retries = 4;
        *retry_delay_ms = 40;
        tuned.communication.qos = 2;
        tuned.communication.max_payload_bytes *= 2;
        tuned.communication.transport.max_resolved_addresses = 8;
        let records =
            CredentialStore::new(&tuned, "fixture", [7; 32], &backend, &original, &uncertain)?;
        assert!(records.load().await?.is_some());
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[tokio::test]
    async fn legacy_malformed_and_wrong_version_records_fail_closed_without_modification(
    ) -> TestResult {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let config = config();
        let backend = MemoryStore::shared();
        let uncertain = AtomicBool::new(false);
        for raw in [
            json!({"type":"access_token","token":"legacy"}),
            json!({"state":"complete","version":2,"scope":vec![7;32],"credentials":{"type":"access_token","token":"wrong-version"}}),
            json!({"state":"uncertain","version":1,"scope":vec![7;32],"unexpected":"field"}),
        ] {
            backend.set_raw(STORAGE_KEY, raw.clone()).await?;
            let records =
                CredentialStore::new(&config, "fixture", [7; 32], &backend, &original, &uncertain)?;
            assert!(matches!(
                records.load().await,
                Err(NorthwardError::ConfigurationError { .. })
            ));
            assert_eq!(backend.get_raw(STORAGE_KEY).await?, Some(raw));
        }
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[tokio::test]
    async fn quota_and_wrong_response_method_cannot_publish_completed_credentials() -> TestResult {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let config = config();
        let backend = MemoryStore::shared();
        let uncertain = AtomicBool::new(false);
        let pressure = original
            .reserve(original.limit() - baseline - 128)
            .ok_or("pressure admission failed")?;
        let records =
            CredentialStore::new(&config, "fixture", [7; 32], &backend, &original, &uncertain)?;
        assert!(matches!(
            records.begin().await,
            Err(NorthwardError::MemoryAdmission { .. })
        ));
        assert!(backend.get_raw(STORAGE_KEY).await?.is_none());
        assert!(!records.started());
        drop(pressure);
        assert_eq!(original.used_bytes(), baseline);
        records.begin().await?;
        let wrong = ProvisionCredentials::MqttBasic {
            client_id: "id".into(),
            username: String::new(),
            password: String::new(),
        };
        assert!(matches!(
            records.complete(&wrong).await,
            Err(NorthwardError::ConfigurationError { .. })
        ));
        assert_eq!(
            backend
                .get_raw(STORAGE_KEY)
                .await?
                .ok_or("missing marker")?["state"],
            "uncertain"
        );
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
}
