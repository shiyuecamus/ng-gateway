//! Temporary vectors and streaming output retain exact original-domain backing credit.

use super::{DecodeScope, Decoded};
use crate::{EncodingResult, Error, StatusCode};
use ng_gateway_runtime::admission::ByteLease;
use std::io;
use std::{alloc::Layout, fmt, mem};

/// Mutable staging storage never exposes a Vec capable of bypassing capacity admission.
pub struct StagedVec<T> {
    /// Allocation storage retires before its retained capacity credit.
    values: Vec<T>,
    /// This exact original-domain lease covers the complete current capacity.
    lease: ByteLease,
    /// Maximum number of staged elements, independent of the byte-domain limit.
    limit: usize,
}

impl<T> StagedVec<T> {
    /// Bind empty storage to the actual caller's domain without creating a replacement pool.
    pub fn new(scope: &DecodeScope, limit: usize) -> EncodingResult<Self> {
        Ok(Self {
            values: Vec::new(),
            lease: scope.allocation_lease()?,
            limit,
        })
    }

    /// Reserve the old-plus-new peak before replacing the backing allocation.
    pub fn reserve(&mut self, required: usize) -> Result<(), StatusCode> {
        if required > self.limit {
            return Err(StatusCode::BadEncodingLimitsExceeded);
        }
        if required <= self.values.capacity() {
            return Ok(());
        }
        let doubled = self
            .values
            .capacity()
            .checked_mul(2)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let capacity = required.max(doubled).min(self.limit);
        let layout =
            Layout::array::<T>(capacity).map_err(|_| StatusCode::BadEncodingLimitsExceeded)?;
        let mut replacement = ByteLease::new(self.lease.budget().clone());
        if !replacement.grow(layout.size()) {
            return Err(StatusCode::BadEncodingLimitsExceeded);
        }
        self.values
            .try_reserve_exact(capacity - self.values.len())
            .map_err(|_| StatusCode::BadOutOfMemory)?;
        // The pinned Global allocator reports the requested Vec layout exactly.
        // Credit for the previous allocation retires only after replacement completed.
        self.lease = replacement;
        if mem::size_of::<T>() != 0 && self.values.capacity() != capacity {
            return Err(StatusCode::BadInternalError);
        }
        Ok(())
    }

    /// Reserve the slot and any growth peak before invoking the element factory.
    pub fn push_with(&mut self, build: impl FnOnce() -> EncodingResult<T>) -> EncodingResult<()> {
        let required = self.values.len().checked_add(1).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Staged vector length overflow",
            )
        })?;
        self.reserve(required)
            .map_err(|status| Error::new(status, "Staged vector exceeds original admission"))?;
        self.values.push(build()?);
        Ok(())
    }

    /// Admit a known complete batch once before invoking any of its element factories.
    pub fn fill_with(
        &mut self,
        count: usize,
        mut build: impl FnMut() -> EncodingResult<T>,
    ) -> EncodingResult<()> {
        let required = self.values.len().checked_add(count).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Staged batch length overflow",
            )
        })?;
        self.reserve(required)
            .map_err(|status| Error::new(status, "Staged batch exceeds original admission"))?;
        for _ in 0..count {
            self.values.push(build()?);
        }
        Ok(())
    }

    /// Removing a value never releases capacity which the staging owner still retains.
    pub(crate) fn pop(&mut self) -> Option<T> {
        self.values.pop()
    }

    /// Remove an owned element while retaining the vector's actual backing credit.
    pub fn swap_remove(&mut self, index: usize) -> Option<T> {
        if index < self.values.len() {
            Some(self.values.swap_remove(index))
        } else {
            None
        }
    }

    /// Existing slots may change without exposing unadmitted capacity growth.
    pub(crate) fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.values
    }

    /// Borrow staged elements while retaining their actual backing owner.
    pub fn as_slice(&self) -> &[T] {
        &self.values
    }

    /// Borrow the original domain of this capacity-only staging allocation.
    pub fn allocation_budget(&self) -> &ng_gateway_runtime::admission::ByteBudget {
        self.lease.budget()
    }

    /// Transfer only the real surviving vector allocation into its next owner.
    pub fn finish(self) -> EncodingResult<Decoded<Vec<T>>> {
        let Self { values, lease, .. } = self;
        Decoded::try_from((values, lease))
    }
}

impl<T> AsMut<[T]> for StagedVec<T> {
    fn as_mut(&mut self) -> &mut [T] {
        &mut self.values
    }
}

/// A consuming iterator retains the actual vector backing until its final drop.
pub struct StagedIntoIter<T> {
    values: std::vec::IntoIter<T>,
    lease: ByteLease,
}

