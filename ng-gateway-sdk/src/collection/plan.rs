//! One admitted immutable expected-point plan shared by requests and final results.

use super::{invalid, CollectionPoint, PointCollectionResult, PointCollectionStatus};
use crate::{
    admission::{ByteBudget, ByteLease},
    allocation::Buffer,
    error::{DriverError, DriverResult},
    southward::{types::DataPointType, CollectItem},
};
use ng_gateway_models::key::{PointKey, SnapshotScope};

use std::{
    alloc::Layout,
    fmt::{Debug, Formatter, Result as FmtResult},
    num::NonZeroU32,
    sync::Arc,
};

/// Borrowed configuration used to measure metadata before creating owned keys.
#[derive(Clone, Copy, Debug)]
pub struct CollectionPointSpec<'a> {
    /// Configured device identity.
    pub device_id: i32,
    /// Globally unique configured point identity.
    pub point_id: i32,
    /// Dense generational point handle assigned by the host slot directory.
    pub key: PointKey,
    /// Fixed point namespace scope determined at configuration activation.
    pub scope: SnapshotScope,
    /// Key borrowed from configuration; no owned copy exists before admission.
    pub point_key: &'a str,
    /// Configured telemetry or attribute namespace.
    pub kind: DataPointType,
}

impl<'a> From<&'a CollectionPoint> for CollectionPointSpec<'a> {
    fn from(point: &'a CollectionPoint) -> Self {
        Self {
            device_id: point.device_id,
            point_id: point.point_id,
            key: point.key,
            scope: point.scope,
            point_key: &point.point_key,
            kind: point.kind,
        }
    }
}

/// Immutable envelope layout shared by every execution of this admitted plan.
pub(super) struct EnvelopeLayout {
    pub(super) device_id: i32,
    pub(super) kind: DataPointType,
    pub(super) counts: [usize; 3],
}

/// Validated coverage whose variable metadata has one aggregate admission owner.
pub struct CollectionPlan {
    /// Canonical point order is ascending point identity, independent of source order.
    pub(super) points: Vec<CollectionPoint>,
    /// Verified spacing for direct lookup in dense or regularly spaced point sets.
    stride: Option<NonZeroU32>,
    /// Canonical envelope order, independent of protocol response order.
    pub(super) envelopes: Vec<EnvelopeLayout>,
    /// Envelope per canonical point. A single envelope needs no per-point index.
    routes: Vec<u32>,
    /// Only noncanonical envelope order needs an inverse permutation.
    projection: Vec<u32>,
    /// Original domain, shared with output allocation rather than chosen by a driver.
    pub(super) pending_budget: ByteBudget,
    /// Last field: all point descriptors and owned keys retire before their credit.
    lease: ByteLease,
}

impl Debug for CollectionPlan {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("CollectionPlan")
            .field("points", &self.points.len())
            .field("retained_bytes", &self.lease.bytes())
            .finish_non_exhaustive()
    }
}

