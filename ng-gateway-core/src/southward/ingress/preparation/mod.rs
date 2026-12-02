//! Before-allocation ownership of complete host observation preparation.

mod patches;

use super::{
    map_rejection, sample_bytes, validate_sample, BatchSource, ChannelSampleIngress, PreparedBatch,
    SampleEnvelope,
};
use crate::southward::{
    internal::snapshot_now_ms, snapshot_cache::SnapshotScope, PointSnapshotEntry, SouthwardRuntime,
};
use chrono::Utc;
use ng_gateway_models::{
    sample::{Freshness, PointSample, SampleUpdateKind},
    value::NGValue,
};
use ng_gateway_native::collection::ReceivedCollection;
use ng_gateway_runtime::admission::ByteLease;
#[cfg(test)]
use ng_gateway_sdk::collection::CollectionOutcome;
use ng_gateway_sdk::{
    collection::{CollectionPoint, PointCollectionResult, PointCollectionStatus},
    ingress::{IngressError, IngressGeneration, IngressWork},
    northward::model::PointMeta,
    southward::types::Status,
};
use std::{alloc::Layout, borrow::Cow, mem, sync::Arc};

/// A polling result and its original owner remain inseparable during preparation.
#[derive(Clone, Copy)]
pub(super) enum PollingResult<'a> {
    /// Host-owned result validated against the original plan by the native decoder.
    Native(&'a ReceivedCollection),
    #[cfg(test)]
    Rust(&'a CollectionOutcome),
}

impl<'a> PollingResult<'a> {
    pub(super) fn coverage(self) -> &'a [PointCollectionResult] {
        match self {
            Self::Native(result) => result.coverage(),
            #[cfg(test)]
            Self::Rust(result) => result.coverage(),
        }
    }

    #[cfg(feature = "phase01-observation")]
    pub(super) fn point_key_copy_bytes(self) -> u64 {
        match self {
            Self::Native(result) => result.point_key_copy_bytes(),
            #[cfg(test)]
            Self::Rust(_) => 0,
        }
    }
}

/// The actual SDK owner determines whether binary backing already has the
/// canonical compact-allocation guarantee. Reports cross the untrusted boundary.
pub(super) enum BatchInput<'a> {
    /// Borrowed report envelopes require host compaction before publication.
    Observations(BatchSource<'a>),
    /// Compact output retained by the actual collection owner.
    Collection(PollingResult<'a>),
}

/// One validated source reference. A single scratch vector serves every device.
struct PreparedSample<'a> {
    /// The host attribute namespace selected by the input envelope.
    scope: SnapshotScope,
    /// Original input remains borrowed through synchronous host admission.
    sample: &'a PointSample,
    /// Stable metadata identity rechecked before retaining a new snapshot.
    meta: Arc<PointMeta>,
}

/// One-shot callers own their credit. A persistent producer lends its admitted
/// work scope exclusively until every temporary batch has retired.
enum Staging<'a> {
    /// No source retains this temporary footprint after the call.
    Owned(ByteLease),
    /// Live producers retain their high-water allowance between observations.
    Source {
        /// Exclusive capability borrow prevents concurrent use of the same credit.
        work: &'a mut IngressWork,
        /// Real simultaneous footprint of this invocation.
        used: usize,
        /// Original captured producer generation.
        generation: IngressGeneration,
        /// The authoritative gateway byte domain, never a substitute pool.
        budget: ng_gateway_sdk::admission::ByteBudget,
    },
}

impl Staging<'_> {
    /// Extend this exact owner's credit before retaining an additional allocation.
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

/// A projected entry carries the complete accounting delta into its device batch.
struct StagedEntry {
    next: PointSnapshotEntry,
    old_bytes: usize,
    old_channel_bytes: usize,
    bytes: usize,
    changed: bool,
}

