//! Correlated results for every encoded MC frame, including unsent work.

use bytes::Bytes;
use serde::Serialize;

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
        error_information: Bytes,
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