impl CollectionPlan {
    /// Admit descriptors, immutable key backing and the shared owner before allocation.
    /// The iterator must yield the same configured values on both passes.
    pub fn new<'a, I>(configured: I, pending_budget: ByteBudget) -> DriverResult<Arc<Self>>
    where
        I: Clone + Iterator<Item = CollectionPointSpec<'a>>,
    {
        let mut count = 0usize;
        let mut keys = 0usize;
        for point in configured.clone() {
            point.validate()?;
            count = count.checked_add(1).ok_or_else(capacity)?;
            keys = keys
                .checked_add(arc_bytes(point.point_key.len())?)
                .ok_or_else(capacity)?;
        }
        let descriptors = Layout::array::<CollectionPoint>(count)
            .map_err(|_| capacity())?
            .size();
        let owner = Layout::new::<[usize; 2]>()
            .extend(Layout::new::<Self>())
            .map_err(|_| capacity())?
            .0
            .pad_to_align()
            .size();
        let bytes = owner
            .checked_add(descriptors)
            .and_then(|bytes| bytes.checked_add(keys))
            .ok_or_else(capacity)?;
        let lease = pending_budget.reserve(bytes).ok_or_else(capacity)?;
        let mut plan = Self {
            points: Vec::new(),
            stride: None,
            envelopes: Vec::new(),
            routes: Vec::new(),
            projection: Vec::new(),
            pending_budget,
            lease,
        };
        plan.points
            .try_reserve_exact(count)
            .map_err(|_| capacity())?;
        if plan.points.capacity() != count {
            return Err(invalid(
                "collection plan allocator capacity contract changed",
            ));
        }
        let mut actual_keys = 0usize;
        for point in configured {
            point.validate()?;
            if plan.points.len() == count {
                return Err(invalid(
                    "collection plan cardinality changed during admission",
                ));
            }
            actual_keys = actual_keys
                .checked_add(arc_bytes(point.point_key.len())?)
                .filter(|actual| *actual <= keys)
                .ok_or_else(capacity)?;
            plan.points.push(CollectionPoint {
                device_id: point.device_id,
                point_id: point.point_id,
                key: point.key,
                scope: point.scope,
                point_key: Arc::from(point.point_key),
                kind: point.kind,
            });
        }
        if plan.points.len() != count {
            return Err(invalid(
                "collection plan cardinality changed during admission",
            ));
        }
        // Group in place before restoring canonical coverage. Avoid a second
        // descriptor array at the exact plan admission limit.
        let group_key =
            |point: &CollectionPoint| (point.device_id, point.kind == DataPointType::Attribute);
        if !plan.points.is_sorted_by_key(group_key) {
            plan.points.sort_unstable_by_key(group_key);
        }
        let same_envelope = |a: &CollectionPoint, b: &CollectionPoint| group_key(a) == group_key(b);
        let groups = plan.points.chunk_by(same_envelope).count();
        let routes = if groups > 1 { count } else { 0 };
        let layout_bytes = Layout::array::<EnvelopeLayout>(groups)
            .map_err(|_| capacity())?
            .size()
            .checked_add(Layout::array::<u32>(routes).map_err(|_| capacity())?.size())
            .ok_or_else(capacity)?;
        if !plan.lease.grow(layout_bytes) {
            return Err(capacity());
        }
        plan.envelopes
            .try_reserve_exact(groups)
            .map_err(|_| capacity())?;
        plan.routes
            .try_reserve_exact(routes)
            .map_err(|_| capacity())?;
        if plan.envelopes.capacity() != groups || plan.routes.capacity() != routes {
            return Err(invalid("collection layout capacity changed"));
        }
        for group in plan.points.chunk_by(same_envelope) {
            let mut counts = [0; 3];
            for point in group {
                counts[point.scope.envelope_group()] += 1;
            }
            plan.envelopes.push(EnvelopeLayout {
                device_id: group[0].device_id,
                kind: group[0].kind,
                counts,
            });
        }
        if !plan.points.is_sorted_by_key(|point| point.point_id) {
            plan.points.sort_unstable_by_key(|point| point.point_id);
        }
        if plan
            .points
            .windows(2)
            .any(|pair| pair[0].point_id == pair[1].point_id)
        {
            return Err(invalid("duplicate collection point"));
        }
        if let [first, second, ..] = plan.points.as_slice() {
            let step = second.point_id.abs_diff(first.point_id);
            if plan
                .points
                .windows(2)
                .all(|pair| pair[1].point_id.abs_diff(pair[0].point_id) == step)
            {
                plan.stride = NonZeroU32::new(step);
            }
        }
        if groups > 1 {
            for point in &plan.points {
                let group = plan
                    .envelopes
                    .binary_search_by_key(&group_key(point), |layout| {
                        (layout.device_id, layout.kind == DataPointType::Attribute)
                    })
                    .map_err(|_| invalid("expected point lost its envelope"))?;
                plan.routes
                    .push(u32::try_from(group).map_err(|_| capacity())?);
            }
        }
        if !plan
            .lease
            .shrink_to(owner + descriptors + actual_keys + layout_bytes)
        {
            return Err(invalid("collection plan exceeded its admitted metadata"));
        }
        let position = |point: &CollectionPoint| {
            (
                group_key(point),
                point.scope.envelope_group(),
                point.point_id,
            )
        };
        if !plan.points.is_sorted_by_key(position) {
            let bytes = Layout::array::<u32>(count).map_err(|_| capacity())?.size();
            let end = u32::try_from(count).map_err(|_| capacity())?;
            if !plan.lease.grow(bytes) {
                return Err(capacity());
            }
            plan.projection
                .try_reserve_exact(count)
                .map_err(|_| capacity())?;
            if plan.projection.capacity() != count {
                return Err(invalid("collection projection capacity changed"));
            }
            plan.projection.extend(0..end);
            plan.projection
                .sort_unstable_by_key(|&ordinal| position(&plan.points[ordinal as usize]));
        }
        Ok(Arc::new(plan))
    }

    /// Validate the device boundary and compile directly from borrowed runtime items,
    /// assigning sequential dense slots when called outside the host slot directory.
    pub fn from_items(
        items: &[CollectItem],
        pending_budget: ByteBudget,
    ) -> DriverResult<Arc<Self>> {
        let mut next_slot = 0u32;
        Self::from_items_with_resolver(items, pending_budget, |_, _, scope| {
            let slot = next_slot;
            next_slot = next_slot.checked_add(1).ok_or_else(capacity)?;
            let key = PointKey::new(slot, NonZeroU32::MIN);
            Ok((key, scope))
        })
    }

