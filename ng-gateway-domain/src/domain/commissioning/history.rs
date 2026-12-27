//! A rollback is a new configuration proposal. It never replays historical actions.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Exact current and desired historical identities selected in one channel.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Restore {
    /// Expected current desired revision at the time of selection.
    pub head: i64,
    /// Strictly older candidate revision, in the very same channel.
    pub revision: i64,
    /// Original archived content, separate from the new proposal digest.
    pub digest: [u8; 32],
}

/// Only the repository may issue a recoverable channel history owner.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Reference {
    /// The reviewed historical object.
    pub target: Restore,
    /// A new scope for this recovery, even when another draft chooses the same version.
    pub source: Uuid,
}

/// A bounded historical entry without credentials or the archived topology.
pub struct Version {
    /// The actual stored revision.
    pub revision: i64,
    /// SHA-256 of the original complete archive.
    pub digest: [u8; 32],
    /// Source of a previously confirmed reversal.
    pub restored_from: Option<i64>,
    /// UTC time of the original configuration commit.
    pub created_ms: i64,
    /// Endpoint publication identity, absent for a maintenance edit.
    pub change: Option<Uuid>,
    /// Exact uncompressed size of the immutable original.
    pub bytes: usize,
}

/// Read-only version history. Disconnected applications never turn this into a restore request.
pub struct Page {
    /// Selected channel.
    pub channel: i32,
    /// Current desired revision, held across pagination.
    pub head: i64,
    /// Current applied revision, displayed separately.
    pub applied: Option<i64>,
    /// Descending stable revisions.
    pub versions: Vec<Version>,
    /// Exclusive high key for another page in this scope.
    pub before: Option<i64>,
}

/// Keyset selection bound to the channel and its current desired version.
#[derive(Debug, Clone, Copy)]
pub struct Query {
    /// The existing installed channel.
    pub channel: i32,
    /// Required with a continuation and rejected on drift.
    pub head: Option<i64>,
    /// Exclusive high key. Omitted on the first page.
    pub before: Option<i64>,
}
