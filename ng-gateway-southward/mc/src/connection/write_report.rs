//! Correlated results for every encoded MC frame, including unsent work.

use bytes::Bytes;
use serde::Serialize;

/// Retain a bounded diagnostic prefix. The end code and subcode are never truncated.
pub(crate) const ERROR_PREFIX: usize = 64;

/// The frame index is its position in the fully prepared wire batch.
#[derive(Debug, Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum WriteFrameResult {
    Acknowledged,
    Rejected {
        end_code: u16,
        abnormal_code: Option<u8>,
        /// The MC diagnostic prefix is independent of the actual end code.
        error_information: Bytes,
        /// Original diagnostic length, including bytes outside the retained prefix.
        information_bytes: usize,
    },
    Indeterminate {
        reason: String,
    },
    NotAttempted,
}

/// Earlier acknowledgements survive a later rejection or uncertain transport failure.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteReport {
    pub frames: Vec<WriteFrameResult>,
}