impl<T> IntoIterator for StagedVec<T> {
    type Item = T;
    type IntoIter = StagedIntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        let Self { values, lease, .. } = self;
        StagedIntoIter {
            values: values.into_iter(),
            lease,
        }
    }
}

impl<T> Iterator for StagedIntoIter<T> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        self.values.next()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.values.size_hint()
    }
}
impl<T> ExactSizeIterator for StagedIntoIter<T> {}
impl<T> std::iter::FusedIterator for StagedIntoIter<T> {}

impl<T> StagedIntoIter<T> {
    /// Borrow the original authority while this iterator still retains its backing.
    pub fn allocation_budget(&self) -> &ng_gateway_runtime::admission::ByteBudget {
        self.lease.budget()
    }
}

impl<T> fmt::Debug for StagedVec<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StagedVec")
            .field("length", &self.values.len())
            .field("capacity", &self.values.capacity())
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

/// Count-bounded FIFO slots retain exact physical backing credit independently of payload owners.
/// Shrinking changes the logical limit without allocating or refunding retained spare slots.
/// Growth admits the complete old-plus-new backing peak before moving any element.
pub struct AdmittedRing<T> {
    slots: Vec<Option<T>>,
    head: usize,
    length: usize,
    capacity: usize,
    limit: usize,
    lease: ByteLease,
}

