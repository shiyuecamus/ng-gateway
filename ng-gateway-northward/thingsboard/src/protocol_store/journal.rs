//! Bounded immutable generations with one atomic app-store publication point.

use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
    error::NorthwardError,
    northward::extension::ExtensionStore,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    error::Error as StdError,
    fmt::{Display, Formatter, Result as FmtResult},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem, str as std_str,
    sync::Arc,
};
use tokio::sync::Mutex;
use uuid::Uuid;

/// Format constants keep each ordinary backend request well below its existing 256 KiB default.
pub(super) const CHUNK_BYTES: usize = 32 * 1024;
/// Bound obsolete-key storage and the per-request cleanup list.
const CHUNK_DELETE_BATCH: usize = 16;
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

/// The exact generation owned after confirmed publication and pending-marker retirement.
enum ConfirmedHead {
    Unverified,
    Empty,
    Published {
        version: Version,
        chunked: bool,
        awaiting_replay_marker: bool,
    },
}

/// Exactly one protocol owner must use this app slot; no keys scan or unbounded orphan list.
pub(super) struct Journal {
    backend: Arc<dyn ExtensionStore>,
    original: ByteBudget,
    limit: usize,
    serial: Mutex<ConfirmedHead>,
}

impl Journal {
    pub(super) fn new(
        backend: Arc<dyn ExtensionStore>,
        original: ByteBudget,
        limit: usize,
    ) -> StdResult<Self> {
        if limit == 0 {
            return Err(invalid("zero MQTT checkpoint limit"));
        }
        Ok(Self {
            backend,
            original,
            limit,
            serial: Mutex::new(ConfirmedHead::Unverified),
        })
    }

    /// Caller retains original work capacity for the returned complete ASCII envelope.
    pub(super) async fn read(&self) -> StdResult<Option<BackingOwner<Vec<u8>, ByteLease>>> {
        let mut credit = self.work(4 * CHUNK_BYTES)?;
        let mut head = self.serial.lock().await;
        *head = ConfirmedHead::Unverified;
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

    async fn read_version(&self, published: &Published) -> StdResult<Vec<u8>> {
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
                    .map_err(backend("read generation chunk"))?;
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

    fn work(&self, bytes: usize) -> StdResult<ByteLease> {
        self.original.reserve(bytes).ok_or_else(admission)
    }

    /// Publish only after all immutable chunks confirm; unknown writes leave a recoverable marker.
    pub(super) async fn publish(&self, bytes: &[u8], marked_for_replay: bool) -> StdResult<()> {
        if bytes.is_empty() || bytes.len() > self.limit || !bytes.is_ascii() {
            return Err(invalid("MQTT checkpoint body exceeds its bound"));
        }
        let _work = self.work(4 * CHUNK_BYTES)?;
        let mut head = self.serial.lock().await;
        let digest = Sha256::digest(bytes).into();
        // The native flush updates the DUP marker after the same generation was already
        // committed for recovery. Only that one transition can reuse the confirmed write.
        if !marked_for_replay {
            if let ConfirmedHead::Published {
                version,
                awaiting_replay_marker,
                ..
            } = &mut *head
            {
                if *awaiting_replay_marker
                    && version.bytes == bytes.len()
                    && version.digest == digest
                {
                    *awaiting_replay_marker = false;
                    return Ok(());
                }
            }
        }
        // Invalidate before any await that can fail or be cancelled. The next operation
        // must read the authoritative root and resolve any pending mutation in that case.
        let old_chunks = match mem::replace(&mut *head, ConfirmedHead::Unverified) {
            ConfirmedHead::Unverified => {
                let previous = self.recover(true).await?;
                previous.data.filter(|_| previous.inline.is_none())
            }
            ConfirmedHead::Published {
                version,
                chunked: true,
                ..
            } => Some(version),
            ConfirmedHead::Empty | ConfirmedHead::Published { chunked: false, .. } => None,
        };
        let version = Version {
            id: Uuid::new_v4(),
            bytes: bytes.len(),
            parts: bytes.len().div_ceil(CHUNK_BYTES),
            digest,
        };
        let inline = if bytes.len() <= CHUNK_BYTES {
            let mut inline = String::new();
            inline
                .try_reserve_exact(bytes.len())
                .map_err(|_| admission())?;
            inline
                .push_str(std_str::from_utf8(bytes).map_err(|_| invalid("non-ASCII checkpoint"))?);
            Some(inline)
        } else {
            None
        };
        let chunked = inline.is_none();
        let next_chunks = chunked.then(|| version.clone());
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
                let chunk =
                    std_str::from_utf8(chunk).map_err(|_| invalid("non-ASCII checkpoint chunk"))?;
                let mut owned = String::new();
                owned
                    .try_reserve_exact(chunk.len())
                    .map_err(|_| admission())?;
                owned.push_str(chunk);
                self.backend
                    .set_raw(&chunk_key(version.id, index), Value::String(owned))
                    .await
                    .map_err(backend("write generation chunk"))?;
            }
        }
        self.set(
            ROOT,
            &Published {
                version: 2,
                data: Some(version.clone()),
                inline,
                empty_scope: None,
            },
        )
        .await?;
        if let Some(previous) = old_chunks {
            self.remove(&previous).await?;
        }
        if needs_marker {
            self.backend
                .delete(PENDING)
                .await
                .map_err(backend("retire pending marker"))?;
        }
        // No future owner can use this coordinate until durable publication and cleanup
        // have both returned successfully.
        *head = ConfirmedHead::Published {
            version,
            chunked,
            awaiting_replay_marker: marked_for_replay,
        };
        Ok(())
    }

