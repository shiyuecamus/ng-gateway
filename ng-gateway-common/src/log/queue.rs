//! The host log FIFO retains its actual backing in the original byte domain.

use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use std::{
    alloc::Layout,
    collections::VecDeque,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    num::NonZeroUsize,
};

/// A role-local FIFO whose count limit is sampled for each incoming payload.
pub(super) struct Queue<T> {
    /// Destroy queued values and free their slots before returning backing credit.
    items: VecDeque<T>,
    /// Credit for the actual retained slots, including slots that are empty.
    backing: Option<ByteLease>,
}

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Self {
            items: VecDeque::new(),
            backing: None,
        }
    }
}

impl<T> Queue<T> {
    /// Publish an item, evicting the oldest values only after all fallible growth succeeds.
    pub(super) fn enqueue(
        &mut self,
        original: &ByteBudget,
        limit: NonZeroUsize,
        item: T,
    ) -> StdResult<()> {
        if self
            .backing
            .as_ref()
            .is_some_and(|backing| !backing.is_admitted_by(original))
        {
            return Err(StdErrorKind::InvalidInput.into());
        }

        let limit = limit.get();
        let required = self.items.len().min(limit - 1) + 1;
        if required > self.items.capacity() {
            self.grow(original, required, limit)?;
        }

        while self.items.len() >= limit {
            self.items.pop_front();
        }
        self.items.push_back(item);
        Ok(())
    }

    /// Admit a complete replacement while the prior allocation is still live and charged.
    fn grow(&mut self, original: &ByteBudget, required: usize, limit: usize) -> StdResult<()> {
        let preferred = required
            .max(self.items.capacity().saturating_mul(2))
            .min(limit);
        let reservation = Layout::array::<T>(preferred)
            .ok()
            .and_then(|layout| original.reserve(layout.size()));
        let (capacity, backing) = match reservation {
            Some(backing) => (preferred, backing),
            None if preferred > required => {
                let layout = Layout::array::<T>(required).map_err(|_| StdErrorKind::OutOfMemory)?;
                let backing = original
                    .reserve(layout.size())
                    .ok_or(StdErrorKind::OutOfMemory)?;
                (required, backing)
            }
            None => return Err(StdErrorKind::OutOfMemory.into()),
        };

        let mut items = VecDeque::new();
        items
            .try_reserve_exact(capacity)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if items.capacity() != capacity {
            return Err(StdErrorKind::InvalidData.into());
        }
        // Growth requires an extra slot, so append fits the admitted replacement without growing.
        items.append(&mut self.items);
        drop(mem::replace(
            self,
            Self {
                items,
                backing: Some(backing),
            },
        ));
        Ok(())
    }

    /// Transfer the oldest value while retaining the backing for reuse.
    pub(super) fn pop_front(&mut self) -> Option<T> {
        self.items.pop_front()
    }

    /// Report whether the consumer has any queued work left.
    pub(super) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    #[cfg(test)]
    /// Count queued values without granting access to the underlying storage.
    pub(super) fn len(&self) -> usize {
        self.items.len()
    }

