//! One confirmed client identity and one active native owner per connector.

use super::{
    config::ConnectionConfig,
    protocol_store::live::{checkpoint_error, LiveStore},
    provision::ProvisionCredentials,
    tls_transport::Preparation,
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    allocation::{BackingOwner, Shared},
    error::{NorthwardError, NorthwardResult},
    northward::extension::ExtensionStore,
};

use serde_json::Value;
use std::{io::ErrorKind as StdErrorKind, str as std_str, sync::Arc};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

const STORAGE_KEY: &str = "mqtt_client_id";
const MAX_ID_BYTES: usize = u16::MAX as usize;

/// Source storage plus work capacity for options, CONNECT and native session-key copies.
struct ClientIdentity {
    value: String,
    _credit: ByteLease,
}

impl ClientIdentity {
    fn new(original: &ByteBudget, value: &str) -> NorthwardResult<Shared<Self>> {
        if value.is_empty() || value.len() > MAX_ID_BYTES || value.contains('\0') {
            return Err(NorthwardError::ConfigurationError {
                message: "MQTT client ID must contain 1..65535 UTF-8 bytes without NUL".into(),
            });
        }
        let mut credit = ByteLease::new(original.clone());
        if !credit.grow(8 * value.len()) {
            return Err(memory_error(StdErrorKind::OutOfMemory));
        }
        let mut owned = String::new();
        owned
            .try_reserve_exact(value.len())
            .map_err(|_| memory_error(StdErrorKind::OutOfMemory))?;
        owned.push_str(value);
        Shared::try_new(original, || Self {
            value: owned,
            _credit: credit,
        })
        .map_err(|error| memory_error(error.kind()))
    }

    fn generated(original: &ByteBudget) -> NorthwardResult<Shared<Self>> {
        // Representation only: uuid supplies the random identity. Twenty-two
        // base62 digits retain all 128 bits within the native interoperability bound.
        const DIGITS: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
        let mut value = Uuid::new_v4().as_u128();
        let mut encoded = [b'0'; 22];
        for digit in encoded.iter_mut().rev() {
            *digit = DIGITS[(value % 62) as usize];
            value /= 62;
        }
        let value = std_str::from_utf8(&encoded).map_err(|_| NorthwardError::RuntimeError {
            reason: "invalid generated MQTT identity encoding".into(),
        })?;
        Self::new(original, value)
    }
}

/// Cached identity data is shared; its native-use permit is exclusive and never cloned.
pub(crate) struct ActiveIdentity {
    value: Shared<ClientIdentity>,
    pub(crate) protocol: Arc<LiveStore>,
    pub(crate) preparation: Arc<Preparation>,
    _active: OwnedSemaphorePermit,
}

impl AsRef<str> for ActiveIdentity {
    fn as_ref(&self) -> &str {
        &self.value.value
    }
}

/// Serialize identity resolution and prohibit overlapping native session roots.
pub(crate) struct ClientIdentities {
    cached: Mutex<Option<Shared<ClientIdentity>>>,
    protocol: Mutex<Option<Arc<LiveStore>>>,
    preparation: Mutex<Option<Arc<Preparation>>>,
    active: Arc<Semaphore>,
}

impl Default for ClientIdentities {
    fn default() -> Self {
        Self {
            cached: Mutex::new(None),
            protocol: Mutex::new(None),
            preparation: Mutex::new(None),
            active: Arc::new(Semaphore::new(1)),
        }
    }
}

impl ClientIdentities {
    pub(crate) async fn transport_owner(
        &self,
        original: &ByteBudget,
    ) -> NorthwardResult<Arc<Preparation>> {
        let mut slot = self.preparation.lock().await;
        match slot.as_ref() {
            Some(preparation) => {
                if !preparation.is_admitted_by(original) {
                    return Err(memory_error(StdErrorKind::InvalidInput));
                }
                Ok(Arc::clone(preparation))
            }
            None => {
                let preparation =
                    Arc::new(Preparation::new(original.clone()).map_err(checkpoint_error)?);
                *slot = Some(Arc::clone(&preparation));
                Ok(preparation)
            }
        }
    }