impl PreparedBatch {
    /// Extend one pre-admitted device batch without permitting vector growth.
    fn push_staged(
        &mut self,
        scope: SnapshotScope,
        projected: StagedEntry,
        limit: usize,
    ) -> Result<(), IngressError> {
        self.old_bytes = self
            .old_bytes
            .checked_add(projected.old_bytes)
            .ok_or(IngressError::RevisionExhausted)?;
        self.old_channel_bytes = self
            .old_channel_bytes
            .checked_add(projected.old_channel_bytes)
            .ok_or(IngressError::RevisionExhausted)?;
        self.new_bytes = self
            .new_bytes
            .checked_add(projected.bytes)
            .ok_or(IngressError::RevisionExhausted)?;
        if self.new_bytes > limit {
            return Err(IngressError::BudgetExceeded {
                scope: "channel",
                limit,
            });
        }
        self.changed_samples += usize::from(projected.changed);
        if self.staged.len() == self.staged.capacity() {
            return Err(IngressError::Unavailable);
        }
        self.staged.push((scope, projected.next, projected.bytes));
        Ok(())
    }
}

/// All temporary snapshot material dies before returning its pending-byte credit.
pub(super) struct PreparedBatches<'work> {
    /// Actual owned envelopes; callers drain this vector without moving its lease.
    pub(super) batches: Vec<PreparedBatch>,
    /// Original gateway-wide limit used for typed capacity errors.
    limit: usize,
    /// Borrowed reports need compaction after retained-state credit is admitted.
    copy_binary: bool,
    /// Last field: protects payloads through preparation, publication and rollback.
    staging: Staging<'work>,
}

