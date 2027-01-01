//! Complete native protocol checkpoint storage; Session wiring follows admission integration.

mod journal;
mod layout;
pub(crate) mod live;

use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
use journal::{admission, invalid, Journal, CHUNK_BYTES};
use layout::DecodeLayout;
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
    northward::extension::ExtensionStore,
};

use rumqttc::{PersistedQoS, PersistedRequest, PersistedSession, SessionStoreKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    sync::Arc,
    time::Instant,
};
use uuid::Uuid;

/// Only application-acknowledged sessions can be restored. The underlying
/// rumqttc checkpoint still uses its independently defined binary format.
const MANUAL_ACK_FORMAT: u8 = 2;

/// This live authority is never reconstructed from stored timestamps or numeric quota limits.
#[derive(Clone)]
pub(crate) struct ReplayAuthority {
    instance: Uuid,
    deadline: Instant,
    original: ByteBudget,
}

#[cfg(test)]
impl ReplayAuthority {
    /// Mint only from live caller authority; the nonce and original deadline stay immutable.
    pub(crate) fn new(original: ByteBudget, deadline: Instant) -> Self {
        Self {
            instance: Uuid::new_v4(),
            deadline,
            original,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LaneRecord {
    pub packet_id: u16,
    pub reply: bool,
}

/// Already decoded public state and lane responsibility; its original credit stays outside.
pub(crate) struct Checkpoint {
    pub native: PersistedSession,
    pub lanes: Vec<LaneRecord>,
}

#[derive(Serialize)]
struct Encoding<'a> {
    version: u8,
    scope: [u8; 32],
    owner: Option<Uuid>,
    lanes: &'a [LaneRecord],
    native: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u8,
    scope: [u8; 32],
    owner: Option<Uuid>,
    lanes: Vec<LaneRecord>,
    native: String,
}

/// One app-scoped publication slot, containing a complete official checkpoint, never an outbox.
pub(crate) struct ProtocolJournal {
    original: ByteBudget,
    journal: Journal,
    limit: usize,
}

impl ProtocolJournal {
    pub(crate) fn new(
        original: ByteBudget,
        backend: Arc<dyn ExtensionStore>,
        limit: usize,
    ) -> StdResult<Self> {
        if limit == 0 || limit > original.limit() {
            return Err(invalid("invalid MQTT checkpoint byte ceiling"));
        }
        Ok(Self {
            journal: Journal::new(backend, original.clone(), limit)?,
            original,
            limit,
        })
    }

    /// The producer must separately admit native snapshot construction before supplying this view.
    /// This boundary admits canonical encoding, JSON publication and all simultaneous copies.
    pub(crate) async fn save(
        &self,
        key: &SessionStoreKey,
        native: &PersistedSession,
        lanes: &[LaneRecord],
        authority: Option<&ReplayAuthority>,
    ) -> StdResult<()> {
        if native.client_id != key.client_id() || native.clean_session || native.format_version != 1
        {
            return Err(invalid(
                "native MQTT checkpoint identity or version mismatch",
            ));
        }
        validate_lanes(native, lanes)?;
        let outgoing = has_outgoing(native);
        let owner = if outgoing {
            Some(self.authorize(authority)?.instance)
        } else {
            None
        };
        let bound = encoding_bound(native, lanes)?;
        let credit = self
            .original
            .reserve(
                bound
                    .checked_mul(16)
                    .and_then(|n| n.checked_add(2 * CHUNK_BYTES))
                    .ok_or_else(admission)?,
            )
            .ok_or_else(admission)?;
        let needs_replay_marker = native.replay.iter().any(|request| {
            matches!(request, PersistedRequest::Publish(packet)
                if !packet.dup && packet.qos != PersistedQoS::AtMostOnce)
        });
        let raw = if needs_replay_marker {
            // Only the recovery image marks an accepted QoS 1/2 packet as possibly sent.
            // The original event loop still sends a new PUBLISH with DUP cleared.
            let _replay_copy = self.original.reserve(bound).ok_or_else(admission)?;
            let mut recovery = native.clone();
            for request in &mut recovery.replay {
                if let PersistedRequest::Publish(packet) = request {
                    if packet.qos != PersistedQoS::AtMostOnce {
                        packet.dup = true;
                    }
                }
            }
            recovery.encode()
        } else {
            native.encode()
        }
        .map_err(|_| invalid("native MQTT checkpoint encode failed"))?;
        let encoded = STANDARD_NO_PAD.encode(&raw);
        let mut buffer = EncodingBuffer {
            bytes: Vec::new(),
            limit: self.limit.min(bound.checked_mul(2).ok_or_else(admission)?),
        };
        serde_json::to_writer(
            &mut buffer,
            &Encoding {
                version: MANUAL_ACK_FORMAT,
                scope: scope_digest(key),
                owner,
                lanes,
                native: &encoded,
            },
        )
        .map_err(|error| {
            IoError::new(
                error.io_error_kind().unwrap_or(StdErrorKind::InvalidData),
                "bounded MQTT checkpoint encode failed",
            )
        })?;
        drop(encoded);
        drop(raw);
        let bytes = BackingOwner::new(buffer.bytes, credit);
        self.journal.publish(&bytes, needs_replay_marker).await
    }

    /// Receives only a complete generation. No outgoing replay may gain a fresh authority.
    pub(crate) async fn load(
        &self,
        key: &SessionStoreKey,
        authority: Option<&ReplayAuthority>,
    ) -> StdResult<Option<BackingOwner<Checkpoint, Shared<DataLease>>>> {
        let Some(raw) = self.journal.read().await? else {
            return Ok(None);
        };
        let receiving = Shared::try_new(&self.original, || {
            DataLease::from(ByteLease::new(self.original.clone()))
        })?;
        let raw = raw.transfer(&receiving)?;
        let envelope: Envelope = serde_json::from_slice(&raw)
            .map_err(|_| invalid("invalid MQTT checkpoint envelope"))?;
        if envelope.version != MANUAL_ACK_FORMAT {
            return Err(invalid("MQTT checkpoint acknowledgement mode changed. Drain the original session and explicitly reset it before reuse"));
        }
        if envelope.scope != scope_digest(key) {
            return Err(invalid("MQTT checkpoint scope mismatch"));
        }
        if let Some(owner) = envelope.owner {
            if self.authorize(authority)?.instance != owner {
                return Err(recovery_required());
            }
        }
        let native_bytes = STANDARD_NO_PAD
            .decode(&envelope.native)
            .map_err(|_| invalid("invalid native checkpoint base64"))?;
        // Canonical decode otherwise reserves attacker-declared vector lengths first.
        let layout = DecodeLayout::inspect(&native_bytes)?;
        receiving.grow(layout.bytes.checked_mul(2).ok_or_else(admission)?)?;
        let native = PersistedSession::decode(&native_bytes)
            .map_err(|_| invalid("native MQTT checkpoint decode failed"))?;
        if native.client_id != key.client_id() || native.clean_session || native.format_version != 1
        {
            return Err(invalid(
                "native MQTT checkpoint identity or version mismatch",
            ));
        }
        validate_lanes(&native, &envelope.lanes)?;
        if has_outgoing(&native) {
            let authority = self.authorize(authority)?;
            if envelope.owner != Some(authority.instance) {
                return Err(recovery_required());
            }
        } else if envelope.owner.is_some() {
            return Err(invalid("unexpected outgoing MQTT owner"));
        }
        drop(native_bytes);
        drop(envelope.native);
        drop(raw);
        Ok(Some(BackingOwner::new(
            Checkpoint {
                native,
                lanes: envelope.lanes,
            },
            receiving,
        )))
    }

    pub(crate) async fn clear(&self, key: &SessionStoreKey) -> StdResult<()> {
        self.journal.clear(scope_digest(key)).await
    }

    pub(crate) async fn empty_for(&self, key: &SessionStoreKey) -> StdResult<bool> {
        self.journal.empty_for(scope_digest(key)).await
    }

    fn authorize<'a>(
        &self,
        authority: Option<&'a ReplayAuthority>,
    ) -> StdResult<&'a ReplayAuthority> {
        let authority = authority.ok_or_else(recovery_required)?;
        if !authority.original.is_same_domain(&self.original)
            || Instant::now() >= authority.deadline
        {
            return Err(recovery_required());
        }
        Ok(authority)
    }
}