    pub(crate) async fn shutdown(&self) -> NorthwardResult<()> {
        let preparation = self.preparation.lock().await.clone();
        if let Some(preparation) = preparation {
            preparation.shutdown().await.map_err(checkpoint_error)?;
        }
        Ok(())
    }

    /// Resolve the app's authoritative identity before creating native options.
    /// An unknown write aborts this attempt; the next attempt reads before generating.
    pub(crate) async fn resolve(
        &self,
        original: &ByteBudget,
        config: &ConnectionConfig,
        credentials: &ProvisionCredentials,
        store: &Arc<dyn ExtensionStore>,
    ) -> NorthwardResult<ActiveIdentity> {
        let active = Arc::clone(&self.active)
            .try_acquire_owned()
            .map_err(|_| NorthwardError::QueueFull)?;
        let configured = match config {
            ConnectionConfig::None { client_id, .. }
            | ConnectionConfig::UsernamePassword { client_id, .. }
            | ConnectionConfig::Token { client_id, .. }
            | ConnectionConfig::X509Certificate { client_id, .. } => client_id.as_deref(),
            ConnectionConfig::Provision { .. } => match credentials {
                ProvisionCredentials::MqttBasic { client_id, .. } if !client_id.is_empty() => {
                    Some(client_id.as_str())
                }
                _ => None,
            },
        };
        let value = if let Some(value) = configured {
            ClientIdentity::new(original, value)?
        } else {
            let mut cached = self.cached.lock().await;
            if let Some(value) = cached.as_ref() {
                if !value.is_admitted_by(original) {
                    return Err(memory_error(StdErrorKind::InvalidInput));
                }
                value.clone()
            } else {
                // Bounded identity read/copy/JSON-escaping work, including old/new
                // representations. The host owns and bounds its actual DB work.
                let mut work = ByteLease::new(original.clone());
                if !work.grow(12 * (MAX_ID_BYTES + 1)) {
                    return Err(memory_error(StdErrorKind::OutOfMemory));
                }
                let raw = BackingOwner::new(store.get_raw(STORAGE_KEY).await?, work);
                let value = match raw.as_ref() {
                    Some(Value::String(value)) => ClientIdentity::new(original, value)?,
                    Some(_) => {
                        return Err(NorthwardError::ConfigurationError {
                            message: "stored MQTT client ID must be a nonempty string".into(),
                        });
                    }
                    None => {
                        let value = ClientIdentity::generated(original)?;
                        store
                            .set_raw(STORAGE_KEY, Value::String(value.value.clone()))
                            .await?;
                        value
                    }
                };
                *cached = Some(value.clone());
                value
            }
        };
        let mut protocol = self.protocol.lock().await;
        let protocol = match protocol.as_ref() {
            Some(protocol) => {
                if !protocol.is_admitted_by(original) {
                    return Err(memory_error(StdErrorKind::InvalidInput));
                }
                Arc::clone(protocol)
            }
            None => {
                let created = Arc::new(
                    LiveStore::new(original.clone(), Arc::clone(store))
                        .map_err(checkpoint_error)?,
                );
                *protocol = Some(Arc::clone(&created));
                created
            }
        };
        let preparation = self.transport_owner(original).await?;
        preparation.drain().await.map_err(checkpoint_error)?;
        protocol.begin().map_err(checkpoint_error)?;
        Ok(ActiveIdentity {
            value,
            protocol,
            preparation,
            _active: active,
        })
    }
}

fn memory_error(kind: StdErrorKind) -> NorthwardError {
    NorthwardError::MemoryAdmission { kind }
}

#[cfg(test)]
#[path = "../../tests/unit/identity.rs"]
pub(crate) mod tests;