impl<'work> PreparedBatches<'work> {
    /// Admit the complete container plan before copying names or point observations.
    pub(super) fn new(
        ingress: &ChannelSampleIngress,
        runtime: &SouthwardRuntime,
        generation: IngressGeneration,
        input: BatchInput<'_>,
        work: Option<&'work mut IngressWork>,
    ) -> Result<Self, IngressError> {
        let (data, missing, copy_binary, unchecked) = match input {
            BatchInput::Observations(data) => {
                (data, 0, matches!(data, BatchSource::Rust(_)), Some(data))
            }
            BatchInput::Collection(result) => {
                let missing = result
                    .coverage()
                    .iter()
                    .filter(|entry| entry.status == PointCollectionStatus::Missing)
                    .count();
                match result {
                    PollingResult::Native(received) => (
                        BatchSource::Native(received.samples()),
                        missing,
                        false,
                        None,
                    ),
                    #[cfg(test)]
                    PollingResult::Rust(outcome) => {
                        let data = BatchSource::Rust(outcome.data());
                        (data, missing, false, Some(data))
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
        let envelopes = data.len().checked_add(missing).ok_or_else(exhausted)?;
        let staged = count.checked_add(missing).ok_or_else(exhausted)?;
        let bytes = array_bytes::<PreparedBatch>(envelopes, limit)?
            .checked_add(array_bytes::<(SnapshotScope, PointSnapshotEntry, usize)>(
                staged, limit,
            )?)
            .and_then(|bytes| {
                bytes.checked_add(array_bytes::<PreparedSample<'_>>(largest, limit).ok()?)
            })
            .ok_or_else(exhausted)?;
        let bytes = match unchecked {
            Some(_) => bytes
                .checked_add(array_bytes::<i32>(count, limit)?)
                .ok_or_else(exhausted)?,
            None => bytes,
        };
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
            batches: Vec::new(),
            limit,
            copy_binary,
            staging,
        };
        reserve_exact(&mut owner.batches, envelopes, limit)?;
        // Unchecked identities retain their original lifetime under the staging lease.
        let mut identities = None;
        if let Some(data) = unchecked {
            let identities = identities.insert(Vec::new());
            reserve_exact(identities, count, limit)?;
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
        let mut scratch = Vec::new();
        reserve_exact(&mut scratch, largest, limit)?;
        for envelope in data.iter() {
            let batch =
                owner.prepare_batch(ingress, runtime, generation, envelope, &mut scratch)?;
            owner.batches.push(batch);
        }
        Ok(owner)
    }

    /// Admit the temporary String and possible initial snapshot Arc, including
    /// the Arc header and alignment rather than only its UTF-8 payload length.
    fn reserve_name(&mut self, length: usize) -> Result<(), IngressError> {
        let exhausted = || IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            limit: self.limit,
        };
        let payload = Layout::array::<u8>(length).map_err(|_| exhausted())?;
        let (layout, _) = Layout::new::<[usize; 2]>()
            .extend(payload)
            .map_err(|_| exhausted())?;
        let bytes = length
            .checked_add(layout.pad_to_align().size())
            .ok_or_else(exhausted)?;
        self.staging.reserve(bytes, self.limit)
    }

    /// Prepare one device without publishing any valid prefix.
    fn prepare_batch<'a>(
        &mut self,
        ingress: &ChannelSampleIngress,
        runtime: &SouthwardRuntime,
        generation: IngressGeneration,
        data: SampleEnvelope<'a>,
        scratch: &mut Vec<PreparedSample<'a>>,
    ) -> Result<PreparedBatch, IngressError> {
        let device_id = data.device_id;
        let device = runtime
            .index
            .devices
            .get(&device_id)
            .filter(|device| {
                device.config.channel_id() == ingress.channel_id && device.status == Status::Enabled
            })
            .ok_or(IngressError::UnregisteredDevice { device_id })?;
        // Keep the actual immutable configuration guard until its copied name
        // is admitted. The second copy covers initial snapshot construction.
        let name = device.config.device_name();
        self.reserve_name(name.len())?;
        let device_name = name.to_owned();
        drop(device);
        let groups = data.observations()?.scoped();
        let sample_count = groups
            .iter()
            .try_fold(0usize, |count, (_, samples)| {
                count.checked_add(samples.len())
            })
            .ok_or(IngressError::RevisionExhausted)?;
        let configured = runtime
            .index
            .device_points_slice(device_id)
            .map_or(0, |points| points.len());
        if sample_count > configured {
            return Err(IngressError::InvalidSample {
                point_id: 0,
                reason: "batch exceeds configured point count",
            });
        }
        for (scope, samples) in groups {
            for sample in samples {
                let meta = runtime
                    .index
                    .point_entries_by_id
                    .get(&sample.point_id)
                    .map(|entry| Arc::clone(&entry.meta))
                    .ok_or(IngressError::UnregisteredPoint {
                        point_id: sample.point_id,
                    })?;
                validate_sample(
                    sample,
                    &meta,
                    ingress.channel_id,
                    device_id,
                    scope,
                    generation,
                )?;
                let limit = runtime.snapshot_gc.cfg.ingress_max_sample_bytes();
                if sample_bytes(sample) > limit {
                    return Err(IngressError::BudgetExceeded {
                        scope: "sample",
                        limit,
                    });
                }
                scratch.push(PreparedSample {
                    scope,
                    sample,
                    meta,
                });
            }
        }
        let snapshot = runtime.device_snapshots.get(&device_id);
        for prepared in scratch.iter() {
            if !runtime
                .index
                .point_entries_by_id
                .get(&prepared.sample.point_id)
                .is_some_and(|entry| Arc::ptr_eq(&entry.meta, &prepared.meta))
            {
                return Err(IngressError::UnregisteredPoint {
                    point_id: prepared.sample.point_id,
                });
            }
        }
        let mut staged = Vec::new();
        reserve_exact(&mut staged, sample_count, self.limit)?;
        let mut batch = PreparedBatch {
            device_id,
            device_name,
            staged,
            old_bytes: 0,
            old_channel_bytes: 0,
            new_bytes: 0,
            changed_samples: 0,
        };
        let channel_limit = runtime.retained_state_quota.channel_limit();
        for prepared in scratch.drain(..) {
            let current = snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.value().entry(prepared.sample.point_id));
            self.reserve_clones(prepared.sample.value.as_ref(), current)?;
            let mut sample = prepared.sample.clone();
            sample.point_key = prepared.meta.point_key.clone().into();
            let projected = self.stage_sample(ingress, generation, sample, current)?;
            batch
                .push_staged(prepared.scope, projected, channel_limit)
                .inspect_err(|error| {
                    if matches!(
                        error,
                        IngressError::BudgetExceeded {
                            scope: "channel",
                            ..
                        }
                    ) {
                        ingress.retained_budget.record_channel_refusal();
                    }
                })?;
        }
        Ok(batch)
    }

    /// Admit the only possible first-clone control blocks before cloning inputs or state.
    fn reserve_clones(
        &mut self,
        value: Option<&NGValue>,
        current: Option<&PointSnapshotEntry>,
    ) -> Result<(), IngressError> {
        if matches!(value, Some(NGValue::Binary(_)))
            || current.is_some_and(|entry| matches!(&entry.sample.value, Some(NGValue::Binary(_))))
        {
            self.staging
                .reserve(2 * 4 * mem::size_of::<usize>(), self.limit)?;
        }
        Ok(())
    }

    /// One canonical snapshot projection serves complete observations and partial reports.
    fn stage_sample(
        &mut self,
        ingress: &ChannelSampleIngress,
        generation: IngressGeneration,
        mut sample: PointSample,
        current: Option<&PointSnapshotEntry>,
    ) -> Result<StagedEntry, IngressError> {
        sample.origin.config_epoch = Some(generation.config_epoch);
        sample.origin.session_epoch = Some(generation.session_epoch);
        let old_bytes = current
            .and_then(|entry| entry.allocation.as_ref())
            .map_or(0, |allocation| allocation.bytes);
        let old_channel_bytes = current
            .and_then(|entry| entry.allocation.as_ref())
            .filter(|allocation| Arc::ptr_eq(&allocation.channel, &ingress.retained_budget))
            .map_or(0, |allocation| allocation.bytes);
        let (next, changed) = match current {
            Some(current) => current
                .project(Cow::Owned(sample), snapshot_now_ms())
                .map_err(map_rejection)?,
            None => (PointSnapshotEntry::new(sample, snapshot_now_ms()), true),
        };
        if self.copy_binary && next.sample.update_kind == SampleUpdateKind::Observation {
            if let Some(NGValue::Binary(value)) = &next.sample.value {
                let working = value.len().checked_add(4 * mem::size_of::<usize>()).ok_or(
                    IngressError::BudgetExceeded {
                        scope: "pending ingress bytes",
                        limit: self.limit,
                    },
                )?;
                self.staging.reserve(working, self.limit)?;
            }
        }
        let bytes = sample_bytes(&next.sample);
        Ok(StagedEntry {
            next,
            old_bytes,
            old_channel_bytes,
            bytes,
            changed,
        })
    }

    /// Compact untrusted report backing before publication, after both pending
    /// and retained-state admission. Canonical SDK results transfer without copying.
    pub(super) fn compact(&mut self) -> Result<(), IngressError> {
        if !self.copy_binary {
            return Ok(());
        }
        for batch in &mut self.batches {
            for (_, entry, _) in &mut batch.staged {
                if entry.sample.update_kind != SampleUpdateKind::Observation {
                    continue;
                }
                if let Some(NGValue::Binary(value)) = &mut entry.sample.value {
                    let mut compact = Vec::new();
                    reserve_exact(&mut compact, value.len(), self.limit)?;
                    compact.extend_from_slice(value);
                    // Canonical construction promotes under this original pending admission.
                    *value = compact.into();
                }
            }
        }
        Ok(())
    }

    /// Prepare missing-point staleness under the same atomic collection owner.
    pub(super) fn push_missing(
        &mut self,
        ingress: &ChannelSampleIngress,
        runtime: &SouthwardRuntime,
        point: &CollectionPoint,
    ) -> Result<(), IngressError> {
        let Some(snapshot) = runtime.device_snapshots.get(&point.device_id) else {
            return Ok(());
        };
        let Some(current) = snapshot.entry(point.point_id) else {
            return Ok(());
        };
        if current.sample.point_key != point.point_key {
            return Ok(());
        }
        if self.batches.len() == self.batches.capacity() {
            return Err(IngressError::InvalidSample {
                point_id: point.point_id,
                reason: "missing collection batch exceeded admitted cardinality",
            });
        }
        let scope = if snapshot.telemetry.contains_key(&point.point_id) {
            SnapshotScope::Telemetry
        } else if snapshot.client_attributes.contains_key(&point.point_id) {
            SnapshotScope::ClientAttribute
        } else if snapshot.shared_attributes.contains_key(&point.point_id) {
            SnapshotScope::SharedAttribute
        } else {
            SnapshotScope::ServerAttribute
        };
        self.reserve_name(snapshot.device_name.len())?;
        if matches!(&current.sample.value, Some(NGValue::Binary(_))) {
            self.staging
                .reserve(4 * mem::size_of::<usize>(), self.limit)?;
        }
        let old_bytes = current
            .allocation
            .as_ref()
            .map_or(0, |allocation| allocation.bytes);
        let old_channel_bytes = current
            .allocation
            .as_ref()
            .filter(|allocation| Arc::ptr_eq(&allocation.channel, &ingress.retained_budget))
            .map_or(0, |allocation| allocation.bytes);
        let mut next = current.clone();
        let stale = current.sample.with_freshness(Freshness::Stale, Utc::now());
        let changed = next
            .apply(&stale, snapshot_now_ms())
            .map_err(map_rejection)?;
        let bytes = sample_bytes(&next.sample);
        let mut staged = Vec::new();
        reserve_exact(&mut staged, 1, self.limit)?;
        staged.push((scope, next, bytes));
        self.batches.push(PreparedBatch {
            device_id: point.device_id,
            device_name: snapshot.device_name.as_ref().to_owned(),
            staged,
            old_bytes,
            old_channel_bytes,
            new_bytes: bytes,
            changed_samples: usize::from(changed),
        });
        Ok(())
    }
}

/// Checked layout in the same byte domain as all pending ingress owners.
fn array_bytes<T>(count: usize, limit: usize) -> Result<usize, IngressError> {
    Layout::array::<T>(count)
        .map(|layout| layout.size())
        .map_err(|_| IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            limit,
        })
}

/// The standard Global Vec contract is checked before filling an admitted buffer.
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
    use super::*;
    use bytes::Bytes;
    use ng_gateway_runtime::admission::ByteBudget;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Observe the real Bytes allocation owner at its last-reference destructor.
    struct TrackedBinary {
        /// Actual payload exposed through Bytes.
        bytes: [u8; 2],
        /// Credit that must remain held during this destructor.
        budget: ByteBudget,
        /// Records the last-reference destruction observed by the test.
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

    /// Native material retires under admission before the canonical batch rolls back.
    #[test]
    fn actual_prepared_binary_owner_retires_before_pending_credit_on_rollback(
    ) -> Result<(), IngressError> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let staging = budget.reserve(4096).ok_or(IngressError::BudgetExceeded {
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
        let canonical = value.as_ref().into();
        drop(value);
        assert!(retired.load(Ordering::Acquire));
        let sample = PointSample::observed(
            7,
            Arc::from("point-7"),
            NGValue::Binary(canonical),
            Utc::now(),
        );
        let owner = PreparedBatches {
            batches: vec![PreparedBatch {
                device_id: 10,
                device_name: "device".into(),
                staged: vec![(
                    SnapshotScope::Telemetry,
                    PointSnapshotEntry::new(sample, 0),
                    0,
                )],
                old_bytes: 0,
                old_channel_bytes: 0,
                new_bytes: 0,
                changed_samples: 1,
            }],
            limit: 4096,
            copy_binary: false,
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