fn recovery_required() -> IoError {
    IoError::new(StdErrorKind::PermissionDenied,"MQTT outgoing recovery requires its original live owner and deadline; explicit clean-session reset required")
}

fn scope_digest(key: &SessionStoreKey) -> [u8; 32] {
    let mut digest = Sha256::new();
    for value in [key.scope(), key.client_id()] {
        digest.update((value.len() as u64).to_be_bytes());
        digest.update(value.as_bytes());
    }
    digest.finalize().into()
}

fn has_outgoing(native: &PersistedSession) -> bool {
    native.replay.iter().any(|request| {
        matches!(
            request,
            PersistedRequest::Publish(_) | PersistedRequest::PubRel(_)
        )
    })
}

fn validate_lanes(native: &PersistedSession, lanes: &[LaneRecord]) -> StdResult<()> {
    if lanes.len() > usize::from(u16::MAX) {
        return Err(invalid("too many MQTT lane records"));
    }
    if lanes
        .windows(2)
        .any(|pair| pair[0].packet_id >= pair[1].packet_id)
        || lanes.first().is_some_and(|lane| lane.packet_id == 0)
    {
        return Err(invalid("MQTT lane records must be unique and ordered"));
    }
    let mut count = 0usize;
    let mut seen = [0u64; 1024];
    for request in &native.replay {
        let id = match request {
            PersistedRequest::Publish(publish) => publish.pkid,
            PersistedRequest::PubRel(rel) => rel.pkid,
            _ => continue,
        };
        let index = usize::from(id) / 64;
        let bit = 1u64 << (id % 64);
        if seen[index] & bit != 0 {
            return Err(invalid("duplicate native MQTT replay identifier"));
        }
        seen[index] |= bit;
        if lanes
            .binary_search_by_key(&id, |lane| lane.packet_id)
            .is_err()
        {
            return Err(invalid("missing MQTT replay lane"));
        }
        count = count.checked_add(1).ok_or_else(admission)?;
    }
    if count != lanes.len() {
        return Err(invalid("unexpected MQTT replay lane"));
    }
    Ok(())
}

