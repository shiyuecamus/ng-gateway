//! Before-allocation ownership of complete host observation preparation.

mod patches;

use super::{sample_bytes, validate_sample, BatchSource, ChannelSampleIngress, SampleEnvelope};
use crate::southward::{
    internal::snapshot_now_ms,
    state::{
        map_sample_rejection, slots::PointStaticMeta, snapshot::DefaultStateVersion,
        ChannelStateStore, StagedSlotUpdate,
    },
    SouthwardRuntime,
};
use chrono::Utc;
use ng_gateway_models::{
    key::SnapshotScope,
    sample::{Freshness, PointSample},
};
use ng_gateway_native::collection::ReceivedCollection;
use ng_gateway_runtime::admission::ByteLease;
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{
        CollectionOutcome, CollectionPoint, PointCollectionResult, PointCollectionStatus,
    },
    ingress::{IngressError, IngressGeneration, IngressWork},
    southward::types::Status,
};
use std::{alloc::Layout, sync::Arc};

/// A polling result and its original owner remain inseparable during preparation.
#[derive(Clone, Copy)]
pub(super) enum PollingResult<'a> {
    /// Host-owned result validated against the original plan by the native decoder.
    Native(&'a ReceivedCollection),
    /// In-process fixture collection outcome.
    Rust(&'a CollectionOutcome),
}

impl<'a> PollingResult<'a> {
    pub(super) fn coverage(self) -> &'a [PointCollectionResult] {
        match self {
            Self::Native(result) => result.coverage(),
            Self::Rust(result) => result.coverage(),
        }
    }

    #[cfg(ng_measurement)]
    pub(super) fn point_key_copy_bytes(self) -> u64 {
        match self {
            Self::Native(result) => result.point_key_copy_bytes(),
            Self::Rust(_) => 0,
        }
    }
}

/// Source classification distinguishing report envelopes from polling outcomes.
pub(super) enum BatchInput<'a> {
    /// Borrowed report envelopes.
    Observations(BatchSource<'a>),
    /// Polling outcome retained by the collection owner.
    Collection(PollingResult<'a>),
}

struct EnvelopePreparation<'a> {
    ingress: &'a ChannelSampleIngress,
    runtime: &'a SouthwardRuntime,
    store: &'a ChannelStateStore,
    version: &'a DefaultStateVersion,
    generation: IngressGeneration,
    channel_limit: usize,
}
/// One validated source reference prior to slot projection.
struct PreparedSample<'a> {
    scope: SnapshotScope,
    sample: &'a PointSample,
    local_slot: u32,
    local_device_idx: u32,
}

/// One-shot callers own their credit; persistent producers lend their admitted work scope.
enum Staging<'a> {
    Owned(ByteLease),
    Source {
        work: &'a mut IngressWork,
        used: usize,
        generation: IngressGeneration,
        budget: ByteBudget,
    },
}

impl Staging<'_> {
    fn reserve(&mut self, bytes: usize, limit: usize) -> Result<(), IngressError> {
        let exhausted = || IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            limit,
        };
        match self {
            Self::Owned(lease) => {
                if !lease.grow(bytes) {
                    return Err(exhausted());
                }
            }
            Self::Source {
                work,
                used,
                generation,
                budget,
            } => {
                let next = used.checked_add(bytes).ok_or_else(exhausted)?;
                work.ensure(*generation, budget, next)?;
                *used = next;
            }
        }
        Ok(())
    }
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
    staging: Staging<'work>,
}

impl<'work> PreparedBatches<'work> {
    /// Validate and project all incoming envelopes against `store`'s current snapshot.
    pub(super) fn new(
        ingress: &ChannelSampleIngress,
        runtime: &SouthwardRuntime,
        store: &ChannelStateStore,
        generation: IngressGeneration,
        input: BatchInput<'_>,
        work: Option<&'work mut IngressWork>,
    ) -> Result<Self, IngressError> {
        let (data, missing, unchecked) = match input {
            BatchInput::Observations(data) => (data, 0, Some(data)),
            BatchInput::Collection(result) => {
                let missing = result
                    .coverage()
                    .iter()
                    .filter(|entry| entry.status == PointCollectionStatus::Missing)
                    .count();
                match result {
                    PollingResult::Native(received) => {
                        (BatchSource::Native(received.samples()), missing, None)
                    }
                    PollingResult::Rust(outcome) => {
                        let data = BatchSource::Rust(outcome.data());
                        (data, missing, Some(data))
                    }
                }
            }
        };

        let limit = runtime.pending_ingress.host().limit();
        let exhausted = || IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            limit,
        };

