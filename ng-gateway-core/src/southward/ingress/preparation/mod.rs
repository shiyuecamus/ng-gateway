//! Before-allocation ownership of complete host observation preparation.

mod patches;

use super::{
    collection::CollectionBinding, sample_bytes, validate_observation, validate_quality,
    validate_sample, BatchSource, ChannelSampleIngress, SampleEnvelope,
};
use crate::southward::{
    internal::snapshot_now_ms,
    state::{
        directory::SlotMutation, map_sample_rejection, slots::PointStaticMeta,
        snapshot::DefaultStateVersion, ChannelStateStore, StagedSlotUpdate,
    },
    SouthwardRuntime,
};
use chrono::Utc;
use ng_gateway_models::{
    key::SnapshotScope,
    sample::{FeedbackBasis, Freshness, PointSample, SampleUpdateKind},
};
use ng_gateway_runtime::admission::ByteLease;
use ng_gateway_sdk::{
    collection::{plan::ProjectedPoints, CollectionOutcome, PointCollectionStatus},
    ingress::{IngressError, IngressGeneration, IngressWork},
    southward::types::Status,
};
use std::{alloc::Layout, sync::Arc};

/// Validation failures and lost established observations have different freshness authority.
pub(super) struct PreparationFailure {
    pub(super) cause: IngressError,
    pub(super) invalidate: bool,
}

impl PreparationFailure {
    fn preflight(cause: IngressError) -> Self {
        Self {
            cause,
            invalidate: false,
        }
    }

    pub(super) fn projection(cause: IngressError) -> Self {
        Self {
            cause,
            invalidate: true,
        }
    }
}

impl From<IngressError> for PreparationFailure {
    fn from(cause: IngressError) -> Self {
        match cause {
            IngressError::BudgetExceeded { .. }
            | IngressError::TypeMismatch { .. }
            | IngressError::AdmissionExpired => Self::projection(cause),
            _ => Self::preflight(cause),
        }
    }
}

/// Source classification distinguishing report envelopes from polling outcomes.
pub(super) enum BatchInput<'a> {
    /// Borrowed report envelopes.
    Observations(BatchSource<'a>),
    /// Polling outcome retained by the collection owner.
    Collection(&'a CollectionOutcome, &'a CollectionBinding),
}

struct EnvelopePreparation<'a> {
    binding: Option<&'a CollectionBinding>,
    projected: Option<ProjectedPoints<'a>>,
    ingress: &'a ChannelSampleIngress,
    runtime: &'a SouthwardRuntime,
    store: &'a ChannelStateStore,
    version: &'a DefaultStateVersion,
    generation: IngressGeneration,
    channel_limit: usize,
}
impl<'a> EnvelopePreparation<'a> {
    /// The plan owns the key and the slot mapping, even for permuted sources.
    fn bound_point(
        &self,
        binding: &CollectionBinding,
        index: usize,
        sample: &PointSample,
    ) -> Result<&'a PointStaticMeta, IngressError> {
        let point = binding
            .plan()
            .points()
            .get(index)
            .ok_or(IngressError::ObsoleteCollection)?;
        let meta = binding
            .slots
            .get(index)
            .and_then(|slot| self.version.topology.point(slot))
            .ok_or(IngressError::ObsoleteCollection)?;
        if point.point_id != sample.point_id
            || !Arc::ptr_eq(&point.point_key, &sample.point_key)
            || point.key != meta.key
            || point.scope != meta.fixed_scope()
            || point.device_id != meta.device_id
            || point.point_id != meta.point_id
        {
            return Err(IngressError::InvalidSample {
                point_id: sample.point_id,
                reason: "sample differs from compiled collection binding",
            });
        }
        validate_observation(sample, meta, self.generation)?;
        Ok(meta)
    }

    /// Match canonical order directly. Protocol permutations resolve within the
    /// same bound plan and must retain the original device, scope and shared key.
    fn resolve(
        &mut self,
        sample: &PointSample,
        device_id: i32,
        scope: SnapshotScope,
    ) -> Result<&'a PointStaticMeta, IngressError> {
        let topology = &self.version.topology;
        if let Some(binding) = self.binding {
            let ordinal = self
                .projected
                .as_mut()
                .and_then(Iterator::next)
                .ok_or(IngressError::ObsoleteCollection)?;
            let plan = binding.plan();
            let index = if plan.points()[ordinal].point_id == sample.point_id {
                ordinal
            } else {
                plan.point_index(sample.point_id)
                    .ok_or(IngressError::ObsoleteCollection)?
            };
            let point = &plan.points()[index];
            if point.device_id != device_id || point.scope != scope {
                return Err(IngressError::InvalidSample {
                    point_id: sample.point_id,
                    reason: "sample differs from compiled collection binding",
                });
            }
            return self.bound_point(binding, index, sample);
        }
        let meta = topology
            .point_by_id(sample.point_id)
            .filter(|_| {
                self.runtime
                    .index
                    .point_entries_by_id
                    .contains_key(&sample.point_id)
            })
            .ok_or(IngressError::UnregisteredPoint {
                point_id: sample.point_id,
            })?;
        validate_sample(
            sample,
            meta,
            self.ingress.channel_id,
            device_id,
            scope,
            self.generation,
        )?;
        Ok(meta)
    }
}

