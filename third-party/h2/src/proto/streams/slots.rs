//! Bounded protocol slot capacity over the official Slab implementation.
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use slab::Slab;
use std::{io, mem::size_of, ops};

/// Protocol slots retain their original data-capacity reservation until retirement.
#[derive(Debug)]
pub(super) struct SlabStorage<T> {
    /// Data drops before the original source and its backing receipt.
    slab: Slab<T>,
    /// Capture the exact connection source once, including across threads.
    original: Option<ByteBudget>,
    /// Logical data slots are bounded independently of private Slab metadata.
    reserved_slots: usize,
    /// Vacant slots retain the original capacity reservation.
    receipt: Option<ByteLease>,
}

impl<T> SlabStorage<T> {
    /// Capture an already selected source without allocating slot data.
    pub(super) fn new(original: Option<&ByteBudget>) -> Self {
        Self {
            slab: Slab::new(),
            original: original.cloned(),
            reserved_slots: 0,
            receipt: None,
        }
    }

    /// Admit logical capacity before publishing another protocol event or stream.
    /// Real backing growth conservatively retains both old and new data capacity.
    pub(super) fn prepare_insert(&mut self) -> io::Result<()> {
        if self.len() < self.reserved_slots {
            return Ok(());
        }
        let capacity = self
            .reserved_slots
            .checked_mul(2)
            .ok_or(io::ErrorKind::OutOfMemory)?
            .max(1);
        let bytes = capacity
            .checked_mul(size_of::<T>().max(1))
            .filter(|bytes| *bytes <= isize::MAX as usize)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        if capacity <= self.slab.capacity() {
            if let Some(receipt) = self.receipt.as_mut() {
                if !receipt.grow(bytes.saturating_sub(receipt.bytes())) {
                    return Err(io::ErrorKind::OutOfMemory.into());
                }
            }
            self.reserved_slots = capacity;
            return Ok(());
        }
        let receipt = self
            .original
            .as_ref()
            .map(|original| original.reserve(bytes).ok_or(io::ErrorKind::OutOfMemory))
            .transpose()?;
        self.slab.reserve_exact(capacity - self.slab.len());
        // Native replacement completed before retiring the old data-capacity
        // reservation. Private entry layout is not measured here.
        self.receipt = receipt;
        self.reserved_slots = capacity;
        Ok(())
    }

    /// Publish only after a reusable or newly admitted native slot is present.
    pub(super) fn insert(&mut self, value: T) -> io::Result<usize> {
        self.prepare_insert()?;
        Ok(self.slab.insert(value))
    }

    /// Live slot count is independent of retained native backing.
    pub(super) fn len(&self) -> usize {
        self.slab.len()
    }

    /// An empty store still retains its complete native array receipt.
    #[cfg(feature = "unstable")]
    pub(super) fn is_empty(&self) -> bool {
        self.slab.is_empty()
    }

    /// Resolve an existing slot without allocating.
    pub(super) fn get(&self, key: usize) -> Option<&T> {
        self.slab.get(key)
    }

    /// Mutate a slot without exposing unchecked native growth.
    pub(super) fn get_mut(&mut self, key: usize) -> Option<&mut T> {
        self.slab.get_mut(key)
    }

    /// Preserve native free-list reuse and charged capacity when removing data.
    pub(super) fn remove(&mut self, key: usize) -> T {
        self.slab.remove(key)
    }
}

/// Index only existing native slots without exposing allocation-capable storage.
impl<T> ops::Index<usize> for SlabStorage<T> {
    type Output = T;
    fn index(&self, index: usize) -> &Self::Output {
        &self.slab[index]
    }
}

/// Mutate only an existing slot; all backing growth stays behind admission.
impl<T> ops::IndexMut<usize> for SlabStorage<T> {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        &mut self.slab[index]
    }
}

#[cfg(test)]
mod tests {
    use super::SlabStorage;
    use ng_gateway_runtime::admission::ByteBudget;
    use std::{io, mem::size_of, thread};