    /// A confirmed tombstone is the clear boundary, before any destructive chunk cleanup.
    pub(super) async fn clear(&self, scope: [u8; 32]) -> StdResult<()> {
        let _work = self.work(4 * CHUNK_BYTES)?;
        let mut head = self.serial.lock().await;
        *head = ConfirmedHead::Unverified;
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
            self.backend
                .delete(PENDING)
                .await
                .map_err(backend("retire pending marker"))?;
        }
        *head = ConfirmedHead::Empty;
        Ok(())
    }

    /// A scoped empty witness distinguishes a confirmed reset from a lost checkpoint.
    pub(super) async fn empty_for(&self, scope: [u8; 32]) -> StdResult<bool> {
        let _work = self.work(4 * CHUNK_BYTES)?;
        let mut head = self.serial.lock().await;
        *head = ConfirmedHead::Unverified;
        let published = self.recover(true).await?;
        Ok(published.data.is_none() && published.empty_scope == Some(scope))
    }

    /// Resolve the authoritative publication first; delete only generations it does not name.
    async fn recover(&self, verify_published: bool) -> StdResult<Published> {
        let published = match self
            .backend
            .get_raw(ROOT)
            .await
            .map_err(backend("read publication"))?
        {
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
        if let Some(value) = self
            .backend
            .get_raw(PENDING)
            .await
            .map_err(backend("read pending marker"))?
        {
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
            self.backend
                .delete(PENDING)
                .await
                .map_err(backend("retire pending marker"))?;
        }
        Ok(published)
    }

    fn validate(&self, version: &Version) -> StdResult<()> {
        if version.bytes == 0
            || version.bytes > self.limit
            || version.parts != version.bytes.div_ceil(CHUNK_BYTES)
        {
            return Err(invalid("invalid bounded MQTT generation"));
        }
        Ok(())
    }

    async fn remove(&self, version: &Version) -> StdResult<()> {
        for start in (0..version.parts).step_by(CHUNK_DELETE_BATCH) {
            let end = start.saturating_add(CHUNK_DELETE_BATCH).min(version.parts);
            let mut keys = Vec::new();
            keys.try_reserve_exact(end - start)
                .map_err(|_| admission())?;
            keys.extend((start..end).map(|index| chunk_key(version.id, index)));
            let mut references = Vec::new();
            references
                .try_reserve_exact(keys.len())
                .map_err(|_| admission())?;
            references.extend(keys.iter().map(String::as_str));
            match self.backend.delete_many(&references).await {
                Ok(_) => {}
                Err(NorthwardError::ResourceExhausted { .. }) => {
                    // Stores with smaller request limits can still retire each immutable old key.
                    for key in references {
                        self.backend
                            .delete(key)
                            .await
                            .map_err(backend("retire generation chunk"))?;
                    }
                }
                Err(error) => return Err(backend("retire generation chunks")(error)),
            }
        }
        Ok(())
    }

    async fn set<T: Serialize>(&self, key: &str, value: &T) -> StdResult<()> {
        let value =
            serde_json::to_value(value).map_err(|_| invalid("invalid MQTT journal metadata"))?;
        let action = if key == ROOT {
            "publish generation"
        } else {
            "stage pending marker"
        };
        self.backend
            .set_raw(key, value)
            .await
            .map_err(backend(action))
    }
}