        let mut count = 0usize;
        let mut largest = 0usize;
        for envelope in data.iter() {
            let mut points = 0usize;
            for samples in envelope.observations()?.points {
                points = points.checked_add(samples.len()).ok_or_else(exhausted)?;
            }
            count = count.checked_add(points).ok_or_else(exhausted)?;
            largest = largest.max(points);
        }
        let staged_capacity = count.checked_add(missing).ok_or_else(exhausted)?;
        let mut bytes = array_bytes::<StagedSlotUpdate>(staged_capacity, limit)?
            .checked_add(array_bytes::<PreparedSample<'_>>(largest, limit)?)
            .ok_or_else(exhausted)?;
        if unchecked.is_some() {
            bytes = bytes
                .checked_add(array_bytes::<i32>(count, limit)?)
                .ok_or_else(exhausted)?;
        }

        let staging = match work {
            Some(work) => {
                work.ensure(generation, runtime.pending_ingress.sdk(), bytes)?;
                Staging::Source {
                    work,
                    used: bytes,
                    generation,
                    budget: runtime.pending_ingress.sdk().clone(),
                }
            }
            None => Staging::Owned(
                runtime
                    .pending_ingress
                    .host()
                    .reserve(bytes)
                    .ok_or_else(exhausted)?,
            ),
        };

        let mut owner = Self {
            updates: Vec::new(),
            device_count: 0,
            staging,
        };
        reserve_exact(&mut owner.updates, staged_capacity, limit)?;

        if let Some(data) = unchecked {
            let mut identities = Vec::new();
            reserve_exact(&mut identities, count, limit)?;
            for envelope in data.iter() {
                for samples in envelope.observations()?.points {
                    identities.extend(samples.iter().map(|sample| sample.point_id));
                }
            }
            identities.sort_unstable();
            if let Some(pair) = identities.windows(2).find(|pair| pair[0] == pair[1]) {
                return Err(IngressError::InvalidSample {
                    point_id: pair[0],
                    reason: "duplicate point in ingress batch",
                });
            }
        }

        let current_version = store.load_full();
        let mut scratch = Vec::new();
        reserve_exact(&mut scratch, largest, limit)?;
        let channel_limit = runtime.retained_state_quota.channel_limit();
        let mut batch_new_bytes = 0usize;

        let env_ctx = EnvelopePreparation {
            ingress,
            runtime,
            store,
            version: &current_version,
            generation,
            channel_limit,
        };
        for envelope in data.iter() {
            owner.prepare_envelope(&env_ctx, envelope, &mut scratch, &mut batch_new_bytes)?;
            owner.device_count += 1;
        }
        Ok(owner)
    }

