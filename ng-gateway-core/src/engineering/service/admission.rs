//! Output credits and quota accounting through the last encoded alias.

use super::EngineeringService;
use crate::engineering::{
    mapping::Mapper,
    quota_meter::{EngineeringPermit, EngineeringQuotaMeter, Lane},
};
use bytes::Bytes;
use ng_gateway_domain::{
    domain::{
        engineering::MappingRequest,
        resource_quota::{
            engineering_admission::EngineeringAdmissionQuotaSnapshot,
            engineering_validator::EngineeringValidatorQuotaSnapshot, QuotaAmount, QuotaUsage,
        },
    },
    error::{engineering::EngineeringError, NGError, NGResult},
    ports::engineering::EngineeringBodyReservation,
};
use ng_gateway_runtime::{admission::output::Buffer as OutputBuffer, allocation::BackingOwner};
use std::{
    sync::{atomic::Ordering, Arc},
    time::SystemTime,
};
use tokio::sync::Semaphore;

/// Retained encoded payload capacity remains reserved until its final data alias.
pub(super) struct PageReservation {
    permit: EngineeringPermit,
    capacity: usize,
}
impl PageReservation {
    pub(super) fn pool_capacity(payload: usize, jobs: usize) -> Result<usize, EngineeringError> {
        payload
            .checked_mul(jobs)
            .filter(|bytes| *bytes <= Semaphore::MAX_PERMITS)
            .ok_or(EngineeringError::Capacity(
                "retained output pool layout overflow",
            ))
    }
    pub(super) fn new(
        outputs: &Arc<Semaphore>,
        capacity: usize,
        resource: &'static str,
    ) -> Result<Self, EngineeringError> {
        let total = u32::try_from(capacity)
            .ok()
            .ok_or(EngineeringError::Capacity(resource))?;
        let permit = Arc::clone(outputs)
            .try_acquire_many_owned(total)
            .map_err(|_| EngineeringError::Capacity(resource))?;
        Ok(Self {
            permit: EngineeringPermit::unobserved(permit),
            capacity,
        })
    }

    /// Acquire the original permit and report its measured charge through final response ownership.
    fn observed(
        meter: &Arc<EngineeringQuotaMeter>,
        pool: &Arc<Semaphore>,
        lane: Lane,
        capacity: usize,
        resource: &'static str,
    ) -> Result<Self, EngineeringError> {
        let count = u32::try_from(capacity).map_err(|_| EngineeringError::Capacity(resource))?;
        let permit = meter
            .reserve(pool, lane, count)
            .ok_or(EngineeringError::Capacity(resource))?;
        Ok(Self { permit, capacity })
    }
}
impl EngineeringBodyReservation for PageReservation {
    fn capacity(&self) -> usize {
        self.capacity
    }
    fn into_body(mut self: Box<Self>, bytes: OutputBuffer) -> NGResult<Bytes> {
        let retained = bytes.as_ref().len();
        let excess =
            self.permit
                .num_permits()
                .checked_sub(retained)
                .ok_or(EngineeringError::Capacity(
                    "encoded engineering response bytes",
                ))?;
        let released = self.permit.split(excess).ok_or_else(|| {
            NGError::InvalidStateError("engineering output reservation cannot be split".into())
        })?;
        drop(released);
        Ok(Bytes::from_owner(BackingOwner::new(bytes, self.permit)))
    }
}

