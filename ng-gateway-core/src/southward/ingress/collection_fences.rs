//! Session-owned, admitted point-to-attempt authority with reusable descriptor capacity.

use crate::southward::index::{RuntimeIndex, RuntimePointSlice};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use ng_gateway_sdk::{collection::CollectionPoint, ingress::IngressError};
use std::{
    alloc::Layout,
    fmt::{Debug, Formatter, Result as FmtResult},
    mem,
    sync::Arc,
};

/// Zero means that no queued polling attempt may replace this point.
#[derive(Clone, Copy)]
struct Fence {
    point_id: i32,
    attempt: u64,
}

/// Capacity remains admitted until the session resets or the actual owner drops.
pub(super) struct CollectionFences {
    entries: Vec<Fence>,
    limit: usize,
    /// Last field: descriptor backing is destroyed before its admission.
    lease: ByteLease,
}

impl Debug for CollectionFences {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("CollectionFences")
            .field("points", &self.entries.len())
            .field("retained_bytes", &self.lease.bytes())
            .finish_non_exhaustive()
    }
}

/// A rejected replacement dies before temporary allocation credit returns.
struct PendingFences<'a> {
    entries: Vec<Fence>,
    lease: &'a mut ByteLease,
    before: usize,
}

impl Drop for PendingFences<'_> {
    fn drop(&mut self) {
        drop(mem::take(&mut self.entries));
        self.lease.shrink_to(self.before);
    }
}

impl CollectionFences {
    /// Capture the real gateway domain without allocating unused descriptors.
    pub(super) fn new(budget: &ByteBudget) -> Result<Self, IngressError> {
        Ok(Self {
            entries: Vec::new(),
            limit: budget.limit(),
            lease: budget.reserve(0).ok_or(IngressError::Unavailable)?,
        })
    }

    /// Claim canonical sorted points atomically after admitting any new capacity.
    pub(super) fn register<I, F>(
        &mut self,
        points: &[CollectionPoint],
        attempt: u64,
        configured: F,
    ) -> Result<(), IngressError>
    where
        I: Iterator<Item = i32>,
        F: FnOnce() -> (usize, I),
    {
        if attempt == 0
            || points.first().is_some_and(|point| point.point_id <= 0)
            || points
                .windows(2)
                .any(|pair| pair[0].point_id >= pair[1].point_id)
        {
            return Err(IngressError::Unavailable);
        }
        let mut cursor = 0usize;
        let mut missing = false;
        for point in points {
            match self.locate(cursor, point.point_id) {
                Ok(index) => cursor = index + 1,
                Err(_) => {
                    missing = true;
                    break;
                }
            }
        }
        if !missing {
            let mut cursor = 0usize;
            for point in points {
                let index = self
                    .locate(cursor, point.point_id)
                    .map_err(|_| IngressError::Unavailable)?;
                self.entries[index].attempt = attempt;
                cursor = index + 1;
            }
            return Ok(());
        }
        // Build the complete channel configuration once. Incrementally copying
        // a whole table for each small collector group would be quadratic.
        let (count, configured) = configured();
        let bytes = Layout::array::<Fence>(count)
            .map_err(|_| self.capacity())?
            .size();
        let before = self.lease.bytes();
        if !self.lease.grow(bytes) {
            return Err(self.capacity());
        }
        let limit = self.limit;
        let mut next = PendingFences {
            entries: Vec::new(),
            lease: &mut self.lease,
            before,
        };
        next.entries
            .try_reserve_exact(count)
            .map_err(|_| IngressError::BudgetExceeded {
                scope: "collection fences",
                limit,
            })?;
        if next.entries.capacity() != count {
            return Err(IngressError::Unavailable);
        }
        for point_id in configured {
            if point_id <= 0 || next.entries.len() == count {
                return Err(IngressError::Unavailable);
            }
            next.entries.push(Fence {
                point_id,
                attempt: 0,
            });
        }
        if next.entries.len() != count {
            return Err(IngressError::Unavailable);
        }
        next.entries.sort_unstable_by_key(|entry| entry.point_id);
        if next
            .entries
            .windows(2)
            .any(|pair| pair[0].point_id == pair[1].point_id)
        {
            return Err(IngressError::Unavailable);
        }
        let mut existing = self.entries.iter().peekable();
        for entry in &mut next.entries {
            while existing
                .peek()
                .is_some_and(|old| old.point_id < entry.point_id)
            {
                let _ = existing.next();
            }
            if let Some(old) = existing.peek().filter(|old| old.point_id == entry.point_id) {
                entry.attempt = old.attempt;
            }
        }
        let mut cursor = 0usize;
        for point in points {
            let offset = next.entries[cursor..]
                .binary_search_by_key(&point.point_id, |entry| entry.point_id)
                .map_err(|_| IngressError::Unavailable)?;
            let index = cursor + offset;
            next.entries[index].attempt = attempt;
            cursor = index + 1;
        }
        let replacement = mem::take(&mut next.entries);
        next.before = next.lease.bytes();
        drop(next);
        drop(mem::replace(&mut self.entries, replacement));
        if !self.lease.shrink_to(bytes) {
            return Err(IngressError::Unavailable);
        }
        Ok(())
    }