/// One private projection per native visit. No session lock spans a call
/// to the issuer and nothing can reach the state writer before disposition.
pub(super) struct NativePreparation<'a> {
    ctx: EnvelopePreparation<'a>,
    now_ms: u64,
    batch_new_bytes: usize,
    pub(super) batches: PreparedBatches<'static>,
}

impl<'a> NativePreparation<'a> {
    pub(super) fn new(
        ingress: &'a ChannelSampleIngress,
        runtime: &'a SouthwardRuntime,
        store: &'a ChannelStateStore,
        version: &'a DefaultStateVersion,
        binding: &'a CollectionBinding,
        generation: IngressGeneration,
    ) -> Result<Self, IngressError> {
        let batches =
            PreparedBatches::reserve(runtime, generation, binding.plan().points().len(), 0, None)?;
        Ok(Self {
            ctx: EnvelopePreparation {
                binding: Some(binding),
                projected: None,
                ingress,
                runtime,
                store,
                version,
                generation,
                channel_limit: runtime.retained_state_quota.channel_limit(),
            },
            now_ms: snapshot_now_ms(),
            batch_new_bytes: 0,
            batches,
        })
    }

    pub(super) fn stage(
        &mut self,
        ordinal: usize,
        sample: &PointSample,
    ) -> Result<(), IngressError> {
        let binding = self.ctx.binding.ok_or(IngressError::ObsoleteCollection)?;
        let meta = self.ctx.bound_point(binding, ordinal, sample)?;
        self.batches
            .stage_point(
                &self.ctx,
                sample,
                meta,
                meta.fixed_scope(),
                self.now_ms,
                &mut self.batch_new_bytes,
            )
            .map_err(|failure| failure.cause)
    }
}

/// One-shot callers own their credit; persistent producers lend their admitted work scope.
enum Staging<'a> {
    Owned { _lease: ByteLease },
    Source { _work: &'a mut IngressWork },
}

/// Pre-admitted batch of slot updates ready for one atomic `ChannelStateStore::commit_updates`.
///
/// Field drop order ensures all staged `SlotState`s drop before `staging` returns its credit.
pub(super) struct PreparedBatches<'work> {
    /// All validated, projected slot updates across all touched devices in this channel batch.
    pub(super) updates: Vec<StagedSlotUpdate>,
    /// Distinct device count represented in `updates` (used by two-device publication proofs).
    pub(super) device_count: usize,
    /// Last field: retains pending-ingress credit through preparation, commit, and rollback.
    _staging: Staging<'work>,
}