    #[test]
    fn full_original_refuses_before_native_backing_and_recovers() -> io::Result<()> {
        let original = ByteBudget::try_new(65536)?;
        let baseline = original.used_bytes();
        let mut slots = SlabStorage::new(Some(&original));
        let held = original
            .reserve(original.limit() - baseline)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let error = slots
            .insert(42usize)
            .expect_err("full original must refuse slots");
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
        assert_eq!(slots.slab.capacity(), 0);
        assert_eq!(slots.len(), 0);
        assert_eq!(original.used_bytes(), original.limit());
        drop(held);
        let key = slots.insert(42)?;
        assert_eq!(key, 0);
        assert_eq!(original.used_bytes() - baseline, size_of::<usize>());
        assert_eq!(slots.reserved_slots, 1);
        drop(slots);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn growth_admits_whole_new_array_while_old_values_remain() -> io::Result<()> {
        let original = ByteBudget::try_new(65536)?;
        let baseline = original.used_bytes();
        let mut slots = SlabStorage::new(Some(&original));
        let first = slots.insert(7usize)?;
        let old_charge = original.used_bytes() - baseline;
        let next_bytes = 2 * size_of::<usize>();
        let native_capacity_before = slots.slab.capacity();
        let held = original
            .reserve(original.limit() - original.used_bytes() - (next_bytes - 1))
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let charged_before = original.used_bytes();
        let error = slots
            .insert(8)
            .expect_err("complete replacement peak must be admitted");
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
        assert_eq!(slots.get(first), Some(&7));
        assert_eq!(slots.len(), 1);
        assert_eq!(slots.slab.capacity(), native_capacity_before);
        assert_eq!(slots.reserved_slots, 1);
        assert_eq!(original.used_bytes(), charged_before);
        drop(held);
        assert_eq!(original.used_bytes() - baseline, old_charge);
        let second = slots.insert(8)?;
        assert_eq!(second, 1);
        assert_eq!(slots.get(first), Some(&7));
        assert_eq!(slots.get(second), Some(&8));
        assert_eq!(original.used_bytes() - baseline, next_bytes);
        assert_eq!(slots.reserved_slots, 2);
        drop(slots);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn vacant_native_slots_reuse_capacity_under_full_original() -> io::Result<()> {
        let original = ByteBudget::try_new(65536)?;
        let baseline = original.used_bytes();
        let mut slots = SlabStorage::new(Some(&original));
        let first = slots.insert(10usize)?;
        let charged = original.used_bytes();
        assert_eq!(slots.remove(first), 10);
        assert_eq!(original.used_bytes(), charged);
        let held = original
            .reserve(original.limit() - charged)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        assert_eq!(slots.insert(11)?, first);
        assert_eq!(original.used_bytes(), original.limit());
        assert_eq!(slots.remove(first), 11);
        drop(held);
        assert_eq!(original.used_bytes(), charged);
        drop(slots);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn zero_sized_events_still_have_a_finite_original_capacity() -> io::Result<()> {
        let original = ByteBudget::try_new(65536)?;
        let baseline = original.used_bytes();
        let mut slots = SlabStorage::<()>::new(Some(&original));
        let held = original
            .reserve(original.limit() - baseline - 3)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        slots.insert(())?;
        slots.insert(())?;
        assert!(
            matches!(slots.insert(()), Err(error) if error.kind() == io::ErrorKind::OutOfMemory)
        );
        assert_eq!(slots.len(), 2);
        assert_eq!(slots.reserved_slots, 2);
        drop(slots);
        assert_eq!(original.used_bytes(), baseline + held.bytes());
        drop(held);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn captured_original_retires_slots_on_actual_other_thread() -> io::Result<()> {
        let original = ByteBudget::try_new(65536)?;
        let baseline = original.used_bytes();
        let mut slots = SlabStorage::new(Some(&original));
        slots.insert(17usize)?;
        assert!(original.used_bytes() > baseline);
        thread::spawn(move || {
            assert_eq!(slots.remove(0), 17);
            drop(slots);
        })
        .join()
        .map_err(|_| io::Error::other("native slot retirement thread failed"))?;
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
}