fn chunk_key(id: Uuid, index: usize) -> String {
    format!("mqtt.protocol.v1.{}.{}", id.simple(), index)
}

#[derive(Debug)]
struct BackendFailure {
    action: &'static str,
    cause: NorthwardError,
}

impl Display for BackendFailure {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        let reason = match &self.cause {
            NorthwardError::Timeout { timeout_ms, .. } => {
                return write!(
                    formatter,
                    "MQTT checkpoint {} timed out after {timeout_ms} ms",
                    self.action
                );
            }
            NorthwardError::MemoryAdmission { .. } | NorthwardError::ResourceExhausted { .. } => {
                "admission exhausted"
            }
            NorthwardError::QueueFull => "queue full",
            NorthwardError::NotConnected => "store unavailable",
            NorthwardError::StorageError { .. } => "database failure",
            _ => "store rejected the request",
        };
        write!(
            formatter,
            "MQTT checkpoint {} did not confirm completion ({reason})",
            self.action
        )
    }
}

impl StdError for BackendFailure {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.cause)
    }
}

fn backend(action: &'static str) -> impl FnOnce(NorthwardError) -> IoError {
    move |cause| {
        let kind = match &cause {
            NorthwardError::MemoryAdmission { kind } => *kind,
            NorthwardError::QueueFull => StdErrorKind::WouldBlock,
            NorthwardError::Timeout { .. } => StdErrorKind::TimedOut,
            NorthwardError::NotConnected => StdErrorKind::NotConnected,
            _ => StdErrorKind::Other,
        };
        IoError::new(kind, BackendFailure { action, cause })
    }
}

pub(super) fn invalid(reason: &'static str) -> IoError {
    IoError::new(StdErrorKind::InvalidData, reason)
}
pub(super) fn admission() -> IoError {
    StdErrorKind::OutOfMemory.into()
}

#[cfg(test)]
mod tests {
    use super::backend;
    use ng_gateway_sdk::error::NorthwardError;
    use std::io::ErrorKind as StdErrorKind;

    #[test]
    fn checkpoint_diagnostics_keep_the_operation_and_error_category() {
        let expired = backend("publish generation")(NorthwardError::Timeout {
            timeout_ms: 5000,
            operation: "original store action".into(),
        });
        assert_eq!(expired.kind(), StdErrorKind::TimedOut);
        assert_eq!(
            expired.to_string(),
            "MQTT checkpoint publish generation timed out after 5000 ms"
        );

        let failed = backend("read pending marker")(NorthwardError::StorageError {
            reason: "private database detail".into(),
        });
        assert_eq!(
            failed.to_string(),
            "MQTT checkpoint read pending marker did not confirm completion (database failure)"
        );
        assert!(
            matches!(failed.get_ref().and_then(|wrapper| wrapper.source())
                         .and_then(|cause| cause.downcast_ref::<NorthwardError>()),
            Some(NorthwardError::StorageError { reason }) if reason == "private database detail")
        );
    }
}
