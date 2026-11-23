//! Quota readback of actual SQLite issuance and the original lease registry.

use chrono::Utc;
use ng_gateway_error::auth::AuthError;
use ng_gateway_models::{
    domain::{
        auth_session::{AuthenticatedSession, SessionIssue},
        resource_quota::{
            session_admission::{ActiveSessionQuotaSample, SessionAdmissionQuotaSnapshot},
            QuotaAmount, QuotaUsage,
        },
    },
    settings::SessionAdmissionQuotaLimits,
};
use ng_gateway_repository::auth_session::AuthSessionRepository;
use sea_orm::DatabaseConnection;
use std::{
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use uuid::Uuid;

// Concurrent API clients and scrapes share one bounded SQLite observation.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const SAMPLE_DEADLINE: Duration = Duration::from_millis(250);

struct Observation {
    attempted_at: Instant,
    sample: Option<ActiveSessionQuotaSample>,
}

/// Measurements from real decisions, without adding another session authority.
#[derive(Default)]
pub(super) struct SessionQuota {
    active_peak: AtomicUsize,
    lease_peak: AtomicUsize,
    refused_total: AtomicU64,
    refused_user: AtomicU64,
    refused_lease_slots: AtomicU64,
    refused_lease_backing: AtomicU64,
    observation: Mutex<Option<Observation>>,
}

fn refusal(counter: &AtomicU64) {
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        Some(value.saturating_add(1))
    });
}

fn usage(used: usize, limit: usize, peak: usize) -> QuotaUsage {
    QuotaUsage {
        used: used.into(),
        limit: limit.into(),
        peak: peak.max(used).into(),
        available: limit.saturating_sub(used).into(),
    }
}

impl SessionQuota {
    /// Preserve public admission semantics and record the exact original reason.
    pub fn resolve(&self, outcome: SessionIssue) -> Result<AuthenticatedSession, AuthError> {
        match outcome {
            SessionIssue::Created {
                session,
                active_sessions,
            } => {
                self.active_peak
                    .fetch_max(active_sessions, Ordering::Relaxed);
                Ok(session)
            }
            SessionIssue::Replayed(session) => Ok(session),
            SessionIssue::GlobalLimit => {
                refusal(&self.refused_total);
                Err(AuthError::Capacity)
            }
            SessionIssue::UserLimit => {
                refusal(&self.refused_user);
                Err(AuthError::Capacity)
            }
        }
    }

    /// Note the reservation only after the original registry owns the new entry.
    pub fn observe_lease_inserted(&self, entries: usize) {
        self.lease_peak.fetch_max(entries, Ordering::Relaxed);
    }

    /// Record refusal by the original number of lease entries.
    pub fn refuse_lease_slot(&self) {
        refusal(&self.refused_lease_slots);
    }

    /// Record failure to allocate backing for the original lease root.
    pub fn refuse_lease_backing(&self) {
        refusal(&self.refused_lease_backing);
    }

    /// Read the installed policy and original registry without waiting on SQLite.
    pub fn installed(
        &self,
        id: Uuid,
        accepting: bool,
        limits: SessionAdmissionQuotaLimits,
        leases: Option<usize>,
    ) -> SessionAdmissionQuotaSnapshot {
        SessionAdmissionQuotaSnapshot {
            owner_id: id,
            policy_revision: QuotaAmount(1),
            sampled_at: Utc::now(),
            accepting,
            max_sessions: limits.max_sessions.into(),
            max_sessions_per_user: limits.max_sessions_per_user.into(),
            active_sessions: None,
            session_leases: leases.map(|used| {
                usage(
                    used,
                    limits.max_sessions,
                    self.lease_peak.load(Ordering::Relaxed),
                )
            }),
            refused_total_slots: QuotaAmount(self.refused_total.load(Ordering::Relaxed)),
            refused_user_slots: QuotaAmount(self.refused_user.load(Ordering::Relaxed)),
            refused_lease_slots: QuotaAmount(self.refused_lease_slots.load(Ordering::Relaxed)),
            refused_lease_backing: QuotaAmount(self.refused_lease_backing.load(Ordering::Relaxed)),
        }
    }

    /// Bound SQLite observation rate and retain the actual wall-clock sample time.
    pub async fn active_sessions(
        &self,
        db: &DatabaseConnection,
        limit: usize,
    ) -> Option<ActiveSessionQuotaSample> {
        let mut cache = self.observation.try_lock().ok()?;
        if let Some(last) = cache
            .as_ref()
            .filter(|last| last.attempted_at.elapsed() < SAMPLE_INTERVAL)
        {
            return last.sample.clone();
        }

        let attempted_at = Instant::now();
        *cache = Some(Observation {
            attempted_at,
            sample: None,
        });
        let sampled_at = Utc::now();
        let counted = tokio::time::timeout(
            SAMPLE_DEADLINE,
            AuthSessionRepository::active_session_count(db, sampled_at.timestamp()),
        )
        .await;
        let sample = counted.ok().and_then(Result::ok).map(|count| {
            let peak = self.active_peak.fetch_max(count, Ordering::Relaxed);
            ActiveSessionQuotaSample {
                sampled_at,
                usage: usage(count, limit, peak),
            }
        });
        *cache = Some(Observation {
            attempted_at,
            sample: sample.clone(),
        });
        sample
    }
}