    /// Adjacent canonical points use a linear cursor; sparse groups use binary lookup.
    fn locate(&self, cursor: usize, point_id: i32) -> Result<usize, usize> {
        if self
            .entries
            .get(cursor)
            .is_some_and(|entry| entry.point_id == point_id)
        {
            return Ok(cursor);
        }
        self.entries[cursor..]
            .binary_search_by_key(&point_id, |entry| entry.point_id)
            .map(|index| cursor + index)
            .map_err(|index| cursor + index)
    }

    /// Old completions cannot regain authority after a newer attempt or push.
    pub(super) fn is_current(&self, point_id: i32, attempt: u64) -> bool {
        attempt != 0
            && self
                .entries
                .binary_search_by_key(&point_id, |entry| entry.point_id)
                .ok()
                .is_some_and(|index| self.entries[index].attempt == attempt)
    }

    /// Retire authority while retaining already admitted reusable capacity.
    pub(super) fn invalidate(&mut self, point_id: i32) {
        if let Ok(index) = self
            .entries
            .binary_search_by_key(&point_id, |entry| entry.point_id)
        {
            self.entries[index].attempt = 0;
        }
    }

    /// Reset frees actual descriptor storage before returning its entire charge.
    pub(super) fn clear(&mut self) {
        drop(mem::take(&mut self.entries));
        self.lease.shrink_to(0);
    }

    fn capacity(&self) -> IngressError {
        IngressError::BudgetExceeded {
            scope: "collection fences",
            limit: self.limit,
        }
    }
}

/// Borrow configured Arc slices without allocating an intermediate point catalogue.
pub(super) struct ConfiguredPointIds<'a> {
    index: &'a RuntimeIndex,
    devices: Option<Arc<[i32]>>,
    device: usize,
    points: Option<RuntimePointSlice>,
    point: usize,
}

impl<'a> ConfiguredPointIds<'a> {
    /// Capture only this channel's device identity slice.
    pub(super) fn new(index: &'a RuntimeIndex, channel_id: i32) -> Self {
        Self {
            index,
            devices: index
                .channel_devices
                .get(&channel_id)
                .map(|devices| Arc::clone(devices.value())),
            device: 0,
            points: None,
            point: 0,
        }
    }
}

impl Clone for ConfiguredPointIds<'_> {
    fn clone(&self) -> Self {
        Self {
            index: self.index,
            devices: self.devices.as_ref().map(Arc::clone),
            device: self.device,
            points: self.points.as_ref().map(Arc::clone),
            point: self.point,
        }
    }
}

