//! Original authentication job and crypto slot observations.

use ng_gateway_models::domain::resource_quota::QuotaUsage;
use parking_lot::Mutex;
use std::sync::Arc;
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(super) enum Lane {
    Request,
    Crypto,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Work {
    current: usize,
    peak: usize,
    refused: u64,
}

impl Work {
    pub(super) fn usage(self, limit: usize) -> QuotaUsage {
        QuotaUsage {
            limit: limit.into(),
            used: self.current.into(),
            peak: self.peak.into(),
            available: limit.saturating_sub(self.current).into(),
        }
    }

    pub(super) fn refused(self) -> u64 {
        self.refused
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Counts {
    pub(super) requests: Work,
    pub(super) crypto: Work,
}

impl Counts {
    fn lane(&mut self, lane: Lane) -> &mut Work {
        match lane {
            Lane::Request => &mut self.requests,
            Lane::Crypto => &mut self.crypto,
        }
    }
}

/// Measure the original leases without imposing another work queue or limit.
pub(super) struct AuthQuota {
    pub(super) id: Uuid,
    counts: Mutex<Counts>,
}

impl AuthQuota {
    pub(super) fn new() -> Self {
        Self {
            id: Uuid::new_v4(),
            counts: Mutex::new(Counts::default()),
        }
    }

    pub(super) fn admit(self: &Arc<Self>, lane: Lane, permit: OwnedSemaphorePermit) -> AuthPermit {
        let mut counts = self.counts.lock();
        let state = counts.lane(lane);
        state.current += 1;
        state.peak = state.peak.max(state.current);
        AuthPermit {
            owner: Arc::clone(self),
            permit: Some(permit),
            lane,
        }
    }

    pub(super) fn refuse(&self, lane: Lane) {
        let mut counts = self.counts.lock();
        let state = counts.lane(lane);
        state.refused = state.refused.saturating_add(1);
    }

    pub(super) fn sample(&self) -> Counts {
        *self.counts.lock()
    }
}

/// Keep the same real slot charged across cancellation and native join.
pub(super) struct AuthPermit {
    owner: Arc<AuthQuota>,
    permit: Option<OwnedSemaphorePermit>,
    lane: Lane,
}

impl Drop for AuthPermit {
    fn drop(&mut self) {
        let mut counts = self.owner.counts.lock();
        counts.lane(self.lane).current -= 1;
        drop(self.permit.take());
    }
}
