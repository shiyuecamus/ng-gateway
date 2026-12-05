//! Numeric observations of the original TLS worker and signer reservations.

use super::{crypto::Compiled, Error, Result};
use chrono::Utc;
use ng_gateway_domain::domain::resource_quota::{
    web_tls::{
        WebTlsPemFootprint, WebTlsPemQuotaSnapshot, WebTlsQuotaMode, WebTlsQuotaPolicy,
        WebTlsQuotaSnapshot, WebTlsQuotaSource, WebTlsWorkQuotaSnapshot,
    },
    QuotaAmount, QuotaUsage,
};
use ng_gateway_pki::pem::Error as PemError;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    cancellation::Cancellation,
};
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex,
};
use uuid::Uuid;

#[derive(Default)]
struct Refusals(AtomicU64);

impl Refusals {
    fn add(&self) {
        let _ = self
            .0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                Some(value.saturating_add(1))
            });
    }

    fn sample(&self) -> QuotaAmount {
        QuotaAmount(self.0.load(Ordering::Relaxed))
    }
}

#[derive(Default)]
struct ObservedBytes(AtomicUsize);

impl ObservedBytes {
    fn observe(&self, used: usize) {
        if used > self.0.load(Ordering::Relaxed) {
            self.0.fetch_max(used, Ordering::Relaxed);
        }
    }

    fn reserve(&self, budget: &ByteBudget, bytes: usize, refusals: &Refusals) -> Option<ByteLease> {
        match budget.reserve(bytes) {
            Some(lease) => {
                self.observe(budget.used_bytes());
                Some(lease)
            }
            None => {
                refusals.add();
                None
            }
        }
    }