impl Iterator for ConfiguredPointIds<'_> {
    type Item = i32;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(point) = self
                .points
                .as_ref()
                .and_then(|points| points.get(self.point))
            {
                self.point += 1;
                return Some(point.id());
            }
            let device = *self.devices.as_deref()?.get(self.device)?;
            self.device += 1;
            self.points = self.index.device_points_slice(device);
            self.point = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_models::key::{PointKey, SnapshotScope};
    use ng_gateway_sdk::{
        admission::ByteBudget as AdmissionByteBudget,
        collection::plan::{CollectionPlan, CollectionPointSpec},
        southward::types::DataPointType,
    };
    use std::{cell::Cell, error::Error, iter, num::NonZeroU32};

    fn plan(ids: &[i32]) -> Result<Arc<CollectionPlan>, Box<dyn Error>> {
        Ok(CollectionPlan::new(
            ids.iter().map(|id| CollectionPointSpec {
                key: PointKey::new(*id as u32, NonZeroU32::MIN),
                device_id: 10,
                point_id: *id,
                point_key: "point",
                kind: DataPointType::Telemetry,
                scope: SnapshotScope::Telemetry,
            }),
            {
                let root = AdmissionByteBudget::control_bytes().expect("test root layout");
                AdmissionByteBudget::try_new(root.checked_add(8192).expect("test quota total"))
                    .expect("test budget admission")
            },
        )?)
    }

    /// A failed merge preserves unrelated claims; admitted capacity remains reusable.
    #[test]
    fn growth_denial_is_atomic_and_existing_capacity_works_at_the_full_limit(
    ) -> Result<(), Box<dyn Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut fences = CollectionFences::new(&budget)?;
        fences.register(plan(&[7, 9])?.points(), 1, || (2, [7, 9].into_iter()))?;
        let retained = budget.used_bytes();
        let occupied = budget
            .reserve(budget.limit() - retained)
            .ok_or("remaining credit")?;
        assert!(matches!(
            fences.register(plan(&[8, 9])?.points(), 2, || (
                4,
                [7, 8, 9, 11].into_iter()
            )),
            Err(IngressError::BudgetExceeded {
                scope: "collection fences",
                ..
            })
        ));
        assert!(fences.is_current(7, 1));
        assert!(fences.is_current(9, 1));
        assert!(!fences.is_current(8, 2));
        fences.register(plan(&[9])?.points(), 3, || (0, iter::empty()))?;
        assert!(fences.is_current(7, 1));
        assert!(fences.is_current(9, 3));
        fences.invalidate(9);
        assert!(!fences.is_current(9, 3));
        assert!(!fences.is_current(9, 0));
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(occupied);
        fences.register(plan(&[8, 9, 11])?.points(), 4, || {
            (4, [7, 8, 9, 11].into_iter())
        })?;
        assert!(fences.is_current(7, 1));
        for id in [8, 9, 11] {
            assert!(fences.is_current(id, 4));
        }
        fences.clear();
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        fences.register(plan(&[12])?.points(), 5, || (1, iter::once(12)))?;
        assert!(!fences.is_current(7, 1));
        assert!(fences.is_current(12, 5));
        drop(fences);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    /// Many separate groups share one configured descriptor allocation, even at full quota.
    #[test]
    fn distinct_groups_discover_configuration_once_and_reuse_it_at_full_quota(
    ) -> Result<(), Box<dyn Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(8192).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut fences = CollectionFences::new(&budget)?;
        let discoveries = Cell::new(0usize);
        let configured = || {
            discoveries.set(discoveries.get() + 1);
            (128, (1..=128).rev())
        };
        fences.register(plan(&[128])?.points(), 1, configured)?;
        let occupied = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or("remaining quota")?;
        for id in (1..128).rev() {
            fences.register(plan(&[id])?.points(), 2, configured)?;
            assert!(fences.is_current(id, 2));
            assert_eq!(budget.used_bytes(), budget.limit());
        }
        assert_eq!(
            discoveries.get(),
            1,
            "each group rebuilt or scanned the channel configuration"
        );
        assert!(fences.is_current(128, 1));
        drop(occupied);
        fences.clear();
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