impl EngineeringService {
    /// Observe real retained slots and model byte reservations without starting an engineering job.
    pub(crate) fn quota_snapshot(&self) -> NGResult<EngineeringAdmissionQuotaSnapshot> {
        let counts = self.quota.snapshot();
        let cache = self.cache.lock().map_err(|_| NGError::ServiceUnavailable)?;
        let mapping_pool = PageReservation::pool_capacity(
            self.settings.max_mapping_bytes,
            self.settings.max_jobs,
        )?;
        let asset_usage = counts
            .stored_assets
            .sample(self.settings.max_assets, self.settings.max_asset_bytes);
        Ok(EngineeringAdmissionQuotaSnapshot {
            owner_id: self.quota.owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: SystemTime::now().into(),
            accepting: !self.stopping.load(Ordering::Acquire),
            jobs: counts.jobs.usage(self.settings.max_jobs),
            cached_models: QuotaUsage {
                limit: self.settings.max_cached_models.into(),
                used: cache.entries.len().into(),
                peak: cache.peak_entries.into(),
                available: self
                    .settings
                    .max_cached_models
                    .saturating_sub(cache.entries.len())
                    .into(),
            },
            model_bytes: counts.model_bytes.usage(self.settings.model_pool_bytes),
            max_model_bytes: self.settings.max_model_bytes.into(),
            max_source_work: self.settings.max_source_work.into(),
            max_source_bytes: self.settings.max_source_bytes.into(),
            cache_evictions: QuotaAmount(cache.evictions),
            refused_jobs: QuotaAmount(counts.refused_jobs),
            refused_model_pool: QuotaAmount(counts.refused_model_pool),
            refused_model_envelope: QuotaAmount(counts.refused_model_envelope),
            refused_nsd_source_work: QuotaAmount(counts.refused_nsd_source_work),
            max_preview_page: self.settings.max_preview_page.into(),
            max_browse_bytes: self.settings.max_browse_bytes.into(),
            page_output_bytes: counts
                .page_output_bytes
                .usage(PageReservation::pool_capacity(
                    self.settings.max_browse_bytes,
                    self.settings.max_jobs,
                )?),
            refused_page_output_bytes: QuotaAmount(counts.refused_page_output_bytes),
            refused_page_items: QuotaAmount(counts.refused_page_items),
            max_mapping_points: self.settings.max_mapping_points.into(),
            max_mapping_bytes: self.settings.max_mapping_bytes.into(),
            mapping_output_bytes: counts.mapping_output_bytes.usage(mapping_pool),
            publication_snapshot_bytes: counts.publication_snapshot_bytes.usage(mapping_pool),
            refused_mapping_items: QuotaAmount(counts.refused_mapping_items),
            refused_mapping_output: QuotaAmount(counts.refused_mapping_output),
            refused_publication_snapshot: QuotaAmount(counts.refused_publication_snapshot),
            max_input_bytes: self.settings.max_input_bytes.into(),
            max_assets: self.settings.max_assets.into(),
            max_asset_bytes: QuotaAmount(self.settings.max_asset_bytes),
            asset_store_available: self.assets.is_some() && !self.stopping.load(Ordering::Acquire),
            stored_assets: asset_usage.map(|(count, _)| count),
            stored_asset_bytes: asset_usage.map(|(_, bytes)| bytes),
            refused_asset_file_size: QuotaAmount(counts.refused_asset_file_size),
            refused_asset_count: QuotaAmount(counts.refused_asset_count),
            refused_asset_bytes: QuotaAmount(counts.refused_asset_bytes),
            max_comparison_items: self.settings.max_comparison_items.into(),
            max_comparison_bytes: self.settings.max_comparison_bytes.into(),
            max_comparison_work: self.settings.max_comparison_work.into(),
            refused_comparison_descriptors: QuotaAmount(counts.refused_comparison_descriptors),
            refused_comparison_scratch: QuotaAmount(counts.refused_comparison_scratch),
            refused_comparison_work: QuotaAmount(counts.refused_comparison_work),
        })
    }

    /// Keep the recovery witness available even when the native boot probe failed.
    pub(crate) fn validator_quota_snapshot(&self) -> EngineeringValidatorQuotaSnapshot {
        let counts = self.quota.snapshot();
        let accepting = !self.stopping.load(Ordering::Acquire);
        EngineeringValidatorQuotaSnapshot {
            owner_id: self.quota.owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: SystemTime::now().into(),
            accepting,
            validator_ready: accepting
                && self.validator.is_some()
                && self.unavailable_reason().is_none(),
            request_timeout_ms: QuotaAmount(self.settings.request_timeout_ms),
            validator_timeout_ms: QuotaAmount(self.settings.validator_timeout_ms),
            max_diagnostic_bytes: self.settings.max_diagnostic_bytes.into(),
            validator_heap_bytes: QuotaAmount(self.settings.validator_heap_bytes),
            #[cfg(target_os = "linux")]
            validator_address_space_bytes: QuotaAmount(self.settings.validator_address_space_bytes),
            #[cfg(not(target_os = "linux"))]
            validator_address_space_bytes: None,
            refused_validator_heap: QuotaAmount(counts.refused_validator_heap),
            refused_validator_native_memory: QuotaAmount(counts.refused_validator_native_memory),
            refused_validator_diagnostics: QuotaAmount(counts.refused_validator_diagnostics),
            refused_validator_deadlines: QuotaAmount(counts.refused_validator_deadlines),
        }
    }

    /// Record only refusals that reach the original installed page-item ceiling.
    pub(super) fn observe_page_item_refusal(&self, requested: usize) {
        if requested > self.settings.max_preview_page {
            self.quota.refuse_page_items();
        }
    }

    /// Admission stays attached to every returned page until its last encoded body owner.
    pub(super) fn reserve_page(&self) -> Result<PageReservation, EngineeringError> {
        PageReservation::observed(
            &self.quota,
            &self.page_outputs,
            Lane::Page,
            self.settings.max_browse_bytes,
            "retained engineering page bytes",
        )
    }

    /// An output remains charged through both standalone mapping and publication consumers.
    pub(super) fn reserve_mapping_output(&self) -> Result<PageReservation, EngineeringError> {
        PageReservation::observed(
            &self.quota,
            &self.mapping_outputs,
            Lane::MappingOutput,
            self.settings.max_mapping_bytes,
            "retained engineering mapping bytes",
        )
    }

    /// Preserve the original validator's exact error and record its installed count refusal.
    pub(super) fn validate_mapping(
        &self,
        request: &MappingRequest,
    ) -> Result<(), EngineeringError> {
        Mapper::validate(request, self.settings.max_mapping_points)
            .map(|_| ())
            .inspect_err(|_| {
                self.observe_mapping_item_refusal(request.points.len().max(request.reports.len()));
            })
    }

    /// Count only requests that exceed the installed mapping item limit.
    pub(super) fn observe_mapping_item_refusal(&self, requested: usize) {
        if requested > self.settings.max_mapping_points {
            self.quota.refuse_mapping_items();
        }
    }
}
