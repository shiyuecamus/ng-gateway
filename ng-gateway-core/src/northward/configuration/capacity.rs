//! Count and refusal observations on the original app publication admission.

use chrono::Utc;
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::{
    domain::resource_quota::{
        app_configuration::AppConfigurationQuotaSnapshot, QuotaAmount, QuotaUsage,
    },
    settings::AppConfigurationSettings,
};
use parking_lot::Mutex;
use std::sync::Arc;
use uuid::Uuid;

pub(super) struct AppConfigurationCapacity {
    owner_id: Uuid,
    pub(super) limits: AppConfigurationSettings,
    usage: Mutex<AppConfigurationOccupancy>,
}

#[derive(Default)]
struct AppConfigurationOccupancy {
    pending: usize,
    peak: usize,
    refused_pending: u64,
    refused_payload: u64,
}

impl AppConfigurationCapacity {
    pub(super) fn new(limits: AppConfigurationSettings) -> Self {
        Self {
            owner_id: Uuid::new_v4(),
            limits,
            usage: Mutex::new(AppConfigurationOccupancy::default()),
        }
    }

    pub(super) fn admit(owner: &Arc<Self>) -> NGResult<AppConfigurationPermit> {
        let mut usage = owner.usage.lock();
        if usage.pending >= owner.limits.max_pending {
            usage.refused_pending = usage.refused_pending.saturating_add(1);
            return Err(NGError::ResourceExhausted(
                "app configuration updates are full".into(),
            ));
        }
        usage.pending += 1;
        usage.peak = usage.peak.max(usage.pending);
        Ok(AppConfigurationPermit(Arc::clone(owner)))
    }

    pub(super) fn record_payload_refusal(&self) {
        let mut usage = self.usage.lock();
        usage.refused_payload = usage.refused_payload.saturating_add(1);
    }

    pub(super) fn snapshot(&self, accepting: bool) -> AppConfigurationQuotaSnapshot {
        let usage = self.usage.lock();
        AppConfigurationQuotaSnapshot {
            owner_id: self.owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: Utc::now(),
            accepting,
            pending: QuotaUsage {
                limit: self.limits.max_pending.into(),
                used: usage.pending.into(),
                peak: usage.peak.into(),
                available: self.limits.max_pending.saturating_sub(usage.pending).into(),
            },
            max_request_bytes: self.limits.max_request_bytes.into(),
            refused_pending: QuotaAmount(usage.refused_pending),
            refused_payload: QuotaAmount(usage.refused_payload),
        }
    }
}

/// A publication holds its original count until the actual accepted work retires.
pub(super) struct AppConfigurationPermit(Arc<AppConfigurationCapacity>);

impl Drop for AppConfigurationPermit {
    fn drop(&mut self) {
        self.0.usage.lock().pending -= 1;
    }
}
