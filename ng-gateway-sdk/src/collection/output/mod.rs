//! Before-allocation ownership of collection projection and final host results.

use super::{
    invalid, CollectionContext, CollectionOutcome, CollectionPoint, PointCollectionResult,
    PointCollectionStatus,
};
use crate::{
    admission::ByteLease,
    error::{DriverError, DriverResult},
    northward::{
        model::{AttributeData, TelemetryData},
        NorthwardData,
    },
    southward::types::DataPointType,
};

use chrono::{DateTime, Utc};
use ng_gateway_models::{
    sample::{PointSample, SampleUpdateKind},
    value::NGValue,
};
use std::{alloc::Layout, collections::HashMap, mem, sync::Arc};
use tokio::sync::OwnedSemaphorePermit;

/// A complete configured envelope; sample capacity never grows during projection.
struct Group {
    /// Configured business-device identity.
    device_id: i32,
    /// Configured telemetry or attribute namespace.
    kind: DataPointType,
    /// Exact owned envelope name.
    name: String,
    /// Capacity admitted for every expected point in this envelope.
    samples: [Vec<PointSample>; 3],
}

/// Every temporary and final collection allocation precedes its byte lease.
struct Storage {
    /// Next likely projection, including sparse IDs in canonical order.
    next_point: usize,
    /// Number of projections attempted in device and scope order, including misses.
    next_projection: usize,
    /// Working envelopes until final materialization.
    groups: Vec<Group>,
    /// Final envelopes with reserved capacity from the original admission.
    data: Vec<NorthwardData>,
    /// Complete host-issued expected coverage.
    coverage: Vec<PointCollectionResult>,
    /// Native ownership retained until payload destruction.
    permits: Vec<OwnedSemaphorePermit>,
    /// Shared host backing outlives all sample references and is charged once.
    materials: Vec<NGValue>,
    /// Original authority and canonical metadata, dropped after sample storage.
    context: CollectionContext,
    /// Committed variable heap layouts, excluding already charged containers.
    sample_heap: usize,
    /// Complete variable backing retained by materials rather than individual aliases.
    material_heap: usize,
    /// A failed shared projection cannot publish a partial alias group.
    phase: ProjectionPhase,
}

/// One explicit material scope prevents accidental reuse or nested alias contexts.
enum ProjectionPhase {
    Building,
    Sharing {
        material: Option<usize>,
        uses: usize,
    },
    Failed,
}

/// A projection owner acquired before constructing containers or point values.
pub struct CollectionOutput {
    /// Allocated payload and preparation storage.
    storage: Storage,
    /// Byte credit is the last owned field to retire.
    lease: ByteLease,
}

/// Keep an incoming native permit behind the payload even when attachment fails.
struct PendingPermit {
    /// Payload must be destroyed before rejecting the incoming permit.
    output: CollectionOutput,
    /// Incoming native owner has not yet entered the reserved permit vector.
    permit: Option<OwnedSemaphorePermit>,
}

/// A factory result is destroyed before unused working credit is returned.
struct PendingSample<'a> {
    /// Newly allocated factory material, destroyed before rollback.
    sample: Option<PointSample>,
    /// Exclusive access prevents another projection from changing the charge.
    lease: &'a mut ByteLease,
    /// Charge to retain after temporary material is destroyed.
    before: usize,
}

/// New material dies before failed factory credit is returned.
struct PendingValue<'a> {
    /// Newly constructed wire backing.
    value: Option<NGValue>,
    /// Exclusive charge while the factory and compaction run.
    lease: &'a mut ByteLease,
    /// Charge retained after temporary material destruction.
    before: usize,
}

impl Drop for PendingValue<'_> {
    fn drop(&mut self) {
        drop(self.value.take());
        self.lease.shrink_to(self.before);
    }
}

impl Drop for PendingSample<'_> {
    fn drop(&mut self) {
        drop(self.sample.take());
        self.lease.shrink_to(self.before);
    }
}