    /// Validate the device boundary and compile using host-resolved dense `PointKey` and fixed `SnapshotScope`.
    pub fn from_items_with_resolver<F>(
        items: &[CollectItem],
        pending_budget: ByteBudget,
        mut resolve: F,
    ) -> DriverResult<Arc<Self>>
    where
        F: FnMut(i32, i32, SnapshotScope) -> DriverResult<(PointKey, SnapshotScope)>,
    {
        let mut count = 0usize;
        for (device, points) in items {
            if points.iter().any(|point| point.device_id() != device.id()) {
                return Err(invalid("collection point belongs to another device"));
            }
            count = count.checked_add(points.len()).ok_or_else(capacity)?;
        }
        let mut resolved =
            Buffer::try_with_capacity(&pending_budget, count).map_err(|_| capacity())?;
        for (device, points) in items {
            for point in points.iter() {
                let declared_scope = point.snapshot_scope();
                let (key, scope) = resolve(device.id(), point.id(), declared_scope)?;
                if scope != declared_scope {
                    return Err(invalid(
                        "collection point scope differs from its activation",
                    ));
                }
                resolved
                    .try_push_with(|| CollectionPointSpec {
                        device_id: device.id(),
                        point_id: point.id(),
                        key,
                        scope,
                        point_key: point.key(),
                        kind: point.r#type(),
                    })
                    .map_err(|_| capacity())?;
            }
        }
        Self::new(resolved.iter().copied(), pending_budget)
    }

    /// Resolve only a previously validated canonical point ordinal.
    pub(super) fn envelope_index(&self, ordinal: usize) -> usize {
        if self.envelopes.len() == 1 {
            0
        } else {
            self.routes[ordinal] as usize
        }
    }

    /// A multi-envelope plan already paid for this inverse permutation.
    /// A single envelope or globally ordered projection needs no extra table.
    pub(super) fn projection_ordinal(&self, position: usize) -> Option<usize> {
        if self.projection.is_empty() {
            (position < self.points.len()).then_some(position)
        } else {
            self.projection.get(position).map(|&index| index as usize)
        }
    }

    /// Visit the actual envelope and scope order, omitting points for which the
    /// driver reported no sample. Callers still verify each incoming dynamic identity.
    pub fn projected<'a>(&'a self, coverage: &'a [PointCollectionResult]) -> ProjectedPoints<'a> {
        ProjectedPoints {
            plan: self,
            coverage,
            position: 0,
        }
    }

    /// Borrow canonical coverage without copying keys or revalidating uniqueness.
    pub fn points(&self) -> &[CollectionPoint] {
        &self.points
    }

    /// Resolve regular strides in constant space. A gap never aliases its predecessor.
    pub fn point_index(&self, id: i32) -> Option<usize> {
        let first = self.points.first()?.point_id;
        if id < first {
            return None;
        }
        let delta = id.abs_diff(first);
        if let Some(stride) = self.stride {
            let ordinal = if stride.get() == 1 {
                delta
            } else {
                delta / stride
            };
            return self
                .points
                .get(ordinal as usize)
                .filter(|point| point.point_id == id)
                .map(|_| ordinal as usize);
        }
        if self
            .points
            .get(delta as usize)
            .is_some_and(|point| point.point_id == id)
        {
            return Some(delta as usize);
        }
        self.points
            .binary_search_by_key(&id, |point| point.point_id)
            .ok()
    }

    /// Metadata charge shared by all contexts and results retaining this plan.
    pub fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }

    /// Reject a plan imported from an unrelated gateway admission domain.
    pub fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        ByteBudget::is_same_domain(&self.pending_budget, budget)
    }
}

/// Canonical coverage ordinals in producer envelope order.
pub struct ProjectedPoints<'a> {
    plan: &'a CollectionPlan,
    coverage: &'a [PointCollectionResult],
    position: usize,
}

impl Iterator for ProjectedPoints<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(ordinal) = self.plan.projection_ordinal(self.position) {
            self.position += 1;
            if self.coverage.get(ordinal)?.status != PointCollectionStatus::Missing {
                return Some(ordinal);
            }
        }
        None
    }
}

impl CollectionPointSpec<'_> {
    /// Invalid identities never reach owned key allocation.
    fn validate(self) -> DriverResult<()> {
        if (self.scope == SnapshotScope::Telemetry) != (self.kind == DataPointType::Telemetry) {
            return Err(invalid("collection point scope and category disagree"));
        }
        if self.device_id <= 0 || self.point_id <= 0 || !self.key.is_valid() {
            return Err(invalid("invalid collection point identity"));
        }
        Ok(())
    }
}

/// Immutable Arc string layout under the supported Rust allocation contract.
fn arc_bytes(length: usize) -> DriverResult<usize> {
    Layout::new::<[usize; 2]>()
        .extend(Layout::array::<u8>(length).map_err(|_| capacity())?)
        .map(|(layout, _)| layout.pad_to_align().size())
        .map_err(|_| capacity())
}

/// Failed metadata admission cannot authorize queued collection work.
fn capacity() -> DriverError {
    DriverError::ResourceExhausted {
        resource: "collection plan metadata".into(),
    }
}