    fn prepare_envelope<'a>(
        &mut self,
        ctx: &EnvelopePreparation<'_>,
        data: SampleEnvelope<'a>,
        scratch: &mut Vec<PreparedSample<'a>>,
        batch_new_bytes: &mut usize,
    ) -> Result<(), IngressError> {
        let device_id = data.device_id;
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
            return Err(IngressError::UnregisteredDevice { device_id });
        }
        let dev_meta = ctx
            .version
            .topology
            .device_by_id(device_id)
            .ok_or(IngressError::UnregisteredDevice { device_id })?;

        let groups = data.observations()?.scoped();
        let sample_count = groups
            .iter()
            .try_fold(0usize, |acc, (_, samples)| acc.checked_add(samples.len()))
            .ok_or(IngressError::RevisionExhausted)?;
        if sample_count > dev_meta.point_count() {
            return Err(IngressError::InvalidSample {
                point_id: 0,
                reason: "batch exceeds configured point count",
            });
        }

        let max_sample_bytes = ctx.runtime.southward_cfg.ingress_max_sample_bytes();
        for (scope, samples) in groups {
            for sample in samples {
                let meta = ctx
                    .version
                    .topology
                    .point_by_id(sample.point_id)
                    .filter(|_| {
                        ctx.runtime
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
                    ctx.ingress.channel_id,
                    device_id,
                    scope,
                    ctx.generation,
                )?;
                if sample_bytes(sample) > max_sample_bytes {
                    return Err(IngressError::BudgetExceeded {
                        scope: "sample",
                        limit: max_sample_bytes,
                    });
                }
                scratch.push(PreparedSample {
                    scope,
                    sample,
                    local_slot: meta.local_slot,
                    local_device_idx: meta.local_device_idx,
                });
            }
        }

        let now_ms = snapshot_now_ms();
        for prepared in scratch.drain(..) {
            let meta = ctx.version.topology.point(prepared.local_slot).ok_or(
                IngressError::UnregisteredPoint {
                    point_id: prepared.sample.point_id,
                },
            )?;
            let normalized = normalize_sample(prepared.sample, meta, ctx.generation);
            let incoming_logical_bytes = sample_bytes(&normalized);
            let (next_state, old_logical_bytes, semantic_changed) =
                ctx.store.project_against_version(
                    ctx.version,
                    prepared.local_slot,
                    prepared.scope,
                    &normalized,
                    incoming_logical_bytes,
                    now_ms,
                )?;
            let new_logical_bytes = next_state.logical_bytes as usize;

            *batch_new_bytes = batch_new_bytes
                .checked_add(new_logical_bytes)
                .ok_or(IngressError::RevisionExhausted)?;
            if *batch_new_bytes > ctx.channel_limit {
                ctx.ingress.retained_budget.record_channel_refusal();
                return Err(IngressError::BudgetExceeded {
                    scope: "channel",
                    limit: ctx.channel_limit,
                });
            }
            if self.updates.len() == self.updates.capacity() {
                return Err(IngressError::Unavailable);
            }
            self.updates.push(StagedSlotUpdate {
                local_slot: prepared.local_slot,
                local_device_idx: prepared.local_device_idx,
                #[cfg(ng_measurement)]
                point_id: prepared.sample.point_id,
                next_state,
                old_logical_bytes,
                new_logical_bytes,
                semantic_changed,
            });
        }
        Ok(())
    }

    /// Stage missing-point staleness under the same atomic collection commit.
    pub(super) fn push_missing(
        &mut self,
        store: &ChannelStateStore,
        point: &CollectionPoint,
    ) -> Result<(), IngressError> {
        let version = store.load_full();
        let Some(meta) = version.topology.point_by_id(point.point_id) else {
            return Ok(());
        };
        if meta.point_key != point.point_key {
            return Ok(());
        }
        let Some(current) = version.tree.get(meta.local_slot) else {
            return Ok(());
        };
        if self.updates.len() == self.updates.capacity() {
            return Err(IngressError::InvalidSample {
                point_id: point.point_id,
                reason: "missing collection batch exceeded admitted cardinality",
            });
        }
        let old_logical_bytes = current.logical_bytes as usize;
        let (next_state, semantic_changed) = current
            .project_freshness(Freshness::Stale, Utc::now())
            .map_err(map_sample_rejection)?;
        self.updates.push(StagedSlotUpdate {
            local_slot: meta.local_slot,
            local_device_idx: meta.local_device_idx,
            #[cfg(ng_measurement)]
            point_id: point.point_id,
            next_state,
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
                local_slot: 0,
                local_device_idx: 0,
                #[cfg(ng_measurement)]
                point_id: 7,
                next_state: slot,
                old_logical_bytes: 0,
                new_logical_bytes: 0,
                semantic_changed: true,
            }],
            device_count: 1,
            staging: Staging::Owned(staging),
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
