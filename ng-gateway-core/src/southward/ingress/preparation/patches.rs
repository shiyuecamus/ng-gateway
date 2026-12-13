//! Direct, admitted partial-report projection into the dense channel state store.

use super::{
    array_bytes, reserve_exact, sample_bytes, validate_sample, ChannelSampleIngress,
    PreparedBatches, Staging,
};
use crate::southward::{
    internal::snapshot_now_ms,
    state::{ChannelStateStore, StagedSlotUpdate},
    SouthwardRuntime,
};
use ng_gateway_models::sample::{time::SourceTimeStatus, Freshness, PointSample, SampleUpdateKind};
use ng_gateway_sdk::{
    ingress::{IngressError, IngressGeneration, PointPatch, SourceTimeUpdate},
    southward::types::Status,
};
use std::sync::Arc;

/// Validation failures and lost established observations have different freshness authority.
pub(in crate::southward::ingress) struct PatchFailure {
    pub(in crate::southward::ingress) cause: IngressError,
    pub(in crate::southward::ingress) invalidate: bool,
}

impl PatchFailure {
    fn preflight(cause: IngressError) -> Self {
        Self {
            cause,
            invalidate: false,
        }
    }

    fn projection(cause: IngressError) -> Self {
        Self {
            cause,
            invalidate: true,
        }
    }
}

struct Target<'a> {
    patch: &'a PointPatch,
    local_slot: u32,
    local_device_idx: u32,
}

