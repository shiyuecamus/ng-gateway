//! Original material permits and coherent observations across their retained lifetimes.

use chrono::Utc;
use ng_gateway_error::{material::MaterialError, NGError, NGResult};
use ng_gateway_models::{
    domain::resource_quota::{
        southward_materials::SouthwardMaterialQuotaSnapshot, QuotaAmount, QuotaUsage,
    },
    settings::SouthwardMaterialQuotaLimits,
};
use parking_lot::Mutex;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

/// Compilation and verification still contend for the same original worker domain.
pub(super) enum MaterialWork {
    Compile,
    Verify,
}

pub(crate) struct MaterialQuotaOwner {
    owner_id: Uuid,
    limits: SouthwardMaterialQuotaLimits,
    compilations: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    observed: Mutex<Observed>,
}

#[derive(Default)]
struct Observed {
    compile_peak: usize,
    bytes_peak: usize,
    refused_compilation: u64,
    refused_verification: u64,
    refused_bytes: u64,
}

impl MaterialQuotaOwner {
    pub(super) fn new(limits: SouthwardMaterialQuotaLimits) -> NGResult<Self> {
        limits.validate()?;
        Ok(Self {
            owner_id: Uuid::new_v4(),
            limits,
            compilations: Arc::new(Semaphore::new(limits.max_compiling)),
            bytes: Arc::new(Semaphore::new(limits.max_bytes)),
            observed: Mutex::new(Observed::default()),
        })
    }

    pub(super) fn reserve_work(owner: &Arc<Self>, work: MaterialWork) -> NGResult<MaterialPermit> {
        let mut observed = owner.observed.lock();
        let permit = Arc::clone(&owner.compilations)
            .try_acquire_owned()
            .map_err(|_| {
                let (rejections, label) = match work {
                    MaterialWork::Compile => {
                        (&mut observed.refused_compilation, "material compilation")
                    }
                    MaterialWork::Verify => {
                        (&mut observed.refused_verification, "material verification")
                    }
                };
                *rejections = rejections.saturating_add(1);
                NGError::Material(MaterialError::Capacity(label.into()))
            })?;
        let used = owner.limits.max_compiling - owner.compilations.available_permits();
        observed.compile_peak = observed.compile_peak.max(used);
        Ok(MaterialPermit {
            owner: Arc::clone(owner),
            permit: Some(permit),
        })
    }

    pub(super) fn reserve_bytes(owner: &Arc<Self>, bytes: usize) -> NGResult<MaterialPermit> {
        let count = u32::try_from(bytes).map_err(|_| {
            NGError::ConfigurationError("material byte reservation overflow".into())
        })?;
        let mut observed = owner.observed.lock();
        let permit = Arc::clone(&owner.bytes)
            .try_acquire_many_owned(count)
            .map_err(|_| {
                observed.refused_bytes = observed.refused_bytes.saturating_add(1);
                NGError::Material(MaterialError::Capacity("retained material bytes".into()))
            })?;
        let used = owner.limits.max_bytes - owner.bytes.available_permits();
        observed.bytes_peak = observed.bytes_peak.max(used);
        Ok(MaterialPermit {
            owner: Arc::clone(owner),
            permit: Some(permit),
        })
    }

    /// Use the original pre-transaction allowance in both execution and readback.
    pub(crate) fn prepare_timeout_ms(&self) -> u64 {
        self.limits.prepare_timeout_ms
    }

    pub(crate) fn snapshot(&self, accepting: bool) -> SouthwardMaterialQuotaSnapshot {
        let observed = self.observed.lock();
        let usage = |limit: usize, available: usize, peak: usize| QuotaUsage {
            limit: limit.into(),
            used: (limit - available).into(),
            peak: peak.into(),
            available: available.into(),
        };
        SouthwardMaterialQuotaSnapshot {
            owner_id: self.owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: Utc::now(),
            accepting,
            compilations: usage(
                self.limits.max_compiling,
                self.compilations.available_permits(),
                observed.compile_peak,
            ),
            bytes: usage(
                self.limits.max_bytes,
                self.bytes.available_permits(),
                observed.bytes_peak,
            ),
            prepare_timeout_ms: QuotaAmount(self.prepare_timeout_ms()),
            refused_compilation: QuotaAmount(observed.refused_compilation),
            refused_verification: QuotaAmount(observed.refused_verification),
            refused_bytes: QuotaAmount(observed.refused_bytes),
        }
    }
}

/// Keep the original semaphore token through real native or immutable material ownership.
pub(super) struct MaterialPermit {
    owner: Arc<MaterialQuotaOwner>,
    permit: Option<OwnedSemaphorePermit>,
}

impl MaterialPermit {
    /// Moving part of an existing reservation leaves its original total unchanged.
    pub(super) fn split(&mut self, amount: usize) -> Option<Self> {
        let permit = self.permit.as_mut()?.split(amount)?;
        Some(Self {
            owner: Arc::clone(&self.owner),
            permit: Some(permit),
        })
    }
}

impl Drop for MaterialPermit {
    fn drop(&mut self) {
        // Sampling and accepted acquisition observe the same real release.
        let _observation = self.owner.observed.lock();
        drop(self.permit.take());
    }
}