impl<T> AdmittedRing<T> {
    /// Reserve the actual optional-slot layout before allocating its backing.
    pub fn new(scope: &DecodeScope, capacity: usize, limit: usize) -> EncodingResult<Self> {
        if capacity > limit {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "FIFO capacity exceeds its count bound",
            ));
        }
        let layout = Layout::array::<Option<T>>(capacity).map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "FIFO slot layout overflow",
            )
        })?;
        let mut lease = scope.allocation_lease()?;
        if !lease.grow(layout.size()) {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "FIFO slots exceed original byte admission",
            ));
        }
        let mut slots = Vec::new();
        slots.try_reserve_exact(capacity).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Cannot allocate admitted FIFO slots",
            )
        })?;
        if mem::size_of::<Option<T>>() != 0 && slots.capacity() != capacity {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "FIFO backing differs from admitted slot layout",
            ));
        }
        slots.resize_with(capacity, || None);
        Ok(Self {
            slots,
            head: 0,
            length: 0,
            capacity,
            limit,
            lease,
        })
    }

    /// Current stored element count.
    pub fn len(&self) -> usize {
        self.length
    }
    /// Whether the FIFO contains no element.
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }
    /// Effective element count limit, independent of retained spare allocation.
    pub fn capacity(&self) -> usize {
        self.capacity
    }
    /// Borrow the original aggregate domain retained by the actual slot allocation.
    pub fn allocation_budget(&self) -> &ng_gateway_runtime::admission::ByteBudget {
        self.lease.budget()
    }
    fn index(&self, offset: usize) -> usize {
        let tail = self.slots.len() - self.head;
        if offset >= tail {
            offset - tail
        } else {
            self.head + offset
        }
    }
    /// Borrow one logical FIFO position while retaining its actual slot allocation.
    pub fn get(&self, offset: usize) -> Option<&T> {
        if offset >= self.length {
            None
        } else {
            self.slots[self.index(offset)].as_ref()
        }
    }

    /// Traverse live entries in FIFO order without allocating a second index.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> {
        (0..self.length).filter_map(|offset| self.get(offset))
    }

    /// Remove one logical position while retaining backing and remaining order.
    pub fn remove(&mut self, offset: usize) -> Option<T> {
        if offset >= self.length {
            return None;
        }
        let index = self.index(offset);
        let value = self.slots[index].take();
        for position in offset + 1..self.length {
            let from = self.index(position);
            let to = self.index(position - 1);
            self.slots[to] = self.slots[from].take();
        }
        self.length -= 1;
        value
    }

    /// Filter in one bounded pass within already admitted storage.
    /// Predicate unwinding leaves a valid ring containing all unexamined payloads.
    pub fn retain(&mut self, mut keep: impl FnMut(&T) -> bool) {
        let count = self.length;
        for _ in 0..count {
            let Some(value) = self.pop_front() else {
                break;
            };
            if keep(&value) {
                self.insert_back(value);
            }
        }
    }

    /// Validate the complete staged batch before publishing its first element.
    pub fn append_staged(&mut self, values: StagedVec<T>) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            values.allocation_budget(),
            self.lease.budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "FIFO batch belongs to another byte domain",
            ));
        }
        if values.as_slice().len() > self.capacity - self.length {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "FIFO batch exceeds admitted free slots",
            ));
        }
        for value in values {
            self.insert_back(value);
        }
        Ok(())
    }

    /// Borrow the oldest queued element without moving its payload owner.
    pub fn front(&self) -> Option<&T> {
        if self.is_empty() {
            None
        } else {
            self.slots[self.head].as_ref()
        }
    }
    /// Borrow the newest queued element without moving its payload owner.
    pub fn back(&self) -> Option<&T> {
        if self.is_empty() {
            None
        } else {
            self.slots[self.index(self.length - 1)].as_ref()
        }
    }
    /// Mutate only the oldest existing element; capacity cannot escape this owner.
    pub fn front_mut(&mut self) -> Option<&mut T> {
        if self.is_empty() {
            None
        } else {
            self.slots[self.head].as_mut()
        }
    }
    /// Mutate only the newest existing element; capacity cannot escape this owner.
    pub fn back_mut(&mut self) -> Option<&mut T> {
        if self.is_empty() {
            None
        } else {
            let index = self.index(self.length - 1);
            self.slots[index].as_mut()
        }
    }
    /// Insert into an already admitted slot, or return the intact rejected owner when full.
    pub fn push_back(&mut self, value: T) -> Result<(), T> {
        if self.length == self.capacity {
            return Err(value);
        }
        self.insert_back(value);
        Ok(())
    }
    /// Restore the intact oldest owner after an uncommitted operation.
    pub fn push_front(&mut self, value: T) -> Result<(), T> {
        if self.length == self.capacity {
            return Err(value);
        }
        self.head = if self.head == 0 {
            self.slots.len() - 1
        } else {
            self.head - 1
        };
        self.slots[self.head] = Some(value);
        self.length += 1;
        Ok(())
    }

    /// Apply oldest-sent eviction atomically within fixed admitted slots.
    pub fn push_back_evict_oldest(&mut self, value: T) -> Result<Option<T>, T> {
        if self.capacity == 0 {
            return Err(value);
        }
        let evicted = if self.length == self.capacity {
            self.pop_front()
        } else {
            None
        };
        self.insert_back(value);
        Ok(evicted)
    }

    fn insert_back(&mut self, value: T) {
        let index = self.index(self.length);
        self.slots[index] = Some(value);
        self.length += 1;
    }
    /// Transfer the oldest payload owner while retaining the still-allocated FIFO backing.
    pub fn pop_front(&mut self) -> Option<T> {
        if self.is_empty() {
            return None;
        }
        let value = self.slots[self.head].take();
        self.head = self.index(1);
        self.length -= 1;
        value
    }
    /// Transfer the newest payload owner while retaining the still-allocated FIFO backing.
    pub fn pop_back(&mut self) -> Option<T> {
        if self.is_empty() {
            return None;
        }
        let index = self.index(self.length - 1);
        self.length -= 1;
        self.slots[index].take()
    }
    /// Resize the count limit; rejected growth leaves contents, order and configuration intact.
    /// Return the number discarded according to the caller's explicit oldest/newest policy.
    pub fn resize(&mut self, capacity: usize, discard_oldest: bool) -> EncodingResult<usize> {
        if capacity > self.limit {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "FIFO capacity exceeds its original count bound",
            ));
        }
        if capacity > self.slots.len() {
            let scope = DecodeScope::new(self.lease.budget());
            let mut replacement = Self::new(&scope, capacity, self.limit)?;
            while let Some(value) = self.pop_front() {
                replacement.insert_back(value);
            }
            *self = replacement;
            return Ok(0);
        }
        let discarded = self.length.saturating_sub(capacity);
        for _ in 0..discarded {
            if discard_oldest {
                self.pop_front();
            } else {
                self.pop_back();
            }
        }
        self.capacity = capacity;
        Ok(discarded)
    }
}

impl<T> fmt::Debug for AdmittedRing<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AdmittedRing")
            .field("length", &self.length)
            .field("capacity", &self.capacity)
            .field("allocated_slots", &self.slots.len())
            .field("count_bound", &self.limit)
            .field("retained_bytes", &self.lease.bytes())
            .finish_non_exhaustive()
    }
}

/// An I/O adapter preserves the exact quota error without allocating an I/O error payload.
pub struct ByteBuffer {
    /// The actual streaming output owns its capacity and original admission.
    storage: StagedVec<u8>,
    /// Preserve the first resource failure across an external codec's I/O error mapping.
    failure: Option<StatusCode>,
}

