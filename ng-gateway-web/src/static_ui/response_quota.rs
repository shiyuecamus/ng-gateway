//! Count only the existing static response decisions.

use chrono::Utc;
use ng_gateway_domain::{
    domain::resource_quota::{web_ui_response::WebUiResponseQuotaSnapshot, QuotaAmount},
    settings::WebUiLimits,
};
use std::sync::atomic::{AtomicU64, Ordering};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(super) enum ResponseDimension {
    Path,
    ConditionalHeaders,
    RangeHeader,
    Ranges,
    MultipartMetadata,
    Deadline,
}

const DIMENSIONS: usize = ResponseDimension::Deadline as usize + 1;

#[derive(Default)]
pub(super) struct ResponseQuota {
    peak: [AtomicU64; DIMENSIONS],
    refused: [AtomicU64; DIMENSIONS],
}

impl ResponseQuota {
    pub(super) fn observe(&self, dimension: ResponseDimension, value: u64) {
        let counter = &self.peak[dimension as usize];
        if value > counter.load(Ordering::Relaxed) {
            counter.fetch_max(value, Ordering::Relaxed);
        }
    }

    pub(super) fn refuse(&self, dimension: ResponseDimension) {
        let _ = self.refused[dimension as usize].try_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |value| Some(value.saturating_add(1)),
        );
    }

    pub(super) fn sample(
        &self,
        owner_id: Uuid,
        accepting: bool,
        limits: WebUiLimits,
        min_asset_request_path_bytes: usize,
    ) -> WebUiResponseQuotaSnapshot {
        let peak = |dimension: ResponseDimension| {
            QuotaAmount(self.peak[dimension as usize].load(Ordering::Relaxed))
        };
        let refused = |dimension: ResponseDimension| {
            QuotaAmount(self.refused[dimension as usize].load(Ordering::Relaxed))
        };
        WebUiResponseQuotaSnapshot {
            owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: Utc::now(),
            accepting,
            min_asset_request_path_bytes: min_asset_request_path_bytes.into(),
            max_request_path_bytes: limits.max_request_path_bytes.into(),
            max_conditional_header_bytes: limits.max_conditional_header_bytes.into(),
            max_range_header_bytes: limits.max_range_header_bytes.into(),
            max_ranges: limits.max_ranges.into(),
            max_response_metadata_bytes: limits.max_response_metadata_bytes.into(),
            request_timeout_ms: QuotaAmount(limits.request_timeout_ms),
            peak_path_bytes: peak(ResponseDimension::Path),
            peak_conditional_bytes: peak(ResponseDimension::ConditionalHeaders),
            peak_range_header_bytes: peak(ResponseDimension::RangeHeader),
            peak_ranges: peak(ResponseDimension::Ranges),
            peak_multipart_metadata_bytes: peak(ResponseDimension::MultipartMetadata),
            peak_assembly_ms: peak(ResponseDimension::Deadline),
            refused_path: refused(ResponseDimension::Path),
            refused_conditional_headers: refused(ResponseDimension::ConditionalHeaders),
            refused_range_header: refused(ResponseDimension::RangeHeader),
            refused_ranges: refused(ResponseDimension::Ranges),
            refused_multipart_metadata: refused(ResponseDimension::MultipartMetadata),
            refused_deadline: refused(ResponseDimension::Deadline),
        }
    }
}
