//! Bounded immutable generations with one atomic app-store publication point.

use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
};
use ng_gateway_sdk::{error::NorthwardError, northward::extension::ExtensionStore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{io, sync::Arc};
use tokio::sync::Mutex;
use uuid::Uuid;

/// Format constants keep each ordinary backend request well below its existing 256 KiB default.
pub(super) const CHUNK_BYTES: usize = 32 * 1024;
const ROOT: &str = "mqtt.protocol.v1.root";
const PENDING: &str = "mqtt.protocol.v1.pending";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Version {
    id: Uuid,
    bytes: usize,
    parts: usize,
    digest: [u8; 32],
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Published {
    version: u8,
    data: Option<Version>,
    inline: Option<String>,
    empty_scope: Option<[u8; 32]>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    version: u8,
    next: Option<Version>,
    previous: Option<Version>,
}

/// Exactly one protocol owner must use this app slot; no keys scan or unbounded orphan list.
pub(super) struct Journal {
    backend: Arc<dyn ExtensionStore>,
    original: ByteBudget,
    limit: usize,
    serial: Mutex<()>,
}

impl Journal {
    pub(super) fn new(
        backend: Arc<dyn ExtensionStore>,
        original: ByteBudget,
        limit: usize,
    ) -> io::Result<Self> {
        if limit == 0 {
            return Err(invalid("zero MQTT checkpoint limit"));
        }
        Ok(Self {
            backend,
            original,
            limit,
            serial: Mutex::new(()),
        })
    }

    /// Caller retains original work capacity for the returned complete ASCII envelope.
    pub(super) async fn read(&self) -> io::Result<Option<BackingOwner<Vec<u8>, ByteLease>>> {
        let mut credit = self.work(4 * CHUNK_BYTES)?;
        let _serial = self.serial.lock().await;
        let published = self.recover(true).await?;
        let Some(version) = &published.data else {
            return Ok(None);
        };
        if !credit.grow(version.bytes.checked_mul(16).ok_or_else(admission)?) {
            return Err(admission());
        }
        let bytes = self.read_version(&published).await?;
        Ok(Some(BackingOwner::new(bytes, credit)))
    }

    async fn read_version(&self, published: &Published) -> io::Result<Vec<u8>> {
        let Some(version) = &published.data else {
            return Ok(Vec::new());
        };
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(version.bytes)
            .map_err(|_| admission())?;
        if let Some(inline) = &published.inline {
            bytes.extend_from_slice(inline.as_bytes());
        } else {
            for index in 0..version.parts {
                let value = self
                    .backend
                    .get_raw(&chunk_key(version.id, index))
                    .await
                    .map_err(backend)?;
                let Some(Value::String(chunk)) = value else {
                    return Err(invalid("missing MQTT checkpoint chunk"));
                };
                let expected = (version.bytes - bytes.len()).min(CHUNK_BYTES);
                if chunk.len() != expected || !chunk.is_ascii() {
                    return Err(invalid("invalid MQTT checkpoint chunk length"));
                }
                bytes.extend_from_slice(chunk.as_bytes());
            }
        }
        if bytes.len() != version.bytes
            || <[u8; 32]>::from(Sha256::digest(&bytes)) != version.digest
        {
            return Err(invalid("MQTT checkpoint integrity mismatch"));
        }
        Ok(bytes)
    }

    fn work(&self, bytes: usize) -> io::Result<ByteLease> {
        self.original.reserve(bytes).ok_or_else(admission)
    }

    /// Publish only after all immutable chunks confirm; unknown writes leave a recoverable marker.
    pub(super) async fn publish(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() || bytes.len() > self.limit || !bytes.is_ascii() {
            return Err(invalid("MQTT checkpoint body exceeds its bound"));
        }
        let _work = self.work(4 * CHUNK_BYTES)?;
        let _serial = self.serial.lock().await;
        let previous = self.recover(true).await?;
        let version = Version {
            id: Uuid::new_v4(),
            bytes: bytes.len(),
            parts: bytes.len().div_ceil(CHUNK_BYTES),
            digest: Sha256::digest(bytes).into(),
        };
        let inline = if bytes.len() <= CHUNK_BYTES {
            let mut inline = String::new();
            inline
                .try_reserve_exact(bytes.len())
                .map_err(|_| admission())?;
            inline
                .push_str(std::str::from_utf8(bytes).map_err(|_| invalid("non-ASCII checkpoint"))?);
            Some(inline)
        } else {
            None
        };
        let old_chunks = previous.data.filter(|_| previous.inline.is_none());
        let next_chunks = if inline.is_none() {
            Some(version.clone())
        } else {
            None
        };
        let needs_marker = old_chunks.is_some() || next_chunks.is_some();
        if needs_marker {
            self.set(
                PENDING,
                &Pending {
                    version: 2,
                    next: next_chunks.clone(),
                    previous: old_chunks.clone(),
                },
            )
            .await?;
        }
        if next_chunks.is_some() {
            for (index, chunk) in bytes.chunks(CHUNK_BYTES).enumerate() {
                let chunk = std::str::from_utf8(chunk)
                    .map_err(|_| invalid("non-ASCII checkpoint chunk"))?;
                let mut owned = String::new();
                owned
                    .try_reserve_exact(chunk.len())
                    .map_err(|_| admission())?;
                owned.push_str(chunk);
                self.backend
                    .set_raw(&chunk_key(version.id, index), Value::String(owned))
                    .await
                    .map_err(backend)?;
            }
        }
        self.set(
            ROOT,
            &Published {
                version: 2,
                data: Some(version),
                inline,
                empty_scope: None,
            },
        )
        .await?;
        if let Some(previous) = old_chunks {
            self.remove(&previous).await?;
        }
        if needs_marker {
            self.backend.delete(PENDING).await.map_err(backend)?;
        }
        Ok(())
    }

    /// A confirmed tombstone is the clear boundary, before any destructive chunk cleanup.
    pub(super) async fn clear(&self, scope: [u8; 32]) -> io::Result<()> {
        let _work = self.work(4 * CHUNK_BYTES)?;
        let _serial = self.serial.lock().await;
        let previous = self.recover(false).await?;
        let old_chunks = previous.data.filter(|_| previous.inline.is_none());
        if old_chunks.is_some() {
            self.set(
                PENDING,
                &Pending {
                    version: 2,
                    next: None,
                    previous: old_chunks.clone(),
                },
            )
            .await?;
        }
        self.set(
            ROOT,
            &Published {
                version: 2,
                data: None,
                inline: None,
                empty_scope: Some(scope),
            },
        )
        .await?;
        if let Some(previous) = old_chunks {
            self.remove(&previous).await?;
            self.backend.delete(PENDING).await.map_err(backend)?;
        }
        Ok(())
    }

    /// A scoped empty witness distinguishes a confirmed reset from a lost checkpoint.
    pub(super) async fn empty_for(&self, scope: [u8; 32]) -> io::Result<bool> {
        let _work = self.work(4 * CHUNK_BYTES)?;
        let _serial = self.serial.lock().await;
        let published = self.recover(true).await?;
        Ok(published.data.is_none() && published.empty_scope == Some(scope))
    }

    /// Resolve the authoritative publication first; delete only generations it does not name.
    async fn recover(&self, verify_published: bool) -> io::Result<Published> {
        let published = match self.backend.get_raw(ROOT).await.map_err(backend)? {
            Some(value) => serde_json::from_value::<Published>(value)
                .map_err(|_| invalid("invalid MQTT publication record"))?,
            None => Published {
                version: 2,
                data: None,
                inline: None,
                empty_scope: None,
            },
        };
        if published.version != 2 {
            return Err(invalid("unsupported MQTT publication version"));
        }
        if let Some(data) = &published.data {
            self.validate(data)?;
        }
        if published.data.is_some() && published.empty_scope.is_some() {
            return Err(invalid("mixed MQTT publication and empty witness"));
        }
        if published.inline.as_ref().is_some_and(|value| {
            !value.is_ascii()
                || value.len() > CHUNK_BYTES
                || published
                    .data
                    .as_ref()
                    .is_none_or(|data| data.bytes != value.len())
        }) {
            return Err(invalid("invalid inline MQTT checkpoint"));
        }
        if let Some(value) = self.backend.get_raw(PENDING).await.map_err(backend)? {
            let pending: Pending = serde_json::from_value(value)
                .map_err(|_| invalid("invalid MQTT pending publication"))?;
            if pending.version != 2 {
                return Err(invalid("unsupported MQTT pending version"));
            }
            if verify_published {
                if let Some(current) = &published.data {
                    let _work = self.work(current.bytes.checked_mul(2).ok_or_else(admission)?)?;
                    self.read_version(&published).await?;
                }
            }
            for candidate in [pending.next, pending.previous].into_iter().flatten() {
                self.validate(&candidate)?;
                if published
                    .data
                    .as_ref()
                    .is_none_or(|current| current.id != candidate.id)
                {
                    self.remove(&candidate).await?;
                }
            }
            self.backend.delete(PENDING).await.map_err(backend)?;
        }
        Ok(published)
    }

    fn validate(&self, version: &Version) -> io::Result<()> {
        if version.bytes == 0
            || version.bytes > self.limit
            || version.parts != version.bytes.div_ceil(CHUNK_BYTES)
        {
            return Err(invalid("invalid bounded MQTT generation"));
        }
        Ok(())
    }

    async fn remove(&self, version: &Version) -> io::Result<()> {
        for index in 0..version.parts {
            self.backend
                .delete(&chunk_key(version.id, index))
                .await
                .map_err(backend)?;
        }
        Ok(())
    }

    async fn set<T: Serialize>(&self, key: &str, value: &T) -> io::Result<()> {
        let value =
            serde_json::to_value(value).map_err(|_| invalid("invalid MQTT journal metadata"))?;
        self.backend.set_raw(key, value).await.map_err(backend)
    }
}

fn chunk_key(id: Uuid, index: usize) -> String {
    format!("mqtt.protocol.v1.{}.{}", id.simple(), index)
}

#[derive(Debug)]
struct BackendFailure(NorthwardError);

impl std::fmt::Display for BackendFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("MQTT checkpoint storage did not confirm completion")
    }
}

impl std::error::Error for BackendFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

fn backend(error: NorthwardError) -> io::Error {
    let kind = match &error {
        NorthwardError::MemoryAdmission { kind } => *kind,
        NorthwardError::QueueFull => io::ErrorKind::WouldBlock,
        NorthwardError::Timeout { .. } => io::ErrorKind::TimedOut,
        NorthwardError::NotConnected => io::ErrorKind::NotConnected,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, BackendFailure(error))
}

pub(super) fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}
pub(super) fn admission() -> io::Error {
    io::ErrorKind::OutOfMemory.into()
}
