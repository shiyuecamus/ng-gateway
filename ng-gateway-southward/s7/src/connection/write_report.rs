//! Correlated results for every encoded WriteVar batch, including unsent work.

use serde::Serialize;

/// Wire order is retained; item codes refer to positions within the encoded batch.
#[derive(Debug, Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum WriteBatchResult {
    Acknowledged { return_codes: Vec<u8> },
    Rejected { header_code: u16, item_count: usize },
    Indeterminate { item_count: usize, reason: String },
    NotAttempted { item_count: usize },
}

/// A stopped batch never erases the correlated results of earlier batches.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteReport {
    pub batches: Vec<WriteBatchResult>,
}
