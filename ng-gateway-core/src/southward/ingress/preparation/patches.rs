//! Direct, admitted partial-report projection into the dense channel state store.

use super::{
    array_bytes, reserve_exact, sample_bytes, validate_sample, ChannelSampleIngress,
    PreparationFailure, PreparedBatches, Staging,
};
use crate::southward::{
    internal::snapshot_now_ms,
    state::{directory::SlotMutation, ChannelStateStore, StagedSlotUpdate},
    SouthwardRuntime,
};
use ng_gateway_models::sample::{time::SourceTimeStatus, Freshness, PointSample, SampleUpdateKind};
use ng_gateway_runtime::allocation::Buffer;
use ng_gateway_sdk::{
    ingress::{IngressError, IngressGeneration, PointPatch, SourceTimeUpdate},
    southward::types::Status,
};
use std::sync::Arc;

impl PreparedBatches<'static> {
    /// Construct final slot updates directly from partial `PointPatch` reports without
    /// intermediate hash maps or northward envelope allocations.
    pub(in crate::southward::ingress) fn from_patches(
        ingress: &ChannelSampleIngress,
        runtime: &SouthwardRuntime,
        store: &ChannelStateStore,
        generation: IngressGeneration,
        patches: &[PointPatch],
    ) -> Result<Self, PreparationFailure> {
        let limit = runtime.pending_ingress.host().limit();
        let exhausted = || IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            limit,
        };
        store
            .repair_loss()
            .map_err(PreparationFailure::projection)?;
        let version = store.load();
        if patches.len() > version.topology.point_count() {
            return Err(PreparationFailure::projection(
                IngressError::BudgetExceeded {
                    scope: "partial observation batch",
                    limit,
                },
            ));
        }

        // Sort only the admitted slot identities. The observation consumer needs the
        // original patch order even when adjacent patches address different devices.
        let mut slots = Buffer::try_with_capacity(runtime.pending_ingress.host(), patches.len())
            .map_err(|_| PreparationFailure::projection(exhausted()))?;
        for patch in patches {
            if patch.value.is_none()
                && patch.source_quality.is_none()
                && patch.source_time.is_none()
            {
                return Err(PreparationFailure::preflight(IngressError::InvalidSample {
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
                    PreparationFailure::preflight(IngressError::UnregisteredPoint {
                        point_id: patch.point_id,
                    })
                })?;
            if meta.channel_id != ingress.channel_id
                || meta.device_id != patch.device_id
                || meta.point_key.as_ref() != patch.point_key.as_ref()
            {
                return Err(PreparationFailure::preflight(IngressError::InvalidSample {
                    point_id: patch.point_id,
                    reason: "partial observation differs from registered point",
                }));
            }
            if patch.origin.config_epoch != Some(generation.config_epoch)
                || patch.origin.session_epoch != Some(generation.session_epoch)
                || patch.origin.source_id.is_none()
                || patch.origin.source_epoch.is_none()
            {
                return Err(PreparationFailure::preflight(
                    IngressError::ObsoleteGeneration,
                ));
            }
            slots
                .try_push_with(|| meta.local_slot)
                .map_err(|_| PreparationFailure::projection(exhausted()))?;
        }
        if !slots.is_sorted() {
            slots.sort_unstable();
        }
        let mut previous = None;
        let mut device_count = 0;
        for group in slots.chunk_by(|a, b| a == b) {
            let meta = version
                .topology
                .point(group[0])
                .ok_or_else(|| PreparationFailure::preflight(IngressError::ObsoleteGeneration))?;
            if group.len() != 1 {
                return Err(PreparationFailure::preflight(IngressError::InvalidSample {
                    point_id: meta.point_id,
                    reason: "duplicate point in partial observation batch",
                }));
            }
            let device_id = meta.device_id;
            if previous != Some(device_id) {
                if !runtime.index.devices.get(&device_id).is_some_and(|device| {
                    device.config.channel_id() == ingress.channel_id
                        && device.status == Status::Enabled
                }) {
                    return Err(PreparationFailure::preflight(
                        IngressError::UnregisteredDevice { device_id },
                    ));
                }
                previous = Some(device_id);
                device_count += 1;
            }
        }
        drop(slots);
        let staged_bytes = array_bytes::<StagedSlotUpdate>(patches.len(), limit)
            .map_err(PreparationFailure::projection)?;
        let lease = runtime
            .pending_ingress
            .host()
            .reserve(staged_bytes)
            .ok_or_else(|| PreparationFailure::projection(exhausted()))?;
        let mut owner = Self {
            updates: Vec::new(),
            device_count,
            _staging: Staging::Owned { _lease: lease },
        };
        reserve_exact(&mut owner.updates, patches.len(), limit)
            .map_err(PreparationFailure::projection)?;

        let channel_limit = runtime.retained_state_quota.channel_limit();
        let max_sample_bytes = runtime.southward_cfg.ingress_max_sample_bytes();
        let now_ms = snapshot_now_ms();
        let mut batch_new_bytes = 0usize;
        for patch in patches {
            let device_id = patch.device_id;
            let view = version.slot_by_point_id(patch.point_id).ok_or_else(|| {
                PreparationFailure::preflight(IngressError::MissingBaseline {
                    point_id: patch.point_id,
                })
            })?;
            let baseline_sample = view.to_point_sample();
            if baseline_sample.freshness != Freshness::Current
                || baseline_sample.value.is_none()
                || baseline_sample.origin != patch.origin
            {
                return Err(PreparationFailure::preflight(
                    IngressError::MissingBaseline {
                        point_id: patch.point_id,
                    },
                ));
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
            .map_err(PreparationFailure::projection)?;

            super::validate_quality(&merged)?;
            let new_logical_bytes = sample_bytes(&merged);
            if new_logical_bytes > max_sample_bytes {
                return Err(PreparationFailure::projection(
                    IngressError::BudgetExceeded {
                        scope: "sample",
                        limit: max_sample_bytes,
                    },
                ));
            }
            let (next_state, old_logical_bytes, semantic_changed) = store
                .project_against_version(
                    &version,
                    view.meta.local_slot,
                    established_scope,
                    &merged,
                    new_logical_bytes,
                    now_ms,
                )
                .map_err(PreparationFailure::projection)?;

            batch_new_bytes = batch_new_bytes
                .checked_add(new_logical_bytes)
                .ok_or_else(|| PreparationFailure::projection(IngressError::RevisionExhausted))?;
            if batch_new_bytes > channel_limit {
                ingress.retained_budget.record_channel_refusal();
                return Err(PreparationFailure::projection(
                    IngressError::BudgetExceeded {
                        scope: "channel",
                        limit: channel_limit,
                    },
                ));
            }
            owner.updates.push(StagedSlotUpdate {
                mutation: SlotMutation {
                    local_slot: view.meta.local_slot,
                    state: next_state,
                },
                #[cfg(ng_measurement)]
                point_id: patch.point_id,
                old_logical_bytes,
                new_logical_bytes,
                semantic_changed,
            });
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
