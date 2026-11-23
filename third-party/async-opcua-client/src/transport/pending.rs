//! Fixed native pending-request slots and a compact, bounded open-addressed identifier index.

use super::core::MessageState;
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use opcua_types::StatusCode;
use std::{alloc::Layout, time::Instant};
use tracing::debug;

#[derive(Clone, Copy, Default)]
struct IndexEntry {
    key: u32,
    slot: u32,
}

enum Slot {
    Free(u32),
    Occupied {
        key: u32,
        state: MessageState,
        previous: u32,
        next: u32,
    },
}

/// Arrays are admitted once before transport IO; insertion/removal never allocates.
pub(super) struct PendingRequests {
    slots: Vec<Slot>,
    index: Vec<IndexEntry>,
    free: u32,
    active: u32,
    len: usize,
    lease: ByteLease,
}

impl PendingRequests {
    /// Preallocate exact slot and identifier arrays in the original aggregate domain.
    pub(super) fn new(capacity: usize, budget: &ByteBudget) -> Result<Self, StatusCode> {
        let sentinel = u32::try_from(capacity).map_err(|_| StatusCode::BadOutOfRange)?;
        if capacity == 0 {
            return Err(StatusCode::BadOutOfRange);
        }
        let index_len = capacity
            .checked_mul(2)
            .and_then(usize::checked_next_power_of_two)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let slots_layout =
            Layout::array::<Slot>(capacity).map_err(|_| StatusCode::BadEncodingLimitsExceeded)?;
        let index_layout = Layout::array::<IndexEntry>(index_len)
            .map_err(|_| StatusCode::BadEncodingLimitsExceeded)?;
        let bytes = slots_layout
            .size()
            .checked_add(index_layout.size())
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let lease = budget
            .reserve(bytes)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(capacity)
            .map_err(|_| StatusCode::BadOutOfMemory)?;
        let mut index = Vec::new();
        index
            .try_reserve_exact(index_len)
            .map_err(|_| StatusCode::BadOutOfMemory)?;
        if slots.capacity() != capacity || index.capacity() != index_len {
            return Err(StatusCode::BadInternalError);
        }
        for next in 1..=sentinel {
            slots.push(Slot::Free(next));
        }
        index.resize(index_len, IndexEntry::default());
        Ok(Self {
            slots,
            index,
            free: 0,
            active: sentinel,
            len: 0,
            lease,
        })
    }