fn encoding_bound(native: &PersistedSession, lanes: &[LaneRecord]) -> StdResult<usize> {
    let mut bytes = 512usize
        .checked_add(native.client_id.len())
        .ok_or_else(admission)?;
    for request in &native.replay {
        bytes = bytes.checked_add(128).ok_or_else(admission)?;
        match request {
            PersistedRequest::Publish(publish) => {
                bytes = bytes
                    .checked_add(publish.topic.len())
                    .and_then(|n| n.checked_add(publish.payload.len()))
                    .ok_or_else(admission)?;
            }
            PersistedRequest::PubRel(_) => {}
            PersistedRequest::Subscribe(subscribe) => {
                for filter in &subscribe.filters {
                    bytes = bytes
                        .checked_add(64)
                        .and_then(|n| n.checked_add(filter.path.len()))
                        .ok_or_else(admission)?;
                }
            }
            PersistedRequest::Unsubscribe(unsubscribe) => {
                for topic in &unsubscribe.topics {
                    bytes = bytes
                        .checked_add(64)
                        .and_then(|n| n.checked_add(topic.len()))
                        .ok_or_else(admission)?;
                }
            }
        }
    }
    bytes
        .checked_add(
            native
                .incoming_qos2
                .len()
                .checked_mul(16)
                .ok_or_else(admission)?,
        )
        .and_then(|n| {
            lanes
                .len()
                .checked_mul(64)
                .and_then(|lanes| n.checked_add(lanes))
        })
        .ok_or_else(admission)
}

struct EncodingBuffer {
    bytes: Vec<u8>,
    limit: usize,
}
impl Write for EncodingBuffer {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        if self
            .bytes
            .len()
            .checked_add(bytes.len())
            .is_none_or(|n| n > self.limit)
        {
            return Err(admission());
        }
        self.bytes
            .try_reserve(bytes.len())
            .map_err(|_| admission())?;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/protocol_store.rs"]
mod tests;