    #[cfg(test)]
    /// Observe the receipt retained for the allocated slots.
    pub(super) fn backing_bytes(&self) -> usize {
        self.backing.as_ref().map_or(0, ByteLease::bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::Queue;
    use ng_gateway_runtime::admission::ByteBudget;
    use std::{
        io::{ErrorKind as StdErrorKind, Result as StdResult},
        mem::size_of,
        num::NonZeroUsize,
    };

    const TWO: NonZeroUsize = NonZeroUsize::new(2).expect("positive queue limit");
    const THREE: NonZeroUsize = NonZeroUsize::new(3).expect("positive queue limit");
    const FOUR: NonZeroUsize = NonZeroUsize::new(4).expect("positive queue limit");
    const SLOT: usize = size_of::<u32>();

    #[test]
    fn growth_preserves_fifo() -> StdResult<()> {
        let root = ByteBudget::control_bytes()?;
        let original = ByteBudget::try_new(root + (2 + 3) * SLOT)?;
        let mut queue = Queue::default();
        queue.enqueue(&original, TWO, 1u32)?;
        queue.enqueue(&original, TWO, 2)?;
        queue.enqueue(&original, TWO, 3)?;
        let (front, wrapped) = queue.items.as_slices();
        assert_eq!((front, wrapped), (&[2][..], &[3][..]));
        let old_slots = front.as_ptr();
        let held = original.reserve(1).ok_or(StdErrorKind::OutOfMemory)?;

        let refused = queue.enqueue(&original, THREE, 4);
        assert!(matches!(refused, Err(error) if error.kind() == StdErrorKind::OutOfMemory));
        assert_eq!(queue.items.capacity(), 2);
        assert_eq!(queue.items.as_slices().0.as_ptr(), old_slots);
        assert!(queue.items.iter().copied().eq([2, 3]));
        assert_eq!(queue.backing_bytes(), 2 * SLOT);
        assert_eq!(original.used_bytes(), root + 2 * SLOT + 1);

        drop(held);
        queue.enqueue(&original, THREE, 4)?;
        assert!(queue.items.iter().copied().eq([2, 3, 4]));
        assert_eq!(queue.backing_bytes(), 3 * SLOT);
        assert_eq!(original.used_bytes(), root + 3 * SLOT);
        drop(queue);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    #[test]
    fn growth_falls_back() -> StdResult<()> {
        let root = ByteBudget::control_bytes()?;
        let original = ByteBudget::try_new(root + (2 + 3) * SLOT)?;
        let mut queue = Queue::default();
        for value in [1u32, 2, 3] {
            queue.enqueue(&original, FOUR, value)?;
        }
        assert_eq!(queue.items.capacity(), 3);
        assert_eq!(queue.backing_bytes(), 3 * SLOT);
        assert!(queue.items.iter().copied().eq([1, 2, 3]));
        assert_eq!(original.used_bytes(), root + 3 * SLOT);
        Ok(())
    }

    #[test]
    fn full_queue_reuses_backing() -> StdResult<()> {
        let root = ByteBudget::control_bytes()?;
        let original = ByteBudget::try_new(root + (1 + 2) * SLOT)?;
        let mut queue = Queue::default();
        queue.enqueue(&original, TWO, 1u32)?;
        queue.enqueue(&original, TWO, 2)?;
        let held = original.reserve(SLOT).ok_or(StdErrorKind::OutOfMemory)?;
        assert_eq!(original.used_bytes(), original.limit());

        queue.enqueue(&original, TWO, 3)?;
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.pop_front(), Some(2));
        assert_eq!(queue.pop_front(), Some(3));
        assert!(queue.is_empty());
        assert_eq!(queue.backing_bytes(), 2 * SLOT);
        assert_eq!(original.used_bytes(), original.limit());
        drop(held);
        drop(queue);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    #[test]
    fn shrink_keeps_newest() -> StdResult<()> {
        let root = ByteBudget::control_bytes()?;
        let original = ByteBudget::try_new(root + (2 + 3) * SLOT)?;
        let mut queue = Queue::default();
        for value in [1u32, 2, 3] {
            queue.enqueue(&original, THREE, value)?;
        }
        queue.enqueue(&original, TWO, 4)?;
        assert_eq!(queue.pop_front(), Some(3));
        assert_eq!(queue.pop_front(), Some(4));
        assert!(queue.is_empty());
        assert_eq!(queue.items.capacity(), 3);
        assert_eq!(original.used_bytes(), root + 3 * SLOT);
        drop(queue);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    #[test]
    fn foreign_budget_is_refused() -> StdResult<()> {
        let root = ByteBudget::control_bytes()?;
        let original = ByteBudget::try_new(root + (1 + 2) * SLOT)?;
        let foreign = ByteBudget::try_new(original.limit())?;
        let mut queue = Queue::default();
        queue.enqueue(&original, TWO, 1u32)?;
        queue.enqueue(&original, TWO, 2)?;
        assert_eq!(queue.pop_front(), Some(1));

        let refused = queue.enqueue(&foreign, TWO, 3);
        assert!(matches!(refused, Err(error) if error.kind() == StdErrorKind::InvalidInput));
        assert_eq!(queue.pop_front(), Some(2));
        assert!(queue.is_empty());
        assert_eq!(original.used_bytes(), root + 2 * SLOT);
        assert_eq!(foreign.used_bytes(), root);
        Ok(())
    }
}
