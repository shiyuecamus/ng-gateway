//! Immutable, bounded review pages and their authenticated read scope.

use super::{publication::PreviewId, DraftVersion};
use crate::domain::configuration::ConfigurationRevision;
use ng_gateway_models::commissioning::{ComparisonClass, EntryKind, ReviewReason, SiteField};
use ng_gateway_runtime::admission::ByteLease;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{
    fmt::{self, Debug, Formatter},
    mem::size_of,
};
use uuid::Uuid;

/// Channel-level impact is distinct from a particular typed member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum ReviewTarget {
    /// Scope of the connection itself.
    Channel,
    /// One device, signal, command or directory item in the connection.
    Member(EntryKind),
}
impl TryFrom<String> for ReviewTarget {
    type Error = ng_gateway_models::commissioning::InvalidTag;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value == "channel" {
            return Ok(Self::Channel);
        }
        value.parse().map(Self::Member)
    }
}
impl From<ReviewTarget> for String {
    fn from(target: ReviewTarget) -> Self {
        match target {
            ReviewTarget::Channel => "channel".to_owned(),
            ReviewTarget::Member(kind) => kind.to_string(),
        }
    }
}

/// Exact external evidence selected during review.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRow {
    /// Stable local acquisition.
    pub source_id: Uuid,
    /// One-based ordinal.
    pub ordinal: u32,
}

/// Decision bound to one sealed comparison and one row, never to a search predicate.
#[derive(Debug, Clone)]
pub struct Resolve {
    /// Original review containing the conflict.
    pub preview_id: PreviewId,
    /// Exact conflict fragment.
    pub start: u32,
    /// Original selected candidate.
    pub source: SourceRow,
    /// Existing point from the comparison.
    pub point_id: i32,
    /// Overlapping fields to keep as installed.
    pub installed: Vec<SiteField>,
    /// Overlapping fields to replace with the explicit proposal.
    pub proposed: Vec<SiteField>,
}

/// Issued only after resolving every overlapping field on the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reconciled {
    /// Target identity in the installed topology.
    pub point_id: i32,
    /// Exact head seen by the operator.
    pub revision: ConfigurationRevision,
    /// Only consciously selected replacement fields may override a newer installation.
    pub fields: Vec<SiteField>,
}

/// JSON subtrees are already bounded and encoded. Preserve exact values without a second tree.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    /// Role within the channel.
    pub kind: ReviewTarget,
    /// Machine-readable difference or conflict reason.
    pub reason: ReviewReason,
    /// Every field requiring explicit reconciliation in this comparison.
    pub overlaps: Vec<SiteField>,
    /// Projected device or existing owner.
    pub device_id: Option<i32>,
    /// Existing object, including the predecessor in an explicit association.
    pub existing_id: Option<i32>,
    /// Confirmed allocation if published without drift.
    pub proposed_id: Option<i32>,
    /// Retained business key or command.
    pub key: String,
    /// Previous and currently proposed observations are distinct.
    pub previous: Option<SourceRow>,
    /// The exact row in this proposed acquisition.
    pub source: Option<SourceRow>,
    /// Last accepted external declaration.
    pub adopted: Option<Box<RawValue>>,
    /// Earlier official binding when a draft outlived another edit.
    pub base: Option<Box<RawValue>>,
    /// Effective site settings immediately before the proposal.
    pub current: Option<Box<RawValue>>,
    /// New external declaration before site overrides.
    pub offered: Option<Box<RawValue>>,
    /// Final effective settings, absent on removal and structurally invalid selections.
    pub proposed: Option<Box<RawValue>>,
    /// Exact explicit edit, associations, grants and feedback rules.
    pub choice: Option<Box<RawValue>>,
}

/// A single authenticated partition in the immutable comparison.
pub struct Fragment {
    /// Disjoint category of every entry in this page.
    pub class: ComparisonClass,
    /// Number of preceding rows inside the category.
    pub start: u32,
    /// Actual count of records.
    pub count: u32,
    /// SHA-256 over exact serialized page bytes.
    pub digest: [u8; 32],
    /// An immutable JSON array, never supplied by the client.
    pub body: String,
}

/// The retained byte reservation moves with the pages through write completion.
pub struct Document {
    /// Sealed fragments in deterministic order.
    pub pages: Vec<Fragment>,
    /// Process memory reservation, distinct from the writer's queue permit.
    pub credit: ByteLease,
}

impl Document {
    /// Actual heap and object size charged to the writer.
    pub fn bytes(&self) -> usize {
        self.pages.capacity() * size_of::<Fragment>()
            + self.pages.iter().map(|p| p.body.capacity()).sum::<usize>()
    }
}

impl Debug for Document {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Document")
            .field("pages", &self.pages.len())
            .field("bytes", &self.bytes())
            .finish()
    }
}

/// Cursor scope fixes the entire review generation, never just a row number.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Query {
    /// Original authorized draft.
    pub version: DraftVersion,
    /// Current sealed review.
    pub preview_id: PreviewId,
    /// Requested result set.
    pub class: ComparisonClass,
    /// Only a validated keyset cursor may advance this coordinate.
    #[serde(skip)]
    pub start: u32,
}

/// The repository bounds row count and encoded bytes before decoding.
pub struct Page {
    /// Independently stored row count for the requested scope.
    pub total: u32,
    /// Frozen rows, including explicit nulls.
    pub items: Vec<Item>,
    /// A continued read always starts at a real sealed fragment.
    pub next: Option<u32>,
}