impl<'work> PreparedBatches<'work> {
    fn reserve(
        runtime: &SouthwardRuntime,
        generation: IngressGeneration,
        staged_capacity: usize,
        unchecked: usize,
        work: Option<&'work mut IngressWork>,
    ) -> Result<Self, IngressError> {
        let limit = runtime.pending_ingress.host().limit();
        let exhausted = || IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            limit,
        };
        let mut bytes = array_bytes::<StagedSlotUpdate>(staged_capacity, limit)?;
        if unchecked > 0 {
            bytes = bytes
                .checked_add(array_bytes::<i32>(unchecked, limit)?)
                .ok_or_else(exhausted)?;
        }

        let staging = match work {
            Some(work) => {
                work.ensure(generation, runtime.pending_ingress.sdk(), bytes)?;
                Staging::Source { _work: work }
            }
            None => Staging::Owned {
                _lease: runtime
                    .pending_ingress
                    .host()
                    .reserve(bytes)
                    .ok_or_else(exhausted)?,
            },
        };

        let mut owner = Self {
            updates: Vec::new(),
            device_count: 0,
            _staging: staging,
        };
        reserve_exact(&mut owner.updates, staged_capacity, limit)?;

        Ok(owner)
    }

    /// Validate and project all incoming envelopes against `store`'s current snapshot.
    pub(super) fn new(
        ingress: &ChannelSampleIngress,
        runtime: &SouthwardRuntime,
        store: &ChannelStateStore,
        generation: IngressGeneration,
        input: BatchInput<'_>,
        work: Option<&'work mut IngressWork>,
    ) -> Result<Self, PreparationFailure> {
        let (binding, coverage) = match &input {
            BatchInput::Collection(result, binding) => (Some(*binding), result.coverage()),
            BatchInput::Observations(_) => (None, &[][..]),
        };
        let (data, missing, unchecked) = match input {
            BatchInput::Observations(data) => (data, 0, Some(data)),
            BatchInput::Collection(result, _) => {
                let missing = result
                    .coverage()
                    .iter()
                    .filter(|entry| entry.status == PointCollectionStatus::Missing)
                    .count();
                (BatchSource::Rust(result.data()), missing, None)
            }
        };

        let limit = runtime.pending_ingress.host().limit();
        let exhausted = || IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            limit,
        };

        let mut count = 0usize;
        for envelope in data.iter() {
            let mut points = 0usize;
            for samples in envelope.observations()?.points {
                points = points.checked_add(samples.len()).ok_or_else(exhausted)?;
            }
            if points == 0 {
                return Err(IngressError::InvalidSample {
                    point_id: 0,
                    reason: "empty observation envelope",
                }
                .into());
            }
            count = count.checked_add(points).ok_or_else(exhausted)?;
        }
        let staged_capacity = count.checked_add(missing).ok_or_else(exhausted)?;
        if binding.is_some() && staged_capacity != coverage.len() {
            return Err(IngressError::ObsoleteCollection.into());
        }
        let mut owner = Self::reserve(
            runtime,
            generation,
            staged_capacity,
            if unchecked.is_some() { count } else { 0 },
            work,
        )?;

        if let Some(data) = unchecked {
            let mut identities = Vec::new();
            reserve_exact(&mut identities, count, limit)?;
            for envelope in data.iter() {
                for samples in envelope.observations()?.points {
                    identities.extend(samples.iter().map(|sample| sample.point_id));
                }
            }
            if !identities.is_sorted() {
                identities.sort_unstable();
            }
            if let Some(pair) = identities.windows(2).find(|pair| pair[0] == pair[1]) {
                return Err(IngressError::InvalidSample {
                    point_id: pair[0],
                    reason: "duplicate point in ingress batch",
                }
                .into());
            }
        }

        store.repair_loss()?;
        let current_version = store.load();
        let channel_limit = runtime.retained_state_quota.channel_limit();
        let mut batch_new_bytes = 0usize;

        let mut env_ctx = EnvelopePreparation {
            projected: binding.map(|binding| binding.plan().projected(coverage)),
            binding,
            ingress,
            runtime,
            store,
            version: &current_version,
            generation,
            channel_limit,
        };
        for envelope in data.iter() {
            owner.prepare_envelope(&mut env_ctx, envelope, &mut batch_new_bytes)?;
            owner.device_count += 1;
        }
        Ok(owner)
    }

    fn prepare_envelope(
        &mut self,
        ctx: &mut EnvelopePreparation<'_>,
        data: SampleEnvelope<'_>,
        batch_new_bytes: &mut usize,
    ) -> Result<(), PreparationFailure> {
        let device_id = data.device_id;
        let slots = if let Some(binding) = ctx.binding {
            binding.plan().points().len()
        } else {
            let device_enabled = ctx
                .runtime
                .index
                .devices
                .get(&device_id)
                .is_some_and(|device| {
                    device.config.channel_id() == ctx.ingress.channel_id
                        && device.status == Status::Enabled
                });
            if !device_enabled {
                return Err(IngressError::UnregisteredDevice { device_id }.into());
            }
            let dev_meta = ctx
                .version
                .topology
                .device_by_id(device_id)
                .ok_or(IngressError::UnregisteredDevice { device_id })?;

            dev_meta.point_count()
        };
        let groups = data.observations()?.scoped();
        let sample_count = groups
            .iter()
            .try_fold(0usize, |acc, (_, samples)| acc.checked_add(samples.len()))
            .ok_or(IngressError::RevisionExhausted)?;
        if sample_count > slots {
            return Err(IngressError::InvalidSample {
                point_id: 0,
                reason: "batch exceeds configured point count",
            }
            .into());
        }

        let now_ms = snapshot_now_ms();
        for (scope, samples) in groups {
            for sample in samples {
                let meta = ctx.resolve(sample, device_id, scope)?;
                self.stage_point(ctx, sample, meta, scope, now_ms, batch_new_bytes)?;
            }
        }
        Ok(())
    }

    fn stage_point(
        &mut self,
        ctx: &EnvelopePreparation<'_>,
        sample: &PointSample,
        meta: &PointStaticMeta,
        scope: SnapshotScope,
        now_ms: u64,
        batch_new_bytes: &mut usize,
    ) -> Result<(), PreparationFailure> {
        let max_sample_bytes = ctx.runtime.southward_cfg.ingress_max_sample_bytes();
        validate_quality(sample)?;
        let incoming_logical_bytes = sample_bytes(sample);
        if incoming_logical_bytes > max_sample_bytes {
            return Err(IngressError::BudgetExceeded {
                scope: "sample",
                limit: max_sample_bytes,
            }
            .into());
        }
        let normalized = normalize_sample(sample, meta, ctx.generation);
        let (mut next_state, old_logical_bytes, semantic_changed) =
            ctx.store.project_against_version(
                ctx.version,
                meta.local_slot,
                scope,
                &normalized,
                incoming_logical_bytes,
                now_ms,
            )?;
        next_state.complete_read = ctx.binding.is_some()
            && meta.feedback_basis == Some(FeedbackBasis::CompleteRead)
            && normalized.update_kind == SampleUpdateKind::Observation;
        let new_logical_bytes = next_state.logical_bytes as usize;

        *batch_new_bytes = batch_new_bytes
            .checked_add(new_logical_bytes)
            .ok_or(IngressError::RevisionExhausted)?;
        if *batch_new_bytes > ctx.channel_limit {
            ctx.ingress.retained_budget.record_channel_refusal();
            return Err(IngressError::BudgetExceeded {
                scope: "channel",
                limit: ctx.channel_limit,
            }
            .into());
        }
        if self.updates.len() == self.updates.capacity() {
            return Err(IngressError::Unavailable.into());
        }
        self.updates.push(StagedSlotUpdate {
            mutation: SlotMutation {
                local_slot: meta.local_slot,
                state: next_state,
            },
            #[cfg(ng_measurement)]
            point_id: sample.point_id,
            old_logical_bytes,
            new_logical_bytes,
            semantic_changed,
        });
        Ok(())
    }

    /// Stage missing-point staleness under the same atomic collection commit.
    pub(super) fn push_missing(
        &mut self,
        version: &DefaultStateVersion,
        slot: u32,
    ) -> Result<(), IngressError> {
        let meta = version
            .topology
            .point(slot)
            .ok_or(IngressError::ObsoleteCollection)?;
        let Some(current) = version.tree.get(meta.local_slot) else {
            return Ok(());
        };
        if self.updates.len() == self.updates.capacity() {
            return Err(IngressError::InvalidSample {
                point_id: meta.point_id,
                reason: "missing collection batch exceeded admitted cardinality",
            });
        }
        let old_logical_bytes = current.logical_bytes as usize;
        let (next_state, semantic_changed) = current
            .project_freshness(Freshness::Stale, Utc::now())
            .map_err(map_sample_rejection)?;
        self.updates.push(StagedSlotUpdate {
            mutation: SlotMutation {
                local_slot: meta.local_slot,
                state: next_state,
            },
            #[cfg(ng_measurement)]
            point_id: meta.point_id,
            old_logical_bytes,
            new_logical_bytes: old_logical_bytes,
            semantic_changed,
        });
        Ok(())
    }
}