impl PendingSample<'_> {
    /// Count owned variable layouts; the canonical key remains in the shared plan owner.
    fn heap_bytes(&self, shared_value: bool) -> DriverResult<usize> {
        let sample = self
            .sample
            .as_ref()
            .ok_or_else(|| invalid("projection sample is absent"))?;
        let arc_bytes = |length| {
            Layout::new::<[usize; 2]>()
                .extend(Layout::array::<u8>(length).ok()?)
                .ok()
                .map(|(layout, _)| layout.pad_to_align().size())
        };
        let mut total = if shared_value {
            0
        } else {
            sample
                .value
                .as_ref()
                .map_or(Some(0), NGValue::retained_heap_bytes)
                .ok_or_else(DriverError::collection_output_capacity_exhausted)?
        };
        if let Some(source) = &sample.origin.source_id {
            total = total
                .checked_add(
                    arc_bytes(source.len())
                        .ok_or_else(DriverError::collection_output_capacity_exhausted)?,
                )
                .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
        }
        for raw in [
            sample.source_quality.raw.as_ref(),
            sample
                .time_quality
                .as_ref()
                .and_then(|quality| quality.raw.as_ref()),
        ]
        .into_iter()
        .flatten()
        {
            total = total
                .checked_add(
                    arc_bytes(raw.protocol.len())
                        .ok_or_else(DriverError::collection_output_capacity_exhausted)?,
                )
                .and_then(|bytes| bytes.checked_add(arc_bytes(raw.bytes.len())?))
                .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
        }
        Ok(total)
    }
}

impl CollectionOutput {
    /// Current admitted working bytes, for an independent native association quota.
    pub fn admitted_bytes(&self) -> usize {
        self.lease.bytes()
    }