    fn sample(&self, budget: &ByteBudget) -> QuotaUsage {
        let used = budget.used_bytes();
        let limit = budget.limit();
        self.observe(used);
        QuotaUsage {
            limit: limit.into(),
            used: used.into(),
            peak: used.max(self.0.load(Ordering::Relaxed)).into(),
            available: limit.saturating_sub(used).into(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct IdentityObservation {
    footprint: WebTlsPemFootprint,
    starts: i64,
    expires: i64,
    signer_bytes: usize,
}

impl From<&Compiled> for IdentityObservation {
    fn from(compiled: &Compiled) -> Self {
        Self {
            footprint: compiled.footprint,
            starts: compiled.starts,
            expires: compiled.expires,
            signer_bytes: compiled.signer_bytes,
        }
    }
}

/// Signers share counters only. The counters keep their own physical charge.
pub(super) struct TlsCounters {
    work: ObservedBytes,
    retained: ObservedBytes,
    refused_work: Refusals,
    refused_identity: Refusals,
    refused_signer: Refusals,
    refused_encoded: Refusals,
    refused_decoded: Refusals,
    refused_block_policy: Refusals,
    _descriptor: ByteLease,
}

impl TlsCounters {
    pub(super) fn new(descriptor: ByteLease) -> Self {
        Self {
            work: ObservedBytes::default(),
            retained: ObservedBytes::default(),
            refused_work: Refusals::default(),
            refused_identity: Refusals::default(),
            refused_signer: Refusals::default(),
            refused_encoded: Refusals::default(),
            refused_decoded: Refusals::default(),
            refused_block_policy: Refusals::default(),
            _descriptor: descriptor,
        }
    }

    pub(super) fn reserve_work(&self, budget: &ByteBudget, bytes: usize) -> Option<ByteLease> {
        self.work.reserve(budget, bytes, &self.refused_work)
    }

    pub(super) fn reserve_identity(&self, budget: &ByteBudget, bytes: usize) -> Option<ByteLease> {
        self.retained.reserve(budget, bytes, &self.refused_identity)
    }

    pub(super) fn reserve_signer(&self, budget: &ByteBudget, bytes: usize) -> Option<ByteLease> {
        self.retained.reserve(budget, bytes, &self.refused_signer)
    }

    pub(super) fn record_material_failure(&self, error: &Error) {
        match error {
            Error::PemEncodedLimit | Error::Material(PemError::InputLimit) => {
                self.refused_encoded.add()
            }
            Error::Material(PemError::DecodedLimit) => self.refused_decoded.add(),
            Error::Material(PemError::BlockLimit) => self.refused_block_policy.add(),
            Error::IdentityCapacity => self.refused_identity.add(),
            _ => {}
        }
    }
}

/// Only the original numeric domains and their lifecycle signals cross into the Gateway.
pub(super) struct TlsQuota {
    owner_id: Uuid,
    mode: WebTlsQuotaMode,
    policy: WebTlsQuotaPolicy,
    work: ByteBudget,
    retained: ByteBudget,
    stop: Cancellation,
    process: Cancellation,
    active: Mutex<Option<(IdentityObservation, WebTlsPemFootprint)>>,
    pub(super) counters: Arc<TlsCounters>,
    _descriptor: ByteLease,
}

impl TlsQuota {
    pub(super) fn new(
        mode: WebTlsQuotaMode,
        policy: WebTlsQuotaPolicy,
        work: ByteBudget,
        retained: ByteBudget,
        stop: Cancellation,
        process: Cancellation,
        descriptors: (ByteLease, ByteLease),
    ) -> Self {
        Self {
            owner_id: Uuid::new_v4(),
            mode,
            policy,
            work,
            retained,
            stop,
            process,
            active: Mutex::new(None),
            counters: Arc::new(TlsCounters::new(descriptors.1)),
            _descriptor: descriptors.0,
        }
    }

    /// Publish the numeric witness under the same monitor lock as the real generation switch.
    pub(super) fn install(
        &self,
        identity: IdentityObservation,
        install: impl FnOnce(),
    ) -> Result<()> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| Error::Invalid("TLS quota witness poisoned"))?;
        install();
        let peak = active.map_or(identity.footprint, |(_, peak)| {
            peak.merge(identity.footprint)
        });
        *active = Some((identity, peak));
        Ok(())
    }

    /// Inspect the expiry published in the same critical section as the live resolver.
    #[cfg(test)]
    pub(super) fn installed_expiry(&self) -> Option<i64> {
        self.active
            .lock()
            .ok()?
            .as_ref()
            .map(|(generation, _)| generation.expires)
    }
}

impl WebTlsQuotaSource for TlsQuota {
    fn sample_tls(&self) -> Option<WebTlsQuotaSnapshot> {
        let (active, peak) = (*self.active.lock().ok()?)?;
        let sampled_at = Utc::now();
        let accepting = !self.stop.is_cancelled()
            && !self.process.is_cancelled()
            && sampled_at.timestamp() >= active.starts
            && sampled_at.timestamp() < active.expires;
        let policy_revision = QuotaAmount(1);
        let work = &self.counters.work;
        let retained = &self.counters.retained;
        Some(WebTlsQuotaSnapshot {
            pem: WebTlsPemQuotaSnapshot {
                owner_id: self.owner_id,
                policy_revision,
                sampled_at,
                accepting,
                mode: self.mode,
                footprint: active.footprint,
                peak,
                max_encoded_bytes: self.policy.pem.max_encoded_bytes.into(),
                max_der_block_bytes: self.policy.pem.max_der_block_bytes.into(),
                max_der_total_bytes: self.policy.pem.max_der_total_bytes.into(),
                max_certificates: self.policy.pem.max_certificates.into(),
                refused_encoded: self.counters.refused_encoded.sample(),
                refused_decoded: self.counters.refused_decoded.sample(),
                refused_block_policy: self.counters.refused_block_policy.sample(),
            },
            work: WebTlsWorkQuotaSnapshot {
                owner_id: self.owner_id,
                policy_revision,
                sampled_at,
                accepting,
                work_backing: work.sample(&self.work),
                retained_backing: retained.sample(&self.retained),
                retained_control_bytes: ByteBudget::control_bytes().ok()?.into(),
                max_work_bytes: self.policy.work.max_work_bytes.into(),
                identity_bytes: self.policy.work.identity_bytes.into(),
                signer_bytes: self.policy.work.signer_bytes.into(),
                effective_signer_bytes: active.signer_bytes.into(),
                refused_work: self.counters.refused_work.sample(),
                refused_identity: self.counters.refused_identity.sample(),
                refused_signer: self.counters.refused_signer.sample(),
            },
        })
    }
}
