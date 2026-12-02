//! Measurements at the original template transport admission and completion points.

use ng_gateway_domain::domain::resource_quota::{QuotaAmount, QuotaUsage};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(super) enum Refusal {
    Jobs,
    Reservation,
    Deadline,
    ExportBytes,
    UploadBytes,
    WorkbookResources,
}

const REASONS: usize = Refusal::WorkbookResources as usize + 1;

pub(super) struct TransportQuota {
    pub(super) id: Uuid,
    pub(super) accepting: AtomicBool,
    jobs_peak: AtomicUsize,
    export_peak: AtomicUsize,
    upload_peak: AtomicUsize,
    parsed_row_peak: AtomicUsize,
    parsed_workbooks: AtomicU64,
    refusals: [AtomicU64; REASONS],
}

impl TransportQuota {
    pub(super) fn new() -> Self {
        Self {
            id: Uuid::new_v4(),
            accepting: AtomicBool::new(true),
            jobs_peak: AtomicUsize::new(0),
            export_peak: AtomicUsize::new(0),
            upload_peak: AtomicUsize::new(0),
            parsed_row_peak: AtomicUsize::new(0),
            parsed_workbooks: AtomicU64::new(0),
            refusals: Default::default(),
        }
    }

    fn observe(counter: &AtomicUsize, value: usize) {
        if value > counter.load(Ordering::Relaxed) {
            counter.fetch_max(value, Ordering::Relaxed);
        }
    }

    pub(super) fn refuse(&self, reason: Refusal) {
        let _ = self.refusals[reason as usize].try_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |value| Some(value.saturating_add(1)),
        );
    }

    pub(super) fn observe_jobs(&self, used: usize) {
        Self::observe(&self.jobs_peak, used);
    }

    pub(super) fn observe_export(&self, bytes: usize) {
        Self::observe(&self.export_peak, bytes);
    }

    pub(super) fn refused(&self, reason: Refusal) -> QuotaAmount {
        QuotaAmount(self.refusals[reason as usize].load(Ordering::Relaxed))
    }

    pub(super) fn jobs(&self, limit: usize, available: usize) -> QuotaUsage {
        let used = limit.saturating_sub(available);
        self.observe_jobs(used);
        QuotaUsage {
            limit: limit.into(),
            used: used.into(),
            peak: used.max(self.jobs_peak.load(Ordering::Relaxed)).into(),
            available: available.into(),
        }
    }

    pub(super) fn observe_upload(&self, bytes: usize) {
        Self::observe(&self.upload_peak, bytes);
    }

    pub(super) fn peak_upload(&self) -> QuotaAmount {
        self.upload_peak.load(Ordering::Relaxed).into()
    }

    pub(super) fn observe_workbook(&self, last_row: Option<usize>) {
        if let Some(row) = last_row {
            Self::observe(&self.parsed_row_peak, row);
        }
        let _ = self
            .parsed_workbooks
            .try_update(Ordering::Release, Ordering::Relaxed, |value| {
                Some(value.saturating_add(1))
            });
    }

    pub(super) fn parsed_workbooks(&self) -> QuotaAmount {
        QuotaAmount(self.parsed_workbooks.load(Ordering::Acquire))
    }

    pub(super) fn peak_parsed_row(&self) -> Option<QuotaAmount> {
        let row = self.parsed_row_peak.load(Ordering::Relaxed);
        (row != 0).then_some(row.into())
    }

    pub(super) fn peak_export(&self) -> QuotaAmount {
        self.export_peak.load(Ordering::Relaxed).into()
    }
}