    /// Admit routing, envelope and complete sample capacity before native projection.
    /// Device names are borrowed while planning and copied only after byte admission.
    pub fn new<'a, I>(
        context: &CollectionContext,
        devices: I,
        native_permits: usize,
    ) -> DriverResult<Self>
    where
        I: ExactSizeIterator<Item = (i32, &'a str)>,
    {
        context.remaining()?;
        let count = context.plan.points.len();
        let device_count = devices.len();
        let initial = array_bytes::<(i32, &str)>(device_count)?;
        let mut lease = context
            .plan
            .pending_budget
            .reserve(initial)
            .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
        // Locals created after lease are destroyed before it on every rejected plan.
        let mut names = Vec::new();
        reserve_exact(&mut names, device_count)?;
        for device in devices {
            if names.len() == device_count {
                return Err(invalid("device iterator exceeded its admitted cardinality"));
            }
            names.push(device);
        }
        if names.len() != device_count {
            return Err(invalid("device iterator changed its admitted cardinality"));
        }
        context.remaining()?;
        if !names.is_sorted_by_key(|(id, _)| *id) {
            names.sort_unstable_by_key(|(id, _)| *id);
        }
        if names
            .windows(2)
            .any(|pair| pair[0].0 == pair[1].0 && pair[0].1 != pair[1].1)
        {
            return Err(invalid("one collection device has conflicting names"));
        }
        names.dedup_by_key(|(id, _)| *id);
        let groups_count = context.plan.envelopes.len();
        // Both inputs are now monotonic. Scan names once per admission pass,
        // including devices with both telemetry and attribute envelopes.
        let destinations = || {
            let names = names.as_slice();
            let mut cursor = 0;
            context.plan.envelopes.iter().map(move |layout| {
                while names
                    .get(cursor)
                    .is_some_and(|entry| entry.0 < layout.device_id)
                {
                    cursor += 1;
                }
                let name = names
                    .get(cursor)
                    .filter(|entry| entry.0 == layout.device_id)
                    .ok_or_else(|| invalid("expected collection device has no admitted name"))?;
                Ok::<_, DriverError>((layout, name.1))
            })
        };
        let mut name_bytes = 0_usize;
        for destination in destinations() {
            name_bytes = name_bytes
                .checked_add(destination?.1.len())
                .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
        }
        let additional = [
            array_bytes::<Group>(groups_count)?,
            array_bytes::<PointSample>(count)?,
            array_bytes::<PointCollectionResult>(count)?,
            array_bytes::<NorthwardData>(groups_count)?,
            array_bytes::<OwnedSemaphorePermit>(native_permits)?,
            name_bytes,
        ]
        .into_iter()
        .try_fold(0_usize, |sum, bytes| sum.checked_add(bytes))
        .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
        context.remaining()?;
        if !lease.grow(additional) {
            return Err(DriverError::collection_output_capacity_exhausted());
        }
        let mut groups = Vec::new();
        reserve_exact(&mut groups, groups_count)?;
        for destination in destinations() {
            context.remaining()?;
            let (layout, name) = destination?;
            let mut samples = [Vec::new(), Vec::new(), Vec::new()];
            for (group, count) in samples.iter_mut().zip(layout.counts) {
                reserve_exact(group, count)?;
            }
            groups.push(Group {
                device_id: layout.device_id,
                kind: layout.kind,
                name: name.to_owned(),
                samples,
            });
        }
        let mut coverage = Vec::new();
        reserve_exact(&mut coverage, count)?;
        coverage.extend(
            context
                .plan
                .points
                .iter()
                .map(|point| PointCollectionResult {
                    point_id: point.point_id,
                    status: PointCollectionStatus::Missing,
                }),
        );
        let mut data = Vec::new();
        reserve_exact(&mut data, groups_count)?;
        let mut permits = Vec::new();
        reserve_exact(&mut permits, native_permits)?;
        let names_bytes = array_bytes::<(i32, &str)>(device_count)?;
        drop(names);
        lease.shrink_to(lease.bytes() - names_bytes);
        context.remaining()?;
        Ok(Self {
            storage: Storage {
                next_point: 0,
                next_projection: 0,
                context: context.clone(),
                groups,
                data,
                coverage,
                permits,
                materials: Vec::new(),
                sample_heap: 0,
                material_heap: 0,
                phase: ProjectionPhase::Building,
            },
            lease,
        })
    }

    /// Run a value factory only after admitting its maximum simultaneous heap layouts.
    /// Returning no sample preserves explicit missing coverage for a rejected native value.
    pub fn project<F>(
        &mut self,
        point_id: i32,
        maximum_working_bytes: usize,
        make: F,
    ) -> DriverResult<()>
    where
        F: FnOnce(&CollectionPoint) -> DriverResult<Option<PointSample>>,
    {
        if matches!(self.storage.phase, ProjectionPhase::Failed) {
            return Err(invalid("shared projection owner has failed"));
        }
        self.storage.context.remaining()?;
        let plan = &self.storage.context.plan;
        let index = if plan
            .points
            .get(self.storage.next_point)
            .is_some_and(|p| p.point_id == point_id)
        {
            self.storage.next_point
        } else if let Some(index) = plan
            .projection_ordinal(self.storage.next_projection)
            .filter(|&index| plan.points[index].point_id == point_id)
        {
            index
        } else {
            plan.point_index(point_id).ok_or_else(|| {
                invalid("projection point is outside expected collection coverage")
            })?
        };
        self.project_bound(index, maximum_working_bytes, make)
    }

    /// Project a physical alias whose ordinal was bound before protocol ordering.
    /// Reject mismatched and out-of-range ordinals before evaluating the factory.
    pub fn project_at<F>(
        &mut self,
        ordinal: usize,
        point_id: i32,
        maximum_working_bytes: usize,
        make: F,
    ) -> DriverResult<()>
    where
        F: FnOnce(&CollectionPoint) -> DriverResult<Option<PointSample>>,
    {
        if matches!(self.storage.phase, ProjectionPhase::Failed) {
            return Err(invalid("shared projection owner has failed"));
        }
        self.storage.context.remaining()?;
        if self
            .storage
            .context
            .plan
            .points
            .get(ordinal)
            .is_none_or(|p| p.point_id != point_id)
        {
            return Err(invalid(
                "projection ordinal differs from expected collection coverage",
            ));
        }
        self.project_bound(ordinal, maximum_working_bytes, make)
    }

    fn project_bound<F>(
        &mut self,
        index: usize,
        maximum_working_bytes: usize,
        make: F,
    ) -> DriverResult<()>
    where
        F: FnOnce(&CollectionPoint) -> DriverResult<Option<PointSample>>,
    {
        let plan = &self.storage.context.plan;
        self.storage.next_point = index + 1;
        self.storage.next_projection = self.storage.next_projection.saturating_add(1);
        if self.storage.coverage[index].status != PointCollectionStatus::Missing {
            return Err(invalid("collection projected the same point twice"));
        }
        let expected = &plan.points[index];
        let before = self.lease.bytes();
        if !self.lease.grow(maximum_working_bytes) {
            return Err(DriverError::collection_output_capacity_exhausted());
        }
        let mut pending = PendingSample {
            sample: None,
            lease: &mut self.lease,
            before,
        };
        pending.sample = make(expected)?;
        self.storage.context.remaining()?;
        let Some(sample) = pending.sample.as_ref() else {
            return Ok(());
        };
        if sample.point_id != expected.point_id
            || !Arc::ptr_eq(&sample.point_key, &expected.point_key)
        {
            return Err(invalid(
                "projection did not retain its canonical point identity",
            ));
        }
        let shared_value = match self.storage.phase {
            ProjectionPhase::Sharing {
                material: Some(material),
                ..
            } => match (&self.storage.materials[material], sample.value.as_ref()) {
                (NGValue::String(owner), Some(NGValue::String(value))) => Arc::ptr_eq(owner, value),
                (NGValue::Binary(owner), Some(NGValue::Binary(value))) => {
                    owner.shares_backing(value)
                }
                _ => false,
            },
            _ => false,
        };
        let retained = pending.heap_bytes(shared_value)?;
        if retained > maximum_working_bytes {
            return Err(invalid("projection exceeded its admitted working heap"));
        }
        let sample = pending
            .sample
            .take()
            .ok_or_else(|| invalid("admitted projection sample disappeared"))?;
        let retained_total = before
            .checked_add(retained)
            .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
        pending.before = retained_total;
        self.storage.sample_heap = self
            .storage
            .sample_heap
            .checked_add(retained)
            .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
        let group = plan.envelope_index(index);
        self.storage.coverage[index].status = match sample.update_kind {
            SampleUpdateKind::Observation => PointCollectionStatus::Observed,
            SampleUpdateKind::Freshness | SampleUpdateKind::SourceGap => {
                PointCollectionStatus::Unavailable
            }
        };
        self.storage.groups[group].samples[expected.scope.envelope_group()].push(sample);
        if shared_value {
            if let ProjectionPhase::Sharing { uses, .. } = &mut self.storage.phase {
                *uses += 1;
            }
        }
        Ok(())
    }

    /// Admit one wire backing and retain it behind every referring alias.
    /// Only the callback's extra per-sample evidence is charged by project.
    pub fn with_shared_value<M, F>(
        &mut self,
        maximum_working_bytes: usize,
        make: M,
        apply: F,
    ) -> DriverResult<()>
    where
        M: FnOnce() -> DriverResult<NGValue>,
        F: FnOnce(&mut Self, &NGValue) -> DriverResult<()>,
    {
        self.storage.context.remaining()?;
        if !matches!(self.storage.phase, ProjectionPhase::Building) {
            return Err(invalid(
                "shared material scopes cannot nest or follow failure",
            ));
        }
        if maximum_working_bytes > 0
            && self.storage.materials.len() == self.storage.materials.capacity()
        {
            let required = self
                .storage
                .materials
                .len()
                .checked_add(1)
                .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
            let capacity = required
                .checked_next_power_of_two()
                .map(|capacity| capacity.min(self.storage.context.plan.points.len()))
                .filter(|capacity| *capacity >= required)
                .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
            let new_bytes = array_bytes::<NGValue>(capacity)?;
            let old_bytes = array_bytes::<NGValue>(self.storage.materials.capacity())?;
            let before = self.lease.bytes();
            if !self.lease.grow(new_bytes) {
                return Err(DriverError::collection_output_capacity_exhausted());
            }
            if self
                .storage
                .materials
                .try_reserve_exact(capacity - self.storage.materials.len())
                .is_err()
            {
                self.lease.shrink_to(before);
                return Err(DriverError::collection_output_capacity_exhausted());
            }
            if self.storage.materials.capacity() != capacity {
                self.storage.phase = ProjectionPhase::Failed;
                return Err(invalid("material allocator changed its capacity contract"));
            }
            self.lease.shrink_to(self.lease.bytes() - old_bytes);
        }
        let before = self.lease.bytes();
        if !self.lease.grow(maximum_working_bytes) {
            return Err(DriverError::collection_output_capacity_exhausted());
        }
        self.storage.phase = ProjectionPhase::Failed;
        let mut pending = PendingValue {
            value: None,
            lease: &mut self.lease,
            before,
        };
        pending.value = Some(make()?);
        self.storage.context.remaining()?;
        let value = pending
            .value
            .as_mut()
            .ok_or_else(|| invalid("shared wire value is absent"))?;
        let retained = value
            .retained_heap_bytes()
            .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
        if retained > maximum_working_bytes {
            return Err(invalid("shared wire backing exceeded working admission"));
        }
        let value = pending
            .value
            .take()
            .ok_or_else(|| invalid("shared wire value disappeared"))?;
        pending.before = before
            .checked_add(retained)
            .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
        drop(pending);
        let material = if retained > 0 {
            let index = self.storage.materials.len();
            self.storage.materials.push(value.clone());
            self.storage.material_heap = self
                .storage
                .material_heap
                .checked_add(retained)
                .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
            Some(index)
        } else {
            None
        };
        self.storage.phase = ProjectionPhase::Sharing { material, uses: 0 };
        let result = apply(self, &value);
        drop(value);
        let used = match self.storage.phase {
            ProjectionPhase::Sharing { uses, .. } => uses,
            _ => 0,
        };
        if let Err(error) = result {
            self.storage.phase = ProjectionPhase::Failed;
            return Err(error);
        }
        if material.is_some() && used == 0 {
            drop(self.storage.materials.pop());
            self.storage.material_heap -= retained;
            self.lease.shrink_to(self.lease.bytes() - retained);
        }
        self.storage.phase = ProjectionPhase::Building;
        Ok(())
    }

    /// Attach native ownership without allocating or releasing its payload on rejection.
    pub fn with_permit(self, permit: OwnedSemaphorePermit) -> DriverResult<Self> {
        let mut pending = PendingPermit {
            output: self,
            permit: Some(permit),
        };
        if pending.output.storage.permits.len() == pending.output.storage.permits.capacity() {
            return Err(invalid(
                "native permit exceeds its admitted collection cardinality",
            ));
        }
        let permit = pending
            .permit
            .take()
            .ok_or_else(|| invalid("native permit disappeared"))?;
        pending.output.storage.permits.push(permit);
        Ok(pending.output)
    }

    /// Transfer the same lease into host disposition after destroying planning storage.
    pub fn finish(mut self, timestamp: DateTime<Utc>) -> DriverResult<CollectionOutcome> {
        if !matches!(self.storage.phase, ProjectionPhase::Building) {
            return Err(invalid(
                "unfinished shared projection cannot produce a host result",
            ));
        }
        self.storage.context.remaining()?;
        for group in self.storage.groups.drain(..) {
            if group.samples.iter().all(Vec::is_empty) {
                continue;
            }
            let [first, shared, server] = group.samples;
            self.storage.data.push(match group.kind {
                DataPointType::Telemetry => NorthwardData::Telemetry(TelemetryData {
                    device_id: group.device_id,
                    device_name: group.name,
                    timestamp,
                    values: first,
                    metadata: HashMap::new(),
                }),
                DataPointType::Attribute => NorthwardData::Attributes(AttributeData {
                    device_id: group.device_id,
                    device_name: group.name,
                    timestamp,
                    client_attributes: first,
                    shared_attributes: shared,
                    server_attributes: server,
                }),
            });
        }
        let mut retained = array_bytes::<NorthwardData>(self.storage.data.capacity())?
            .checked_add(array_bytes::<PointCollectionResult>(
                self.storage.coverage.capacity(),
            )?)
            .and_then(|bytes| {
                bytes.checked_add(
                    array_bytes::<OwnedSemaphorePermit>(self.storage.permits.capacity()).ok()?,
                )
            })
            .and_then(|bytes| bytes.checked_add(self.storage.sample_heap))
            .and_then(|bytes| bytes.checked_add(self.storage.material_heap))
            .and_then(|bytes| {
                bytes.checked_add(array_bytes::<NGValue>(self.storage.materials.capacity()).ok()?)
            })
            .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
        for envelope in &self.storage.data {
            let (name, capacities) = match envelope {
                NorthwardData::Telemetry(value) => {
                    (&value.device_name, [value.values.capacity(), 0, 0])
                }
                NorthwardData::Attributes(value) => (
                    &value.device_name,
                    [
                        value.client_attributes.capacity(),
                        value.shared_attributes.capacity(),
                        value.server_attributes.capacity(),
                    ],
                ),
                _ => return Err(invalid("collection output has a non-sample envelope")),
            };
            retained = retained
                .checked_add(name.capacity())
                .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
            for capacity in capacities {
                retained = retained
                    .checked_add(array_bytes::<PointSample>(capacity)?)
                    .ok_or_else(DriverError::collection_output_capacity_exhausted)?;
            }
        }
        drop(mem::take(&mut self.storage.groups));
        if !self.lease.shrink_to(retained) {
            return Err(invalid(
                "retained collection layout exceeds its original admission",
            ));
        }
        Ok(CollectionOutcome {
            identity: self.storage.context.identity,
            data: self.storage.data,
            coverage: self.storage.coverage,
            permits: self.storage.permits,
            _materials: self.storage.materials,
            plan_owner: self.storage.context.plan,
            byte_quota: None,
            result_lease: self.lease,
        })
    }
}

/// Validate a collection allocation layout before requesting it from Rust Global.
fn array_bytes<T>(count: usize) -> DriverResult<usize> {
    Layout::array::<T>(count)
        .map(|layout| layout.size())
        .map_err(|_| DriverError::collection_output_capacity_exhausted())
}

/// Supported Rust Global capacity is verified, never inferred from vector length.
fn reserve_exact<T>(values: &mut Vec<T>, count: usize) -> DriverResult<()> {
    values
        .try_reserve_exact(count)
        .map_err(|_| DriverError::collection_output_capacity_exhausted())?;
    if values.capacity() != count {
        return Err(invalid(
            "collection allocator changed its declared capacity contract",
        ));
    }
    Ok(())
}

impl DriverError {
    /// A fixed diagnostic does not duplicate untrusted projection material.
    fn collection_output_capacity_exhausted() -> Self {
        Self::ResourceExhausted {
            resource: "collection projection bytes".into(),
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/projected_groups.rs"]
mod projected_groups;