impl ByteBuffer {
    /// Bound serialized raw bytes in the same domain as their final body.
    pub fn new(scope: &DecodeScope, limit: usize) -> EncodingResult<Self> {
        Ok(Self {
            storage: StagedVec::new(scope, limit)?,
            failure: None,
        })
    }

    /// A codec's generic I/O error must not hide the original admission refusal.
    pub fn failure(&self) -> Option<StatusCode> {
        self.failure
    }

    /// Publish output only after a complete successful serialization.
    pub fn finish(self) -> EncodingResult<Decoded<Vec<u8>>> {
        if let Some(status) = self.failure {
            return Err(Error::new(
                status,
                "Raw body output exceeded original admission",
            ));
        }
        self.storage.finish()
    }
}

impl io::Write for ByteBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.failure.is_some() {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        let result = self
            .storage
            .values
            .len()
            .checked_add(bytes.len())
            .ok_or(StatusCode::BadEncodingLimitsExceeded)
            .and_then(|length| self.storage.reserve(length));
        if let Err(status) = result {
            self.failure = Some(status);
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        self.storage.values.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.failure.is_some() {
            Err(io::ErrorKind::OutOfMemory.into())
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod consuming_staging_tests {
    use super::*;
    use ng_gateway_runtime::admission::ByteBudget;
    use std::sync::Arc;

    #[test]
    fn consumed_staging_keeps_actual_backing_until_iterator_drop() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(16).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = DecodeScope::new(&budget);
        let mut staged = StagedVec::new(&scope, 2)?;
        staged.fill_with(2, || Ok(42u8))?;
        let held = budget.used_bytes();
        let mut iterator = staged.into_iter();
        assert!(ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            iterator.allocation_budget(),
            &budget
        ));
        assert_eq!(iterator.next(), Some(42));
        assert_eq!(iterator.next(), Some(42));
        assert_eq!(iterator.next(), None);
        assert_eq!(budget.used_bytes(), held);
        drop(iterator);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn ring_wraparound_growth_refusal_and_count_shrink_keep_real_backing_credit(
    ) -> EncodingResult<()> {
        let slot = mem::size_of::<Option<u32>>();
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(slot * 8).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = DecodeScope::new(&budget);
        let mut ring = AdmittedRing::new(&scope, 3, 8)?;
        for value in [0u32, 1, 2] {
            assert!(ring.push_back(value).is_ok());
        }
        assert_eq!(ring.push_back(99), Err(99));
        assert_eq!(ring.pop_front(), Some(0));
        assert_eq!(ring.pop_front(), Some(1));
        assert!(ring.push_back(3).is_ok());
        assert!(ring.push_back(4).is_ok());
        assert_eq!(ring.front(), Some(&2));
        assert_eq!(ring.back(), Some(&4));
        let pressure = budget
            .reserve(budget.limit() - budget.used_bytes())
            .expect("fill remaining byte quota");
        assert!(
            matches!(ring.resize(5, true), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(ring.capacity(), 3);
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.front(), Some(&2));
        assert_eq!(ring.back(), Some(&4));
        drop(pressure);
        ring.resize(5, true)?;
        assert_eq!(
            budget.used_bytes(),
            slot * 5 + ByteBudget::control_bytes().expect("root layout")
        );
        assert!(ring.push_back(5).is_ok());
        assert!(ring.push_back(6).is_ok());
        assert_eq!(ring.resize(2, true)?, 3);
        assert_eq!(ring.front(), Some(&5));
        assert_eq!(ring.back(), Some(&6));
        assert_eq!(
            budget.used_bytes(),
            slot * 5 + ByteBudget::control_bytes().expect("root layout"),
            "spare backing remains physically allocated"
        );
        let pressure = budget
            .reserve(budget.limit() - budget.used_bytes())
            .expect("fill remaining byte quota");
        ring.resize(4, false)?;
        assert!(ring.push_back(7).is_ok());
        assert_eq!(ring.resize(1, false)?, 2);
        assert_eq!(ring.front(), Some(&5));
        assert_eq!(ring.resize(0, true)?, 1);
        assert!(ring.is_empty());
        assert_eq!(ring.push_back(8), Err(8));
        drop(ring);
        assert_eq!(
            budget.used_bytes(),
            slot * 3 + ByteBudget::control_bytes().expect("root layout")
        );
        drop(pressure);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    struct RingProbe {
        budget: ByteBudget,
        dropped: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Drop for RingProbe {
        fn drop(&mut self) {
            assert!(
                self.budget.used_bytes()
                    >= mem::size_of::<Self>() + ByteBudget::control_bytes().expect("root layout"),
                "payload retired after its actual backing credit"
            );
            self.dropped
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn ring_retires_payload_before_slots_and_extracted_owner_outlives_buffer() -> EncodingResult<()>
    {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let scope = DecodeScope::new(&budget);
        let mut ring = AdmittedRing::new(&scope, 2, 2)?;
        for _ in 0..2 {
            let payload = DecodeScope::new(&budget);
            payload.reserve_array::<RingProbe>(1)?;
            let value = payload.finish(Box::new(RingProbe {
                budget: budget.clone(),
                dropped: Arc::clone(&dropped),
            }));
            assert!(ring.push_back(value).is_ok());
        }
        let extracted = ring.pop_front().expect("oldest admitted payload");
        drop(ring);
        assert_eq!(dropped.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            budget.used_bytes(),
            mem::size_of::<RingProbe>() + ByteBudget::control_bytes().expect("root layout")
        );
        drop(extracted);
        assert_eq!(dropped.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let denied = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        assert!(
            matches!(AdmittedRing::<u32>::new(&DecodeScope::new(&denied), 1, 1),
            Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert!(matches!(AdmittedRing::<u32>::new(&scope, 3, 2),
            Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded));
        assert_eq!(
            denied.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn ring_ordered_removal_restore_and_retention_need_no_extra_quota() -> EncodingResult<()> {
        let slot = mem::size_of::<Option<u32>>();
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(slot * 4).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut ring = AdmittedRing::new(&DecodeScope::new(&budget), 4, 4)?;
        for value in [0, 1, 2, 3] {
            assert!(ring.push_back(value).is_ok());
        }
        assert_eq!(ring.pop_front(), Some(0));
        assert_eq!(ring.pop_front(), Some(1));
        for value in [4, 5] {
            assert!(ring.push_back(value).is_ok());
        }
        assert_eq!(budget.used_bytes(), budget.limit());
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), [2, 3, 4, 5]);
        assert_eq!(ring.remove(1), Some(3));
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), [2, 4, 5]);
        assert_eq!(ring.push_front(3), Ok(()));
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), [3, 2, 4, 5]);
        assert_eq!(ring.remove(2), Some(4));
        ring.retain(|value| value % 2 == 0);
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), [2]);
        assert_eq!(ring.push_front(6), Ok(()));
        for value in [7, 8] {
            assert!(ring.push_back(value).is_ok());
        }
        assert_eq!(ring.push_back_evict_oldest(9), Ok(Some(6)));
        assert_eq!(ring.iter().rev().copied().collect::<Vec<_>>(), [9, 8, 7, 2]);
        assert_eq!(ring.remove(usize::MAX), None);
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(ring);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let mut empty = AdmittedRing::<u32>::new(&DecodeScope::new(&budget), 0, 0)?;
        assert_eq!(empty.push_front(7), Err(7));
        assert_eq!(empty.push_back_evict_oldest(8), Err(8));
        assert_eq!(empty.remove(0), None);
        assert_eq!(empty.iter().count(), 0);
        Ok(())
    }

    #[test]
    fn ring_staged_commit_checks_complete_batch_before_first_move() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = DecodeScope::new(&budget);
        let mut ring = AdmittedRing::new(&scope, 3, 3)?;
        assert!(ring.push_back(1u32).is_ok());
        let backing = budget.used_bytes();
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut values = StagedVec::new(&DecodeScope::new(&foreign), 1)?;
        values.push_with(|| Ok(9))?;
        assert!(
            matches!(ring.append_staged(values), Err(error) if error.status() == StatusCode::BadInvalidArgument)
        );
        assert_eq!(ring.len(), 1);
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let mut values = StagedVec::new(&scope, 3)?;
        for value in [2u32, 3, 4] {
            values.push_with(|| Ok(value))?;
        }
        assert!(
            matches!(ring.append_staged(values), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(ring.len(), 1);
        assert_eq!(budget.used_bytes(), backing);
        let mut values = StagedVec::new(&scope, 2)?;
        for value in [2u32, 3] {
            values.push_with(|| Ok(value))?;
        }
        ring.append_staged(values)?;
        assert_eq!(
            budget.used_bytes(),
            backing,
            "dead staging backing must retire after the committed batch"
        );
        assert_eq!(ring.get(0), Some(&1));
        assert_eq!(ring.get(1), Some(&2));
        assert_eq!(ring.get(2), Some(&3));
        assert_eq!(ring.get(3), None);
        for value in [1u32, 2, 3] {
            assert_eq!(ring.pop_front(), Some(value));
        }
        drop(ring);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