fn normalize_sample(
    sample: &PointSample,
    meta: &PointStaticMeta,
    generation: IngressGeneration,
) -> PointSample {
    let mut normalized = sample.clone();
    normalized.point_key = Arc::clone(&meta.point_key);
    normalized.origin.config_epoch = Some(generation.config_epoch);
    normalized.origin.session_epoch = Some(generation.session_epoch);
    normalized
}

fn array_bytes<T>(count: usize, limit: usize) -> Result<usize, IngressError> {
    Layout::array::<T>(count)
        .map(|layout| layout.size())
        .map_err(|_| IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            limit,
        })
}

fn reserve_exact<T>(
    buffer: &mut Vec<T>,
    capacity: usize,
    limit: usize,
) -> Result<(), IngressError> {
    buffer
        .try_reserve_exact(capacity)
        .map_err(|_| IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            limit,
        })?;
    if buffer.capacity() != capacity {
        return Err(IngressError::InvalidSample {
            point_id: 0,
            reason: "ingress allocator changed its capacity contract",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{PreparedBatches, Staging};
    use crate::southward::state::{
        directory::SlotMutation,
        pages::{BudgetedBinary, SlotState, SlotValue},
        StagedSlotUpdate,
    };
    use bytes::Bytes;
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::ingress::IngressError;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    struct TrackedBinary {
        bytes: [u8; 2],
        budget: ByteBudget,
        retired: Arc<AtomicBool>,
    }

    impl AsRef<[u8]> for TrackedBinary {
        fn as_ref(&self) -> &[u8] {
            &self.bytes
        }
    }

    impl Drop for TrackedBinary {
        fn drop(&mut self) {
            assert!(
                self.budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"),
                "host preparation returned credit before its actual backing retired"
            );
            self.retired.store(true, Ordering::Release);
        }
    }

    #[test]
    fn actual_prepared_binary_owner_retires_before_pending_credit_on_rollback(
    ) -> Result<(), IngressError> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let staging = budget.reserve(2048).ok_or(IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            limit: 4096,
        })?;
        let retired = Arc::new(AtomicBool::new(false));
        let value = Bytes::from_owner(TrackedBinary {
            bytes: [4, 2],
            budget: budget.clone(),
            retired: Arc::clone(&retired),
        });
        assert!(!retired.load(Ordering::Acquire));
        let compact =
            BudgetedBinary::try_new(&budget, &value.as_ref().into()).expect("compact binary");
        drop(value);
        assert!(retired.load(Ordering::Acquire));
        let mut slot = SlotState::empty();
        slot.value = SlotValue::Binary(compact);
        let owner = PreparedBatches {
            updates: vec![StagedSlotUpdate {
                mutation: SlotMutation {
                    local_slot: 0,
                    state: slot,
                },
                #[cfg(ng_measurement)]
                point_id: 7,
                old_logical_bytes: 0,
                new_logical_bytes: 0,
                semantic_changed: true,
            }],
            device_count: 1,
            _staging: Staging::Owned { _lease: staging },
        };
        drop(owner);
        assert!(retired.load(Ordering::Acquire));
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
