//! Non-mutating, snapshot-wide comparison before any selection or formal credential validation.

use super::DraftVersion;
use ng_gateway_models::commissioning::{Disposition, ReviewReason};
use std::collections::BTreeMap;
use uuid::Uuid;

/// A selected notional device inside a frozen source.
#[derive(Clone, Debug)]
pub struct Request {
    /// Exact current snapshot.
    pub version: DraftVersion,
    /// A sealed observation or immutable original.
    pub source_id: Uuid,
    /// The device to which addresses would be bound.
    pub device_ref: String,
}

/// Compact information kept for the current page only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    /// Computed against the installed snapshot. Never a write permission.
    pub category: Disposition,
    /// Matched point or action when and only when unique.
    pub existing_id: Option<i32>,
    /// Stable explanation for conflicts and conservative omissions.
    pub reason: ReviewReason,
}

/// Complete counts are independent of browser pagination.
#[derive(Clone, Debug)]
pub struct Summary {
    /// Opaque authority for filtering precisely this inventory.
    pub inventory_id: Uuid,
    /// Installed configuration head, absent for a new channel.
    pub installed_revision: Option<i64>,
    /// Unsampled points and actions are preserved.
    pub unseen: usize,
    /// One disjoint category per candidate.
    pub counts: BTreeMap<Disposition, u32>,
    /// Expiration only applies to this derived index.
    pub expires_ms: i64,
}