impl PreparedBatches<'static> {
    /// Construct final slot updates directly from partial `PointPatch` reports without
    /// intermediate hash maps or northward envelope allocations.
    pub(in crate::southward::ingress) fn from_patches(
        ingress: &ChannelSampleIngress,
        runtime: &SouthwardRuntime,
        store: &ChannelStateStore,
        generation: IngressGeneration,
        patches: &[PointPatch],
    ) -> Result<Self, PatchFailure> {
        let limit = runtime.pending_ingress.host().limit();
        let exhausted = || IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            limit,
        };
        let version = store.load_full();
        if patches.len() > version.topology.point_count() {
            return Err(PatchFailure::projection(IngressError::BudgetExceeded {
                scope: "partial observation batch",
                limit,
            }));
        }

        let route_bytes =
            array_bytes::<Target<'_>>(patches.len(), limit).map_err(PatchFailure::projection)?;
        let lease = runtime
            .pending_ingress
            .host()
            .reserve(route_bytes)
            .ok_or_else(|| PatchFailure::projection(exhausted()))?;
        let mut owner = Self {
            updates: Vec::new(),
            device_count: 0,
            staging: Staging::Owned(lease),
        };

        let mut targets = Vec::new();
        reserve_exact(&mut targets, patches.len(), limit).map_err(PatchFailure::projection)?;

        for patch in patches {
            if patch.value.is_none()
                && patch.source_quality.is_none()
                && patch.source_time.is_none()
            {
                return Err(PatchFailure::preflight(IngressError::InvalidSample {
                    point_id: patch.point_id,
                    reason: "partial observation carries no source field",
                }));
            }
            let meta = version
                .topology
                .point_by_id(patch.point_id)
                .filter(|_| {
                    runtime
                        .index
                        .point_entries_by_id
                        .contains_key(&patch.point_id)
                })
                .ok_or_else(|| {
                    PatchFailure::preflight(IngressError::UnregisteredPoint {
                        point_id: patch.point_id,
                    })
                })?;
            if meta.channel_id != ingress.channel_id
                || meta.device_id != patch.device_id
                || meta.point_key.as_ref() != patch.point_key.as_ref()
            {
                return Err(PatchFailure::preflight(IngressError::InvalidSample {
                    point_id: patch.point_id,
                    reason: "partial observation differs from registered point",
                }));
            }
            if patch.origin.config_epoch != Some(generation.config_epoch)
                || patch.origin.session_epoch != Some(generation.session_epoch)
                || patch.origin.source_id.is_none()
                || patch.origin.source_epoch.is_none()
            {
                return Err(PatchFailure::preflight(IngressError::ObsoleteGeneration));
            }
            targets.push(Target {
                patch,
                local_slot: meta.local_slot,
                local_device_idx: meta.local_device_idx,
            });
        }

        targets.sort_unstable_by_key(|target| target.patch.point_id);
        if let Some(pair) = targets
            .windows(2)
            .find(|pair| pair[0].patch.point_id == pair[1].patch.point_id)
        {
            return Err(PatchFailure::preflight(IngressError::InvalidSample {
                point_id: pair[0].patch.point_id,
                reason: "duplicate point in partial observation batch",
            }));
        }
        targets.sort_unstable_by_key(|target| (target.patch.device_id, target.patch.point_id));

        let staged_bytes = array_bytes::<StagedSlotUpdate>(patches.len(), limit)
            .map_err(PatchFailure::projection)?;
        owner
            .staging
            .reserve(staged_bytes, limit)
            .map_err(PatchFailure::projection)?;
        reserve_exact(&mut owner.updates, patches.len(), limit)
            .map_err(PatchFailure::projection)?;

        let channel_limit = runtime.retained_state_quota.channel_limit();
        let max_sample_bytes = runtime.southward_cfg.ingress_max_sample_bytes();
        let now_ms = snapshot_now_ms();
        let mut batch_new_bytes = 0usize;
        let mut offset = 0usize;

        while offset < targets.len() {
            let device_id = targets[offset].patch.device_id;
            let end = offset
                + targets[offset..].partition_point(|target| target.patch.device_id == device_id);
            let enabled = runtime.index.devices.get(&device_id).is_some_and(|device| {
                device.config.channel_id() == ingress.channel_id && device.status == Status::Enabled
            });
            if !enabled {
                return Err(PatchFailure::preflight(IngressError::UnregisteredDevice {
                    device_id,
                }));
            }
            owner.device_count += 1;

            for target in &targets[offset..end] {
                let patch = target.patch;
                let view = version.slot_by_local(target.local_slot).ok_or_else(|| {
                    PatchFailure::preflight(IngressError::MissingBaseline {
                        point_id: patch.point_id,
                    })
                })?;
                let baseline_sample = view.to_point_sample();
                if baseline_sample.freshness != Freshness::Current
                    || baseline_sample.value.is_none()
                    || baseline_sample.origin != patch.origin
                {
                    return Err(PatchFailure::preflight(IngressError::MissingBaseline {
                        point_id: patch.point_id,
                    }));
                }
                let established_scope = view.slot.flags.scope();
                let mut merged = merge(&baseline_sample, patch);
                merged.point_key = Arc::clone(&view.meta.point_key);
                validate_sample(
                    &merged,
                    view.meta,
                    ingress.channel_id,
                    device_id,
                    established_scope,
                    generation,
                )
                .map_err(PatchFailure::projection)?;

                let new_logical_bytes = sample_bytes(&merged);
                if new_logical_bytes > max_sample_bytes {
                    return Err(PatchFailure::projection(IngressError::BudgetExceeded {
                        scope: "sample",
                        limit: max_sample_bytes,
                    }));
                }
                let (next_state, old_logical_bytes, semantic_changed) = store
                    .project_against_version(
                        &version,
                        target.local_slot,
                        established_scope,
                        &merged,
                        new_logical_bytes,
                        now_ms,
                    )
                    .map_err(PatchFailure::projection)?;

                batch_new_bytes = batch_new_bytes
                    .checked_add(new_logical_bytes)
                    .ok_or_else(|| PatchFailure::projection(IngressError::RevisionExhausted))?;
                if batch_new_bytes > channel_limit {
                    ingress.retained_budget.record_channel_refusal();
                    return Err(PatchFailure::projection(IngressError::BudgetExceeded {
                        scope: "channel",
                        limit: channel_limit,
                    }));
                }
                owner.updates.push(StagedSlotUpdate {
                    local_slot: target.local_slot,
                    local_device_idx: target.local_device_idx,
                    #[cfg(ng_measurement)]
                    point_id: patch.point_id,
                    next_state,
                    old_logical_bytes,
                    new_logical_bytes,
                    semantic_changed,
                });
            }
            offset = end;
        }
        Ok(owner)
    }
}

/// Preserve value/quality/clock provenance except for fields actually observed in `patch`.
fn merge(current: &PointSample, patch: &PointPatch) -> PointSample {
    let mut sample = current.clone();
    if patch
        .value
        .as_ref()
        .is_some_and(|value| !sample.has_same_value(Some(value)))
        && patch.source_time.is_none()
    {
        sample.source_time = None;
        sample.time_quality = None;
        sample.source_time_status = SourceTimeStatus::NotProvided;
    }
    if let Some(value) = &patch.value {
        sample.value_type = Some(value.data_type());
        sample.value = Some(value.clone());
    }
    if let Some(quality) = &patch.source_quality {
        sample.source_quality = quality.clone();
    }
    if let Some(update) = &patch.source_time {
        match update {
            SourceTimeUpdate::Provided(source) => {
                sample.source_time = Some(source.time);
                sample.source_time_status = SourceTimeStatus::Provided;
                sample.time_quality = source.quality.clone();
            }
            SourceTimeUpdate::Unavailable(status) => {
                sample.source_time = None;
                sample.source_time_status = *status;
                sample.time_quality = None;
            }
        }
    }
    sample.protocol_time = patch.protocol_time;
    sample.received_time = Some(patch.received_time);
    sample.state_changed_at = patch.received_time;
    sample.update_kind = SampleUpdateKind::Observation;
    sample
}
