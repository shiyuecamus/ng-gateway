//! Numerical telemetry at the original capability admission and retained response.

use ng_gateway_models::domain::resource_quota::{QuotaAmount, QuotaUsage};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(super) enum Refusal {
    Envelope,
    Slots,
    Backing,
    Response,
}

const REASONS: usize = Refusal::Response as usize + 1;

pub(super) struct Telemetry {
    pub(super) owner_id: Uuid,
    slots_peak: AtomicUsize,
    backing_peak: AtomicUsize,
    refusals: [AtomicU64; REASONS],
}

impl Telemetry {
    pub(super) fn new() -> Self {
        Self {
            owner_id: Uuid::new_v4(),
            slots_peak: AtomicUsize::new(0),
            backing_peak: AtomicUsize::new(0),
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

    pub(super) fn refused(&self, reason: Refusal) -> QuotaAmount {
        QuotaAmount(self.refusals[reason as usize].load(Ordering::Relaxed))
    }

    pub(super) fn observe_slots(&self, used: usize) {
        Self::observe(&self.slots_peak, used);
    }

    pub(super) fn observe_backing(&self, used: usize) {
        Self::observe(&self.backing_peak, used);
    }

    pub(super) fn slots(&self, used: usize, limit: usize) -> QuotaUsage {
        self.observe_slots(used);
        read_usage(&self.slots_peak, used, limit)
    }

    pub(super) fn backing(&self, used: usize, limit: usize) -> QuotaUsage {
        self.observe_backing(used);
        read_usage(&self.backing_peak, used, limit)
    }
}

fn read_usage(peak: &AtomicUsize, used: usize, limit: usize) -> QuotaUsage {
    QuotaUsage {
        used: used.into(),
        limit: limit.into(),
        peak: used.max(peak.load(Ordering::Relaxed)).into(),
        available: limit.saturating_sub(used).into(),
    }
}
