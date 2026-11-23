//! Readback of the original UI budget and accepted resource metadata.

use super::{preparation::UiControl, response_quota::ResponseQuota};
use ng_gateway_models::domain::resource_quota::{
    web_ui_preparation::{WebUiPreparationQuotaSnapshot, WebUiQuotaSource},
    web_ui_response::WebUiResponseQuotaSnapshot,
    QuotaAmount, QuotaUsage,
};
use ng_gateway_ui_manifest::UiTreeId;
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    OnceLock,
};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct AssetInputs {
    pub(super) content_bytes: u64,
    pub(super) largest_asset_bytes: u64,
    pub(super) largest_path_bytes: usize,
    pub(super) deepest_path: usize,
}

impl AssetInputs {
    /// Record a file only once its original validation and reconstruction succeeded.
    pub(super) fn record(&mut self, path: &str, bytes: u64) {
        self.content_bytes = self.content_bytes.saturating_add(bytes);
        self.largest_asset_bytes = self.largest_asset_bytes.max(bytes);
        self.largest_path_bytes = self.largest_path_bytes.max(path.len());
        self.deepest_path = self.deepest_path.max(path.split('/').count());
    }
}

pub(super) struct PreparedAssets {
    pub(super) tree: UiTreeId,
    pub(super) files: usize,
    pub(super) inputs: AssetInputs,
    pub(super) manifest_bytes: Option<u64>,
    pub(super) work_bytes: u64,
    pub(super) elapsed_ms: u64,
    pub(super) preparation_peak: usize,
}

pub(super) struct UiQuota {
    id: Uuid,
    pub(super) prepared: OnceLock<PreparedAssets>,
    pub(super) response: ResponseQuota,
    retained_peak: AtomicUsize,
    refused_workspace: AtomicU64,
}

impl UiQuota {
    pub(super) fn new() -> Self {
        Self {
            id: Uuid::new_v4(),
            prepared: OnceLock::new(),
            response: ResponseQuota::default(),
            retained_peak: AtomicUsize::new(0),
            refused_workspace: AtomicU64::new(0),
        }
    }

    pub(super) fn observe_retained(&self, bytes: usize) {
        if bytes > self.retained_peak.load(Ordering::Relaxed) {
            self.retained_peak.fetch_max(bytes, Ordering::Relaxed);
        }
    }

    pub(super) fn retained_peak(&self) -> usize {
        self.retained_peak.load(Ordering::Relaxed)
    }

    pub(super) fn refuse_workspace(&self) {
        let _ = self
            .refused_workspace
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                Some(value.saturating_add(1))
            });
    }
}

fn usage(used: u64, limit: u64, peak: u64) -> QuotaUsage {
    QuotaUsage {
        limit: QuotaAmount(limit),
        used: QuotaAmount(used),
        peak: QuotaAmount(peak.max(used)),
        available: QuotaAmount(limit.saturating_sub(used)),
    }
}

impl WebUiQuotaSource for UiControl {
    fn sample_ui_preparation(&self) -> Option<WebUiPreparationQuotaSnapshot> {
        let prepared = self.quota.prepared.get()?;
        let limits = self.limits();
        let retained = self.budget.used_bytes();
        self.quota.observe_retained(retained);
        Some(WebUiPreparationQuotaSnapshot {
            owner_id: self.quota.id,
            policy_revision: QuotaAmount(1),
            sampled_at: chrono::Utc::now(),
            accepting: !self.cancellation.is_cancelled(),
            source_mode: self.settings.web.ui.mode,
            tree_id: prepared.tree.to_string(),
            files: usage(
                prepared.files as u64,
                limits.max_files as u64,
                prepared.files as u64,
            ),
            content_bytes: usage(
                prepared.inputs.content_bytes,
                limits.max_content_bytes,
                prepared.inputs.content_bytes,
            ),
            retained_bytes: usage(
                retained as u64,
                self.budget.limit() as u64,
                self.quota.retained_peak() as u64,
            ),
            max_asset_bytes: QuotaAmount(limits.max_asset_bytes),
            max_manifest_bytes: limits.max_manifest_bytes.into(),
            max_path_bytes: limits.max_path_bytes.into(),
            max_depth: limits.max_depth.into(),
            prepare_timeout_ms: QuotaAmount(limits.prepare_timeout_ms),
            max_work_bytes: QuotaAmount(limits.max_work_bytes),
            native_worker_bytes: limits.native_worker_bytes.into(),
            manifest_bytes: prepared.manifest_bytes.map(QuotaAmount),
            largest_asset_bytes: QuotaAmount(prepared.inputs.largest_asset_bytes),
            largest_path_bytes: prepared.inputs.largest_path_bytes.into(),
            deepest_path: prepared.inputs.deepest_path.into(),
            preparation_work_bytes: QuotaAmount(prepared.work_bytes),
            preparation_elapsed_ms: QuotaAmount(prepared.elapsed_ms),
            preparation_retained_peak: prepared.preparation_peak.into(),
            refused_retained_reservations: QuotaAmount(
                self.quota.refused_workspace.load(Ordering::Relaxed),
            ),
        })
    }

    fn sample_ui_response(&self) -> Option<WebUiResponseQuotaSnapshot> {
        let prepared = self.quota.prepared.get()?;
        Some(self.quota.response.sample(
            self.quota.id,
            !self.cancellation.is_cancelled(),
            self.limits(),
            prepared.inputs.largest_path_bytes + 1,
        ))
    }
}
