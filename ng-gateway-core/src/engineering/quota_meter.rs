//! Observations taken from the original engineering job and model permits.

use ng_gateway_domain::domain::resource_quota::{QuotaAmount, QuotaUsage};
use parking_lot::Mutex;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(super) enum Lane {
    Job,
    Model,
    Page,
    MappingOutput,
    PublicationSnapshot,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Charge {
    used: usize,
    peak: usize,
}

impl Charge {
    pub(super) fn usage(self, limit: usize) -> QuotaUsage {
        QuotaUsage {
            limit: limit.into(),
            used: self.used.into(),
            peak: self.peak.into(),
            available: limit.saturating_sub(self.used).into(),
        }
    }
}

/// Logical durable charges from the same original catalog observation.
#[derive(Clone, Copy, Default)]
pub(super) struct AssetUsage {
    current: Option<(u64, u64)>,
    peak_count: u64,
    peak_bytes: u64,
}

impl AssetUsage {
    fn update(&mut self, count: u64, bytes: u64) {
        self.current = Some((count, bytes));
        self.peak_count = self.peak_count.max(count);
        self.peak_bytes = self.peak_bytes.max(bytes);
    }

    pub(super) fn sample(
        self,
        limit_count: usize,
        limit_bytes: u64,
    ) -> Option<(QuotaUsage, QuotaUsage)> {
        let (count, bytes) = self.current?;
        let usage = |limit: u64, used, peak| QuotaUsage {
            limit: QuotaAmount(limit),
            used: QuotaAmount(used),
            peak: QuotaAmount(peak),
            available: QuotaAmount(limit.saturating_sub(used)),
        };
        Some((
            usage(limit_count as u64, count, self.peak_count),
            usage(limit_bytes, bytes, self.peak_bytes),
        ))
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct EngineeringQuotaCounts {
    pub(super) jobs: Charge,
    pub(super) model_bytes: Charge,
    pub(super) page_output_bytes: Charge,
    pub(super) mapping_output_bytes: Charge,
    pub(super) publication_snapshot_bytes: Charge,
    pub(super) stored_assets: AssetUsage,
    pub(super) refused_jobs: u64,
    pub(super) refused_model_pool: u64,
    pub(super) refused_model_envelope: u64,
    pub(super) refused_nsd_source_work: u64,
    pub(super) refused_page_output_bytes: u64,
    pub(super) refused_page_items: u64,
    pub(super) refused_mapping_items: u64,
    pub(super) refused_mapping_output: u64,
    pub(super) refused_publication_snapshot: u64,
    pub(super) refused_asset_file_size: u64,
    pub(super) refused_asset_count: u64,
    pub(super) refused_asset_bytes: u64,
    pub(super) refused_comparison_descriptors: u64,
    pub(super) refused_comparison_scratch: u64,
    pub(super) refused_comparison_work: u64,
    pub(super) refused_validator_heap: u64,
    pub(super) refused_validator_native_memory: u64,
    pub(super) refused_validator_diagnostics: u64,
    pub(super) refused_validator_deadlines: u64,
}

/// The three original per-comparison limits that produce independent diagnostics.
#[derive(Clone, Copy)]
pub(super) enum ComparisonRefusal {
    Descriptors,
    ScratchBytes,
    Work,
}

/// First authoritative refusal selected by the actual validator process owner.
pub(super) enum ValidatorRefusal {
    Heap,
    NativeMemory,
    Diagnostics,
    Deadline,
}

impl EngineeringQuotaCounts {
    fn charge(&mut self, lane: Lane) -> &mut Charge {
        match lane {
            Lane::Job => &mut self.jobs,
            Lane::Model => &mut self.model_bytes,
            Lane::Page => &mut self.page_output_bytes,
            Lane::MappingOutput => &mut self.mapping_output_bytes,
            Lane::PublicationSnapshot => &mut self.publication_snapshot_bytes,
        }
    }

    fn refuse_reservation(&mut self, lane: Lane) {
        let counter = match lane {
            Lane::Page => &mut self.refused_page_output_bytes,
            Lane::MappingOutput => &mut self.refused_mapping_output,
            Lane::PublicationSnapshot => &mut self.refused_publication_snapshot,
            Lane::Job | Lane::Model => return,
        };
        *counter = counter.saturating_add(1);
    }
}

/// The original accounting follows each actual permit through blocking work and its result.
pub(super) struct EngineeringQuotaMeter {
    pub(super) owner_id: Uuid,
    counts: Mutex<EngineeringQuotaCounts>,
}

impl EngineeringQuotaMeter {
    pub(super) fn new() -> Self {
        Self {
            owner_id: Uuid::new_v4(),
            counts: Mutex::new(EngineeringQuotaCounts::default()),
        }
    }

    pub(super) fn reserve(
        self: &Arc<Self>,
        original: &Arc<Semaphore>,
        lane: Lane,
        permits: u32,
    ) -> Option<EngineeringPermit> {
        let mut observed = self.counts.lock();
        let Ok(permit) = Arc::clone(original).try_acquire_many_owned(permits) else {
            observed.refuse_reservation(lane);
            return None;
        };
        let charge = observed.charge(lane);
        charge.used += permit.num_permits();
        charge.peak = charge.peak.max(charge.used);
        Some(EngineeringPermit {
            permit: Some(permit),
            charge: Some((Arc::clone(self), lane)),
        })
    }

    pub(super) fn refuse_job(&self) {
        let mut counts = self.counts.lock();
        counts.refused_jobs = counts.refused_jobs.saturating_add(1);
    }

    pub(super) fn refuse_validator(&self, reason: ValidatorRefusal) {
        let mut counts = self.counts.lock();
        let count = match reason {
            ValidatorRefusal::Heap => &mut counts.refused_validator_heap,
            ValidatorRefusal::NativeMemory => &mut counts.refused_validator_native_memory,
            ValidatorRefusal::Diagnostics => &mut counts.refused_validator_diagnostics,
            ValidatorRefusal::Deadline => &mut counts.refused_validator_deadlines,
        };
        *count = count.saturating_add(1);
    }

    pub(super) fn refuse_model_pool(&self) {
        let mut counts = self.counts.lock();
        counts.refused_model_pool = counts.refused_model_pool.saturating_add(1);
    }

    pub(super) fn refuse_model_envelope(&self) {
        let mut counts = self.counts.lock();
        counts.refused_model_envelope = counts.refused_model_envelope.saturating_add(1);
    }

    pub(super) fn refuse_nsd_source_work(&self) {
        let mut counts = self.counts.lock();
        counts.refused_nsd_source_work = counts.refused_nsd_source_work.saturating_add(1);
    }

    pub(super) fn refuse_page_items(&self) {
        let mut counts = self.counts.lock();
        counts.refused_page_items = counts.refused_page_items.saturating_add(1);
    }

    pub(super) fn refuse_mapping_items(&self) {
        let mut counts = self.counts.lock();
        counts.refused_mapping_items = counts.refused_mapping_items.saturating_add(1);
    }

    /// Keep the exact durable count and bytes selected by the original writer.
    pub(super) fn observe_assets(&self, count: u64, bytes: u64) {
        self.counts.lock().stored_assets.update(count, bytes);
    }

    /// A catalog I/O or commit uncertainty withdraws the current measurement.
    pub(super) fn invalidate_asset_observation(&self) {
        self.counts.lock().stored_assets.current = None;
    }

    pub(super) fn asset_observation_available(&self) -> bool {
        self.counts.lock().stored_assets.current.is_some()
    }

    pub(super) fn refuse_asset_file_size(&self) {
        let mut counts = self.counts.lock();
        counts.refused_asset_file_size = counts.refused_asset_file_size.saturating_add(1);
    }

    pub(super) fn refuse_asset_count(&self) {
        let mut counts = self.counts.lock();
        counts.refused_asset_count = counts.refused_asset_count.saturating_add(1);
    }

    pub(super) fn refuse_asset_bytes(&self) {
        let mut counts = self.counts.lock();
        counts.refused_asset_bytes = counts.refused_asset_bytes.saturating_add(1);
    }

    /// Only explicit per-job comparison admission failures reach this meter.
    pub(super) fn refuse_comparison(&self, reason: ComparisonRefusal) {
        let mut counts = self.counts.lock();
        let value = match reason {
            ComparisonRefusal::Descriptors => &mut counts.refused_comparison_descriptors,
            ComparisonRefusal::ScratchBytes => &mut counts.refused_comparison_scratch,
            ComparisonRefusal::Work => &mut counts.refused_comparison_work,
        };
        *value = value.saturating_add(1);
    }

    pub(super) fn snapshot(&self) -> EngineeringQuotaCounts {
        *self.counts.lock()
    }
}

/// Splitting an original reservation keeps the same charge through the new owner.
pub(super) struct EngineeringPermit {
    permit: Option<OwnedSemaphorePermit>,
    charge: Option<(Arc<EngineeringQuotaMeter>, Lane)>,
}

impl EngineeringPermit {
    /// Retain an existing output permit whose pool has no live measurement.
    pub(super) fn unobserved(permit: OwnedSemaphorePermit) -> Self {
        Self {
            permit: Some(permit),
            charge: None,
        }
    }

    pub(super) fn num_permits(&self) -> usize {
        self.permit
            .as_ref()
            .map_or(0, OwnedSemaphorePermit::num_permits)
    }

    pub(super) fn split(&mut self, permits: usize) -> Option<Self> {
        let permit = self.permit.as_mut()?.split(permits)?;
        Some(Self {
            permit: Some(permit),
            charge: self
                .charge
                .as_ref()
                .map(|(meter, lane)| (Arc::clone(meter), *lane)),
        })
    }
}

impl Drop for EngineeringPermit {
    fn drop(&mut self) {
        let Some((meter, lane)) = &self.charge else {
            return;
        };
        if let Some(permit) = self.permit.take() {
            let mut counts = meter.counts.lock();
            counts.charge(*lane).used -= permit.num_permits();
            drop(permit);
        }
    }
}

/// Job retirement still waits on the original semaphore; the shutdown sentinel is not a job.
pub(super) struct EngineeringJobQuota {
    pub(super) semaphore: Arc<Semaphore>,
    meter: Arc<EngineeringQuotaMeter>,
}

impl EngineeringJobQuota {
    pub(super) fn new(limit: usize, meter: &Arc<EngineeringQuotaMeter>) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(limit)),
            meter: Arc::clone(meter),
        }
    }

    pub(super) fn reserve(&self) -> Option<EngineeringPermit> {
        let permit = self.meter.reserve(&self.semaphore, Lane::Job, 1);
        if permit.is_none() {
            self.meter.refuse_job();
        }
        permit
    }

    #[cfg(test)]
    pub(super) fn available_permits(&self) -> usize {
        self.semaphore.available_permits()
    }
}
