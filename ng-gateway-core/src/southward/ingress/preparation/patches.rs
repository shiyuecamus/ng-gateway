//! Direct, admitted partial-report projection into the canonical snapshot owner.

use super::*;
use crate::southward::DeviceDataSnapshot;
use ng_gateway_models::sample::time::SourceTimeStatus;
use ng_gateway_sdk::ingress::{PointPatch, SourceTimeUpdate};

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

/// Borrowed patches and immutable metadata are measured before retaining this vector.
struct Target<'a> {
    patch: &'a PointPatch,
    meta: Arc<PointMeta>,
}

impl PreparedBatches<'static> {
    /// Construct final device batches directly, without an intermediate hash map,
    /// full sample collection or northward envelope allocation.
    pub(in crate::southward::ingress) fn from_patches(
        ingress: &ChannelSampleIngress,
        runtime: &SouthwardRuntime,
        generation: IngressGeneration,
        patches: &[PointPatch],
    ) -> Result<Self, PatchFailure> {
        let limit = runtime.pending_ingress.host().limit();
        let exhausted = || IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            limit,
        };
        if patches.len() > runtime.index.point_entries_by_id.len() {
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
            batches: Vec::new(),
            limit,
            copy_binary: true,
            staging: Staging::Owned(lease),
        };
        // Locals retire before owner on every error; it holds all simultaneous credit.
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
            let meta = runtime
                .index
                .point_entries_by_id
                .get(&patch.point_id)
                .map(|entry| Arc::clone(&entry.meta))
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
            targets.push(Target { patch, meta });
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
        let groups = targets
            .iter()
            .enumerate()
            .filter(|(index, target)| {
                *index == 0 || targets[*index - 1].patch.device_id != target.patch.device_id
            })
            .count();
        let additional = array_bytes::<PreparedBatch>(groups, limit)
            .and_then(|bytes| {
                bytes
                    .checked_add(array_bytes::<(SnapshotScope, PointSnapshotEntry, usize)>(
                        patches.len(),
                        limit,
                    )?)
                    .ok_or_else(exhausted)
            })
            .map_err(PatchFailure::projection)?;
        owner
            .staging
            .reserve(additional, limit)
            .map_err(PatchFailure::projection)?;
        reserve_exact(&mut owner.batches, groups, limit).map_err(PatchFailure::projection)?;
        let channel_limit = runtime.retained_state_quota.channel_limit();
        let mut offset = 0usize;
        while offset < targets.len() {
            let device_id = targets[offset].patch.device_id;
            let end = offset
                + targets[offset..].partition_point(|target| target.patch.device_id == device_id);
            let device = runtime
                .index
                .devices
                .get(&device_id)
                .filter(|device| {
                    device.config.channel_id() == ingress.channel_id
                        && device.status == Status::Enabled
                })
                .ok_or_else(|| {
                    PatchFailure::preflight(IngressError::UnregisteredDevice { device_id })
                })?;
            owner
                .reserve_name(device.config.device_name().len())
                .map_err(PatchFailure::projection)?;
            let name = device.config.device_name().to_owned();
            drop(device);
            let mut batch = PreparedBatch {
                device_id,
                device_name: name,
                staged: Vec::new(),
                old_bytes: 0,
                old_channel_bytes: 0,
                new_bytes: 0,
                changed_samples: 0,
            };
            reserve_exact(&mut batch.staged, end - offset, limit)
                .map_err(PatchFailure::projection)?;
            let snapshot = runtime.device_snapshots.get(&device_id).ok_or_else(|| {
                PatchFailure::preflight(IngressError::MissingBaseline {
                    point_id: targets[offset].patch.point_id,
                })
            })?;
            for target in &targets[offset..end] {
                let patch = target.patch;
                if !runtime
                    .index
                    .point_entries_by_id
                    .get(&patch.point_id)
                    .is_some_and(|entry| Arc::ptr_eq(&entry.meta, &target.meta))
                {
                    return Err(PatchFailure::preflight(IngressError::UnregisteredPoint {
                        point_id: patch.point_id,
                    }));
                }
                let (scope, current) =
                    baseline(&snapshot, patch.point_id).map_err(PatchFailure::preflight)?;
                if current.sample.freshness != Freshness::Current
                    || current.sample.value.is_none()
                    || current.sample.origin != patch.origin
                {
                    return Err(PatchFailure::preflight(IngressError::MissingBaseline {
                        point_id: patch.point_id,
                    }));
                }
                let value = patch.value.as_ref().or(current.sample.value.as_ref());
                owner
                    .reserve_clones(value, Some(current))
                    .map_err(PatchFailure::projection)?;
                let mut sample = merge(&current.sample, patch);
                sample.point_key = target.meta.point_key.clone().into();
                validate_sample(
                    &sample,
                    &target.meta,
                    ingress.channel_id,
                    device_id,
                    scope,
                    generation,
                )
                .map_err(PatchFailure::projection)?;
                let sample_limit = runtime.snapshot_gc.cfg.ingress_max_sample_bytes();
                if sample_bytes(&sample) > sample_limit {
                    return Err(PatchFailure::projection(IngressError::BudgetExceeded {
                        scope: "sample",
                        limit: sample_limit,
                    }));
                }
                let projected = owner
                    .stage_sample(ingress, generation, sample, Some(current))
                    .map_err(PatchFailure::projection)?;
                batch
                    .push_staged(scope, projected, channel_limit)
                    .map_err(PatchFailure::projection)?;
            }
            owner.batches.push(batch);
            offset = end;
        }
        Ok(owner)
    }
}

/// A partial observation remains in its established attribute namespace.
fn baseline(
    snapshot: &DeviceDataSnapshot,
    point_id: i32,
) -> Result<(SnapshotScope, &PointSnapshotEntry), IngressError> {
    let mut found = [
        (SnapshotScope::Telemetry, snapshot.telemetry.get(&point_id)),
        (
            SnapshotScope::ClientAttribute,
            snapshot.client_attributes.get(&point_id),
        ),
        (
            SnapshotScope::SharedAttribute,
            snapshot.shared_attributes.get(&point_id),
        ),
        (
            SnapshotScope::ServerAttribute,
            snapshot.server_attributes.get(&point_id),
        ),
    ]
    .into_iter()
    .filter_map(|(scope, entry)| entry.map(|entry| (scope, entry)));
    let first = found
        .next()
        .ok_or(IngressError::MissingBaseline { point_id })?;
    if found.next().is_some() {
        return Err(IngressError::InvalidSample {
            point_id,
            reason: "partial baseline exists in multiple namespaces",
        });
    }
    Ok(first)
}

/// Preserve value/quality/clock provenance except for fields actually observed.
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