    /// Check the original allocation domain before attaching this pool to a channel.
    pub(super) fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        self.lease.is_admitted_by(budget)
    }
    #[cfg(test)]
    /// Count occupied request slots independently of reserved capacity.
    pub(super) fn len(&self) -> usize {
        self.len
    }
    #[cfg(test)]
    /// Whether the association currently owns no pending requests.
    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Distribute monotonic identifiers over the power-of-two native index.
    fn start(&self, key: u32) -> usize {
        key.wrapping_mul(0x9e37_79b9) as usize & (self.index.len() - 1)
    }

    /// Search a bounded probe chain, reserving zero as the empty identifier.
    fn locate(&self, key: u32) -> Option<usize> {
        if key == 0 {
            return None;
        }
        let mask = self.index.len() - 1;
        let mut bucket = self.start(key);
        for _ in 0..self.index.len() {
            let entry = self.index[bucket];
            if entry.key == 0 {
                return None;
            }
            if entry.key == key {
                return Some(bucket);
            }
            bucket = (bucket + 1) & mask;
        }
        None
    }

    #[cfg(test)]
    /// Observe identifier ownership without creating or moving a pending row.
    pub(super) fn contains_key(&self, key: &u32) -> bool {
        self.locate(*key).is_some()
    }

    /// Borrow the request owning this exact association identifier.
    pub(super) fn get(&self, key: &u32) -> Option<&MessageState> {
        let slot = self.index[self.locate(*key)?].slot as usize;
        match self.slots.get(slot)? {
            Slot::Occupied { state, .. } => Some(state),
            Slot::Free(_) => None,
        }
    }

    /// Mutably borrow the original pending owner without reallocating it.
    pub(super) fn get_mut(&mut self, key: &u32) -> Option<&mut MessageState> {
        let slot = self.index[self.locate(*key)?].slot as usize;
        match self.slots.get_mut(slot)? {
            Slot::Occupied { state, .. } => Some(state),
            Slot::Free(_) => None,
        }
    }

    /// Validate duplicate/capacity constraints before creating a new pending owner.
    pub(super) fn insert_with(
        &mut self,
        key: u32,
        create: impl FnOnce() -> MessageState,
    ) -> Result<(), StatusCode> {
        if key == 0 || self.locate(key).is_some() {
            return Err(StatusCode::BadInvalidState);
        }
        let slot = self.free as usize;
        let next = match self.slots.get(slot) {
            Some(Slot::Free(next)) => *next,
            _ => return Err(StatusCode::BadTcpNotEnoughResources),
        };
        let mask = self.index.len() - 1;
        let mut bucket = self.start(key);
        while self.index[bucket].key != 0 {
            bucket = (bucket + 1) & mask;
        }
        let state = create();
        let allocated = self.free;
        let sentinel = self.slots.len() as u32;
        if let Some(Slot::Occupied { previous, .. }) = self.slots.get_mut(self.active as usize) {
            *previous = allocated;
        }
        self.slots[slot] = Slot::Occupied {
            key,
            state,
            previous: sentinel,
            next: self.active,
        };
        self.active = allocated;
        self.index[bucket] = IndexEntry {
            key,
            slot: self.free,
        };
        self.free = next;
        self.len += 1;
        Ok(())
    }

    /// Backshift deletion preserves probe chains without accumulating tombstones.
    pub(super) fn remove(&mut self, key: &u32) -> Option<MessageState> {
        let mut hole = self.locate(*key)?;
        let slot = self.index[hole].slot;
        let retired = std::mem::replace(self.slots.get_mut(slot as usize)?, Slot::Free(self.free));
        let Slot::Occupied {
            state,
            previous,
            next,
            ..
        } = retired
        else {
            return None;
        };
        if previous == self.slots.len() as u32 {
            self.active = next;
        } else if let Some(Slot::Occupied { next: link, .. }) =
            self.slots.get_mut(previous as usize)
        {
            *link = next;
        }
        if let Some(Slot::Occupied { previous: link, .. }) = self.slots.get_mut(next as usize) {
            *link = previous;
        }
        self.free = slot;
        self.len -= 1;
        let mask = self.index.len() - 1;
        self.index[hole] = IndexEntry::default();
        let mut current = (hole + 1) & mask;
        while self.index[current].key != 0 {
            let home = self.start(self.index[current].key);
            if (current.wrapping_sub(home) & mask) >= (hole.wrapping_sub(home) & mask) {
                self.index[hole] = self.index[current];
                self.index[current] = IndexEntry::default();
                hole = current;
            }
            current = (current + 1) & mask;
        }
        Some(state)
    }

    #[cfg(test)]
    /// Expose occupied rows to the independent model regression only.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&u32, &MessageState)> {
        self.slots.iter().filter_map(|slot| match slot {
            Slot::Occupied { key, state, .. } => Some((key, state)),
            Slot::Free(_) => None,
        })
    }

    /// Retire expired owners in one slot scan, without an intermediate identifier vector.
    pub(super) fn retire_expired(&mut self, now: Instant) -> Option<Instant> {
        let mut nearest = None;
        let mut position = self.active;
        for _ in 0..self.len {
            let (key, deadline, next) = match self.slots.get(position as usize) {
                Some(Slot::Occupied {
                    key, state, next, ..
                }) => (*key, state.deadline, *next),
                _ => break,
            };
            if deadline <= now {
                if let Some(state) = self.remove(&key) {
                    debug!(key, "Native request timed out");
                    state.finish(Err(StatusCode::BadTimeout.into()));
                }
            } else if nearest.is_none_or(|current| deadline < current) {
                nearest = Some(deadline);
            }
            position = next;
        }
        nearest
    }

    /// Retire occupied slots once each while preserving payload-before-credit ordering.
    pub(super) fn drain(&mut self) -> PendingDrain<'_> {
        PendingDrain { owner: self }
    }
}

/// A single allocation-free pass retires all remaining fixed slots on close.
pub(super) struct PendingDrain<'a> {
    owner: &'a mut PendingRequests,
}
impl Iterator for PendingDrain<'_> {
    type Item = (u32, MessageState);
    fn next(&mut self) -> Option<Self::Item> {
        let key = match self.owner.slots.get(self.owner.active as usize)? {
            Slot::Occupied { key, .. } => *key,
            Slot::Free(_) => return None,
        };
        self.owner.remove(&key).map(|state| (key, state))
    }
}
impl Drop for PendingDrain<'_> {
    fn drop(&mut self) {
        while self.next().is_some() {}
    }
}
