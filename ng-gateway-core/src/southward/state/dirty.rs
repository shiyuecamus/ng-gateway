//! Deterministic, O(dirty), generation-fenced device dirty queue and hierarchical bitmaps.
//!
//! # Invariants
//! - **Single queued token per device**: Each live [`DeviceDirtySlot`] transitions through
//!   the 5-state atomic FSM:
//!   `IDLE (0) -> QUEUED (1) -> DRAINING (2) -> DRAINING_REARMED (3)` plus
//!   `QUEUED (1) -> OVERFLOW (4) -> DRAINING (2)`.
//!   At most one live token per device exists in the bounded ring or overflow set at any time.
//! - **Zero lost wakes on generation switch**: Every queued ring token owns `(DeviceKey,
//!   Arc<DeviceDirtySlot>)` directly rather than indexing a caller-cached slot table snapshot.
//!   A consumer that entered `dequeue_batch` before `activate_channel` published a new
//!   generation still validates and drains the newly activated slot directly, while retired
//!   tokens carry their own retired `Arc<DeviceDirtySlot>` (`generation == 0`) and can never
//!   consume or interfere with a reused slot index.
//! - **Zero lost wakes on ring overflow**: `STATE_OVERFLOW` is a first-class FSM state
//!   replacing the former racy `(overflow_pending, STATE_IDLE)` pair. Producers increment
//!   `overflow_pending_count` before storing `STATE_OVERFLOW` (`SeqCst`); recovery only claims
//!   slots already in `STATE_OVERFLOW` via `CAS(OVERFLOW -> DRAINING)` and decrements
//!   `overflow_pending_count` exclusively on CAS victory.
//! - **O(dirty) sparse point extraction**: Each slot maintains a 2-level hierarchical summary
//!   bitmap (`summary_l0 -> summary_l1 -> dirty_words`). Producers publish bits strictly
//!   bottom-up (`leaf -> l1 -> l0 -> state CAS`); consumers extract strictly top-down
//!   (`state -> l0 -> l1 -> leaf -> done CAS`). Extracting 1 dirty point from a 100,000-point
//!   device touches 3 atomic words instead of scanning `ceil(100_000 / 64) = 1,563` words.
//! - **Retired capacity reclamation**: Full rings compact out retired tokens before declaring
//!   overflow; consumers drop retired `Arc<DeviceDirtySlot>` instances on pop; idle rings and
//!   trailing retired slot entries shrink back to live bounds.

use super::slots::ChannelTopologySnapshot;
use arc_swap::ArcSwap;
use ng_gateway_models::key::DeviceKey;
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering},
        Arc,
    },
};

const STATE_IDLE: u8 = 0;
const STATE_QUEUED: u8 = 1;
const STATE_DRAINING: u8 = 2;
const STATE_DRAINING_REARMED: u8 = 3;
const STATE_OVERFLOW: u8 = 4;

const MIN_RING_CAPACITY: usize = 64;
const MAX_OVERFLOW_RECONCILE_PER_PASS: usize = 64;

/// Drained dirty notification for one live device generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DrainedDevice {
    /// Generational device handle validated at drain time.
    pub(crate) device_key: DeviceKey,
    /// Database device identifier.
    pub(crate) device_id: i32,
    /// Owning channel identifier.
    pub(crate) channel_id: i32,
    /// Channel-local device index inside `ChannelTopologySnapshot::devices`.
    pub(crate) local_device_idx: u32,
    /// When `true`, all populated points of this device require inspection.
    pub(crate) full_device: bool,
    /// Sorted device-relative point offsets dirty since the previous drain.
    pub(crate) dirty_offsets: Vec<u32>,
}

/// Pre-allocated per-device hierarchical dirty bitset and 5-state scheduling automaton.
struct DeviceDirtySlot {
    /// Active generation (`0` means retired; non-zero matches `DeviceKey::generation`).
    generation: AtomicU32,
    /// Owning database device identifier.
    device_id: i32,
    /// Owning database channel identifier.
    channel_id: i32,
    /// Channel-local device index.
    local_device_idx: u32,
    /// Configured point count bounding `dirty_words`.
    point_count: u32,
    /// Atomic 5-state FSM (`IDLE`, `QUEUED`, `DRAINING`, `DRAINING_REARMED`, `OVERFLOW`).
    state: AtomicU8,
    /// O(1) whole-device dirty marker (e.g., disconnect/reconnect freshness sweep).
    full_dirty: AtomicBool,
    /// Root summary mask: bits `0..63` map directly to `summary_l1[0..63]`; bit `63` covers `summary_l1[63..]`.
    summary_l0: AtomicU64,
    /// Level-1 summary words (`ceil(word_count / 64)` words; each bit covers one leaf word of 64 points).
    summary_l1: Box<[AtomicU64]>,
    /// Pre-allocated dense leaf dirty bitset (`ceil(point_count / 64)` atomic 64-bit words).
    dirty_words: Box<[AtomicU64]>,
}

impl DeviceDirtySlot {
    fn new(
        device_key: DeviceKey,
        device_id: i32,
        channel_id: i32,
        local_device_idx: u32,
        point_count: u32,
    ) -> Self {
        let word_count = (point_count as usize).div_ceil(64);
        let l1_count = word_count.div_ceil(64);
        let summary_l1: Vec<AtomicU64> = (0..l1_count).map(|_| AtomicU64::new(0)).collect();
        let words: Vec<AtomicU64> = (0..word_count).map(|_| AtomicU64::new(0)).collect();
        Self {
            generation: AtomicU32::new(device_key.generation),
            device_id,
            channel_id,
            local_device_idx,
            point_count,
            state: AtomicU8::new(STATE_IDLE),
            full_dirty: AtomicBool::new(false),
            summary_l0: AtomicU64::new(0),
            summary_l1: summary_l1.into_boxed_slice(),
            dirty_words: words.into_boxed_slice(),
        }
    }

    fn is_live(&self, expected_gen: u32) -> bool {
        expected_gen != 0 && self.generation.load(Ordering::Acquire) == expected_gen
    }

    fn is_live_seqcst(&self, expected_gen: u32) -> bool {
        expected_gen != 0 && self.generation.load(Ordering::SeqCst) == expected_gen
    }

    /// Record dirty device-relative point offsets strictly bottom-up (`leaf -> l1 -> l0`).
    fn set_offsets(&self, relative_offsets: impl Iterator<Item = u32>) {
        for offset in relative_offsets {
            if offset >= self.point_count {
                continue;
            }
            let word_idx = (offset as usize) / 64;
            let bit = 1u64 << ((offset as usize) % 64);
            if let Some(word) = self.dirty_words.get(word_idx) {
                word.fetch_or(bit, Ordering::Release);
                let l1_idx = word_idx / 64;
                let l1_bit = 1u64 << (word_idx % 64);
                if let Some(l1_word) = self.summary_l1.get(l1_idx) {
                    l1_word.fetch_or(l1_bit, Ordering::Release);
                    let l0_bit = 1u64 << l1_idx.min(63);
                    self.summary_l0.fetch_or(l0_bit, Ordering::Release);
                }
            }
        }
    }

    /// Claim a complete word with the same ordering at each summary level and the leaf.
    fn take_word(word: &AtomicU64) -> u64 {
        word.swap(0, Ordering::AcqRel)
    }

    /// Consume all dirty bits top-down (`l0 -> l1 -> leaf`) under exclusive `STATE_DRAINING` ownership.
    fn take_dirty_bits(&self, take: &mut impl FnMut(&AtomicU64) -> u64) -> (bool, Vec<u32>) {
        let full = self.full_dirty.swap(false, Ordering::AcqRel);
        let mut l0_bits = take(&self.summary_l0);
        let mut offsets = Vec::new();
        while l0_bits != 0 {
            let b0 = l0_bits.trailing_zeros() as usize;
            l0_bits &= l0_bits - 1;
            if b0 >= self.summary_l1.len() {
                continue;
            }
            let l1_end = if b0 < 63 {
                b0 + 1
            } else {
                self.summary_l1.len()
            };
            for l1_idx in b0..l1_end {
                let mut l1_bits = take(&self.summary_l1[l1_idx]);
                while l1_bits != 0 {
                    let b1 = l1_bits.trailing_zeros() as usize;
                    l1_bits &= l1_bits - 1;
                    let word_idx = l1_idx * 64 + b1;
                    if let Some(word) = self.dirty_words.get(word_idx) {
                        let mut bits = take(word);
                        if full {
                            continue;
                        }
                        while bits != 0 {
                            let bit = bits.trailing_zeros() as usize;
                            offsets.push((word_idx * 64 + bit) as u32);
                            bits &= bits - 1;
                        }
                    }
                }
            }
        }
        (full, offsets)
    }
}

/// Bounded ring entry owning the exact [`DeviceDirtySlot`] generation that enqueued it.
struct QueuedToken {
    device_key: DeviceKey,
    slot: Arc<DeviceDirtySlot>,
}

struct BoundedRing {
    queue: VecDeque<QueuedToken>,
    capacity: usize,
    fixed_capacity: bool,
}

impl BoundedRing {
    fn new(capacity: usize, fixed_capacity: bool) -> Self {
        let cap = capacity.max(1);
        Self {
            queue: VecDeque::with_capacity(cap),
            capacity: cap,
            fixed_capacity,
        }
    }

    fn ensure_capacity(&mut self, min_capacity: usize) {
        if self.fixed_capacity {
            return;
        }
        let target = min_capacity.max(MIN_RING_CAPACITY);
        if target > self.capacity {
            self.queue.reserve(target - self.queue.len());
            self.capacity = target;
        }
    }

    /// Reclaim retired tokens already queued in the ring so dead generations cannot pin capacity.
    fn compact_retired(&mut self) -> usize {
        let before = self.queue.len();
        self.queue
            .retain(|queued| queued.slot.is_live(queued.device_key.generation));
        before.saturating_sub(self.queue.len())
    }

    /// Reclaim excess dynamic ring capacity once all tokens have drained.
    fn shrink_if_idle(&mut self, live_slots: usize) {
        if self.fixed_capacity || !self.queue.is_empty() {
            return;
        }
        let target = live_slots
            .saturating_mul(2)
            .saturating_add(MIN_RING_CAPACITY);
        if self.capacity > target.saturating_mul(2) {
            self.queue = VecDeque::with_capacity(target);
            self.capacity = target;
        }
    }

    fn try_push(&mut self, token: QueuedToken) -> bool {
        if self.queue.len() >= self.capacity {
            self.compact_retired();
            if self.queue.len() >= self.capacity {
                return false;
            }
        }
        self.queue.push_back(token);
        true
    }

    fn pop(&mut self) -> Option<QueuedToken> {
        self.queue.pop_front()
    }

    fn len(&self) -> usize {
        self.queue.len()
    }
}

/// Global lock-free-indexed device dirty queue with bounded overflow recovery.
pub(crate) struct DirtyQueue {
    /// Wait-free dense slot table indexed by `DeviceKey::slot`.
    slots: ArcSwap<Vec<Option<Arc<DeviceDirtySlot>>>>,
    /// Serializes control-plane registration/retirement mutations to `slots`.
    control_lock: Mutex<()>,
    /// Bounded FIFO of uniquely queued `(DeviceKey, Arc<DeviceDirtySlot>)` tokens.
    ring: Mutex<BoundedRing>,
    /// Count of slots currently owned in `STATE_OVERFLOW`.
    overflow_pending_count: AtomicUsize,
    /// Persistent rotating cursor for bounded overflow reconciliation.
    reconcile_cursor: AtomicUsize,
}

impl Default for DirtyQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl DirtyQueue {
    /// Create a dynamically-sized dirty queue covering `live + retired + in_flight` devices.
    pub(crate) fn new() -> Self {
        Self {
            slots: ArcSwap::from_pointee(Vec::new()),
            control_lock: Mutex::new(()),
            ring: Mutex::new(BoundedRing::new(MIN_RING_CAPACITY, false)),
            overflow_pending_count: AtomicUsize::new(0),
            reconcile_cursor: AtomicUsize::new(0),
        }
    }

    /// Retire one slot atomically and reclaim its overflow reservation if currently in `STATE_OVERFLOW`.
    fn retire_slot(&self, slot: &DeviceDirtySlot) {
        slot.generation.store(0, Ordering::SeqCst);
        if slot
            .state
            .compare_exchange(
                STATE_OVERFLOW,
                STATE_IDLE,
                Ordering::SeqCst,
                Ordering::Acquire,
            )
            .is_ok()
        {
            self.overflow_pending_count.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Transition a `STATE_QUEUED` slot into `STATE_OVERFLOW` after ring rejection.
    ///
    /// Uses Dekker `SeqCst` ordering against `retire_slot` so concurrent retirement never
    /// leaves a leaked `overflow_pending_count` or double-decrements.
    fn transition_queued_to_overflow(
        &self,
        device_key: DeviceKey,
        slot: &DeviceDirtySlot,
        before_overflow_publish: impl FnOnce(),
    ) {
        self.overflow_pending_count.fetch_add(1, Ordering::AcqRel);
        before_overflow_publish();
        slot.state.store(STATE_OVERFLOW, Ordering::SeqCst);
        if !slot.is_live_seqcst(device_key.generation)
            && slot
                .state
                .compare_exchange(
                    STATE_OVERFLOW,
                    STATE_IDLE,
                    Ordering::SeqCst,
                    Ordering::Acquire,
                )
                .is_ok()
        {
            self.overflow_pending_count.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Register all devices of a newly activated channel and retire replaced keys.
    #[cfg(test)]
    pub(crate) fn activate_channel(
        &self,
        topology: &ChannelTopologySnapshot,
        retired: &[DeviceKey],
        device_slot_capacity: usize,
    ) {
        self.activate_batch(&[topology], retired, device_slot_capacity);
    }

    /// Atomically register devices for a multi-channel activation batch and retire replaced keys.
    pub(crate) fn activate_batch(
        &self,
        topologies: &[&ChannelTopologySnapshot],
        retired: &[DeviceKey],
        device_slot_capacity: usize,
    ) {
        let _guard = self.control_lock.lock();
        let current = self.slots.load();
        let mut next: Vec<Option<Arc<DeviceDirtySlot>>> = current.iter().cloned().collect();
        if next.len() < device_slot_capacity {
            next.resize_with(device_slot_capacity, || None);
        }

        for &old_key in retired {
            if let Some(Some(slot)) = next.get(old_key.slot_index()) {
                if slot.is_live(old_key.generation) {
                    self.retire_slot(slot);
                }
            }
            if let Some(entry) = next.get_mut(old_key.slot_index()) {
                if entry
                    .as_ref()
                    .is_some_and(|slot| slot.generation.load(Ordering::Acquire) == 0)
                {
                    *entry = None;
                }
            }
        }

        for topology in topologies {
            for dev in topology.devices.iter() {
                let idx = dev.key.slot_index();
                if idx >= next.len() {
                    next.resize_with(idx + 1, || None);
                }
                if let Some(previous) = next[idx].as_ref() {
                    self.retire_slot(previous);
                }
                let slot = Arc::new(DeviceDirtySlot::new(
                    dev.key,
                    dev.device_id,
                    dev.channel_id,
                    dev.local_device_idx,
                    dev.point_count() as u32,
                ));
                next[idx] = Some(slot);
            }
        }

        while next.last().is_some_and(Option::is_none) {
            next.pop();
        }

        // Size ring to cover live + retired + in-flight tokens with generous margin.
        let desired_ring = next
            .len()
            .saturating_mul(2)
            .saturating_add(MIN_RING_CAPACITY);
        let live_slots = next.iter().filter(|entry| entry.is_some()).count();
        self.slots.store(Arc::new(next));
        let mut ring = self.ring.lock();
        ring.compact_retired();
        ring.ensure_capacity(desired_ring);
        ring.shrink_if_idle(live_slots);
    }

    /// Called under the directory publication fence and the channel's receive fence.
    /// Transfer only outstanding wakeups. Carried state is never replayed as fresh data.
    pub(super) fn extend_reads(
        &self,
        old: &ChannelTopologySnapshot,
        next: &ChannelTopologySnapshot,
        retired: &[DeviceKey],
        capacity: usize,
    ) {
        let previous = self.slots.load();
        self.activate_batch(&[next], retired, capacity);
        for device in &old.devices {
            let Some(slot) = previous
                .get(device.key.slot_index())
                .and_then(Option::as_ref)
            else {
                continue;
            };
            let (full, offsets) = slot.take_dirty_bits(&mut DeviceDirtySlot::take_word);
            let Some(new) = next.device_by_id(device.device_id) else {
                continue;
            };
            let remap = |offset: u32| {
                let before = old.point(device.point_range.start.checked_add(offset)?)?;
                new.relative_offset(next.local_slot_by_id(before.point_id)?)
            };
            if full {
                self.mark_dirty(new.key, (0..device.point_count() as u32).filter_map(remap));
            } else {
                self.mark_dirty(new.key, offsets.into_iter().filter_map(remap));
            }
        }
    }

    /// Retire device keys for removed channels and reclaim retired slot table and ring capacity.
    pub(crate) fn retire_devices(&self, retired: &[DeviceKey]) {
        if retired.is_empty() {
            return;
        }
        let _guard = self.control_lock.lock();
        let current = self.slots.load();
        let mut next: Vec<Option<Arc<DeviceDirtySlot>>> = current.iter().cloned().collect();
        for &old_key in retired {
            if let Some(Some(slot)) = next.get(old_key.slot_index()) {
                if slot.is_live(old_key.generation) {
                    self.retire_slot(slot);
                }
            }
            if let Some(entry) = next.get_mut(old_key.slot_index()) {
                if entry
                    .as_ref()
                    .is_some_and(|slot| slot.generation.load(Ordering::Acquire) == 0)
                {
                    *entry = None;
                }
            }
        }
        while next.last().is_some_and(Option::is_none) {
            next.pop();
        }
        let live_slots = next.iter().filter(|entry| entry.is_some()).count();
        self.slots.store(Arc::new(next));
        let mut ring = self.ring.lock();
        ring.compact_retired();
        ring.shrink_if_idle(live_slots);
    }

    /// Mark specific device-relative point offsets dirty and schedule the device once.
    ///
    /// Returns `true` if the device is live and dirty state was recorded.
    pub(crate) fn mark_dirty(
        &self,
        device_key: DeviceKey,
        relative_offsets: impl IntoIterator<Item = u32>,
    ) -> bool {
        self.mark_dirty_step(device_key, relative_offsets, || {})
    }

    fn mark_dirty_step(
        &self,
        device_key: DeviceKey,
        relative_offsets: impl IntoIterator<Item = u32>,
        before_overflow_publish: impl FnOnce(),
    ) -> bool {
        let mut relative_offsets = relative_offsets.into_iter().peekable();
        if relative_offsets.peek().is_none() {
            return false;
        }
        let slots = self.slots.load();
        let Some(slot) = slots
            .get(device_key.slot_index())
            .and_then(Option::as_ref)
            .filter(|slot| slot.is_live(device_key.generation))
        else {
            return false;
        };
        // LP_WORD_SET: publish dirty bits bottom-up BEFORE attempting state transition.
        slot.set_offsets(relative_offsets);
        self.schedule_slot_step(device_key, slot, before_overflow_publish);
        true
    }

    /// Execute the producer half of the 5-state transition automaton.
    fn schedule_slot_step(
        &self,
        device_key: DeviceKey,
        slot: &Arc<DeviceDirtySlot>,
        before_overflow_publish: impl FnOnce(),
    ) {
        let mut current = slot.state.load(Ordering::Acquire);
        loop {
            match current {
                STATE_IDLE => {
                    // LP_ENQ: claim single-token enqueue ownership via IDLE -> QUEUED.
                    match slot.state.compare_exchange_weak(
                        STATE_IDLE,
                        STATE_QUEUED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            if !self.enqueue_token(device_key, Arc::clone(slot)) {
                                self.transition_queued_to_overflow(
                                    device_key,
                                    slot,
                                    before_overflow_publish,
                                );
                            }
                            return;
                        }
                        Err(actual) => current = actual,
                    }
                }
                STATE_QUEUED | STATE_DRAINING_REARMED | STATE_OVERFLOW => {
                    // Already scheduled in ring, overflow set, or re-armed; coalesced without duplicate token.
                    return;
                }
                STATE_DRAINING => {
                    // LP_REARM: signal active consumer to re-queue instead of returning to IDLE.
                    match slot.state.compare_exchange_weak(
                        STATE_DRAINING,
                        STATE_DRAINING_REARMED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return,
                        Err(actual) => current = actual,
                    }
                }
                _ => return,
            }
        }
    }

    fn enqueue_token(&self, device_key: DeviceKey, slot: Arc<DeviceDirtySlot>) -> bool {
        self.ring.lock().try_push(QueuedToken { device_key, slot })
    }

    /// Dequeue and drain up to `max_devices` dirty devices in O(dirty) time.
    pub(crate) fn dequeue_batch(&self, max_devices: usize) -> Vec<DrainedDevice> {
        self.dequeue_batch_step(max_devices, || {}, DeviceDirtySlot::take_word)
    }

    fn dequeue_batch_step(
        &self,
        max_devices: usize,
        before_ring_pop: impl FnOnce(),
        mut take: impl FnMut(&AtomicU64) -> u64,
    ) -> Vec<DrainedDevice> {
        if max_devices == 0 {
            return Vec::new();
        }
        let mut drained = Vec::new();
        before_ring_pop();

        // Each token owns its original slot. A new table is needed only to recover overflow.
        while drained.len() < max_devices {
            let token = self.ring.lock().pop();
            let Some(QueuedToken { device_key, slot }) = token else {
                break;
            };
            if !slot.is_live(device_key.generation) {
                // Retired or ABA-mismatched token: discard and drop `Arc<DeviceDirtySlot>` in O(1).
                continue;
            }
            // LP_DEQ: transition QUEUED -> DRAINING.
            if slot
                .state
                .compare_exchange(
                    STATE_QUEUED,
                    STATE_DRAINING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                continue;
            }
            if let Some(item) = self.drain_claimed_slot(device_key, &slot, &mut take) {
                drained.push(item);
            }
        }

        // Bound the recovery scan and rotate its starting point to prevent starvation.
        if drained.len() < max_devices && self.overflow_pending_count.load(Ordering::Acquire) > 0 {
            let slots = self.slots.load();
            if !slots.is_empty() {
                let total = slots.len();
                let scan_limit = total.min(MAX_OVERFLOW_RECONCILE_PER_PASS);
                let start = self
                    .reconcile_cursor
                    .fetch_add(scan_limit, Ordering::Relaxed)
                    % total;
                for step in 0..scan_limit {
                    if drained.len() >= max_devices
                        || self.overflow_pending_count.load(Ordering::Acquire) == 0
                    {
                        break;
                    }
                    let idx = (start + step) % total;
                    let Some(slot) = slots[idx].as_ref() else {
                        continue;
                    };
                    if slot.state.load(Ordering::Acquire) != STATE_OVERFLOW {
                        continue;
                    }
                    // Claim OVERFLOW -> DRAINING atomically; only the CAS winner decrements the counter.
                    if slot
                        .state
                        .compare_exchange(
                            STATE_OVERFLOW,
                            STATE_DRAINING,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        self.overflow_pending_count.fetch_sub(1, Ordering::AcqRel);
                        let gen = slot.generation.load(Ordering::Acquire);
                        let Some(device_key) = DeviceKey::from_raw(idx as u32, gen) else {
                            slot.state.store(STATE_IDLE, Ordering::Release);
                            continue;
                        };
                        if let Some(item) = self.drain_claimed_slot(device_key, slot, &mut take) {
                            drained.push(item);
                        }
                    }
                }
            }
        }

        drained
    }

    /// Drain dirty bits of a slot currently in `STATE_DRAINING` and finish its FSM transition.
    fn drain_claimed_slot(
        &self,
        device_key: DeviceKey,
        slot: &Arc<DeviceDirtySlot>,
        take: &mut impl FnMut(&AtomicU64) -> u64,
    ) -> Option<DrainedDevice> {
        let (full_device, dirty_offsets) = slot.take_dirty_bits(take);

        // LP_DONE_IDLE / LP_DONE_REQUEUE: release draining ownership atomically.
        match slot.state.compare_exchange(
            STATE_DRAINING,
            STATE_IDLE,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {}
            Err(_) => {
                // Concurrent producer set STATE_DRAINING_REARMED; transition back to QUEUED
                // and re-enqueue exactly once if still live.
                if slot.is_live(device_key.generation) {
                    slot.state.store(STATE_QUEUED, Ordering::Release);
                    if !self.enqueue_token(device_key, Arc::clone(slot)) {
                        self.transition_queued_to_overflow(device_key, slot, || {});
                    }
                } else {
                    slot.state.store(STATE_IDLE, Ordering::Release);
                }
            }
        }

        if !slot.is_live(device_key.generation) {
            return None;
        }
        if !full_device && dirty_offsets.is_empty() {
            return None;
        }
        Some(DrainedDevice {
            device_key,
            device_id: slot.device_id,
            channel_id: slot.channel_id,
            local_device_idx: slot.local_device_idx,
            full_device,
            dirty_offsets,
        })
    }

    /// Check whether queued ring tokens or overflow markers remain pending.
    pub(crate) fn has_pending(&self) -> bool {
        self.ring.lock().len() > 0 || self.overflow_pending_count.load(Ordering::Acquire) > 0
    }

    /// Return current number of queued tokens in the bounded ring.
    #[cfg(test)]
    pub(crate) fn queued_len(&self) -> usize {
        self.ring.lock().len()
    }

    /// Count the actual atomic claims in this drain without mixing work from other threads.
    #[cfg(test)]
    pub(crate) fn dequeue_counted(&self, limit: usize) -> (Vec<DrainedDevice>, u64) {
        let mut words = 0;
        let drained = self.dequeue_batch_step(
            limit,
            || {},
            |word| {
                words += 1;
                DeviceDirtySlot::take_word(word)
            },
        );
        (drained, words)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BoundedRing, DeviceDirtySlot, DirtyQueue, STATE_DRAINING, STATE_IDLE, STATE_QUEUED,
    };
    use crate::southward::state::slots::{
        ChannelActivationInput, DeviceActivationInput, SlotDirectory,
    };
    use arc_swap::ArcSwap;
    use ng_gateway_models::{
        key::DeviceKey,
        value::{data_type::DataType, range::NumericBound},
    };
    use ng_gateway_sdk::{
        southward::{
            types::{AccessMode, DataPointType, ReportType, Status},
            RuntimeDevice, RuntimePoint,
        },
        transform::Transform,
    };
    use parking_lot::Mutex;
    use std::{
        collections::{HashMap, HashSet},
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, Barrier, Weak,
        },
        thread,
    };

    impl DirtyQueue {
        fn with_fixed_ring_capacity(capacity: usize) -> Self {
            Self {
                slots: ArcSwap::from_pointee(Vec::new()),
                control_lock: Mutex::new(()),
                ring: Mutex::new(BoundedRing::new(capacity, true)),
                overflow_pending_count: AtomicUsize::new(0),
                reconcile_cursor: AtomicUsize::new(0),
            }
        }

        fn has_dirty_bits(&self, device_key: DeviceKey) -> bool {
            let slots = self.slots.load();
            slots
                .get(device_key.slot_index())
                .and_then(Option::as_ref)
                .filter(|slot| slot.is_live(device_key.generation))
                .is_some_and(|slot| {
                    slot.full_dirty.load(Ordering::Acquire)
                        || slot.summary_l0.load(Ordering::Acquire) != 0
                        || slot
                            .dirty_words
                            .iter()
                            .any(|word| word.load(Ordering::Acquire) != 0)
                })
        }

        fn slot_weak(&self, device_key: DeviceKey) -> Option<Weak<DeviceDirtySlot>> {
            let slots = self.slots.load();
            slots
                .get(device_key.slot_index())
                .and_then(Option::as_ref)
                .filter(|slot| slot.is_live(device_key.generation))
                .map(Arc::downgrade)
        }

        fn slot_state(&self, device_key: DeviceKey) -> Option<u8> {
            let slots = self.slots.load();
            slots
                .get(device_key.slot_index())
                .and_then(Option::as_ref)
                .filter(|slot| slot.is_live(device_key.generation))
                .map(|slot| slot.state.load(Ordering::Acquire))
        }

        fn ring_capacity(&self) -> usize {
            self.ring.lock().capacity
        }

        fn slot_table_len(&self) -> usize {
            self.slots.load().len()
        }
    }

    #[derive(Debug)]
    struct DummyDev {
        id: i32,
        ch: i32,
        name: String,
    }
    impl RuntimeDevice for DummyDev {
        fn id(&self) -> i32 {
            self.id
        }
        fn device_name(&self) -> &str {
            &self.name
        }
        fn device_type(&self) -> &str {
            "d"
        }
        fn channel_id(&self) -> i32 {
            self.ch
        }
        fn status(&self) -> Status {
            Status::Enabled
        }
    }

    #[derive(Debug)]
    struct DummyPt {
        id: i32,
        dev: i32,
        key: String,
        tf: Transform,
    }
    impl RuntimePoint for DummyPt {
        fn id(&self) -> i32 {
            self.id
        }
        fn device_id(&self) -> i32 {
            self.dev
        }
        fn name(&self) -> &str {
            &self.key
        }
        fn key(&self) -> &str {
            &self.key
        }
        fn r#type(&self) -> DataPointType {
            DataPointType::Telemetry
        }
        fn data_type(&self) -> DataType {
            DataType::UInt16
        }
        fn access_mode(&self) -> AccessMode {
            AccessMode::Read
        }
        fn unit(&self) -> Option<&str> {
            None
        }
        fn min_value(&self) -> Option<NumericBound> {
            None
        }
        fn max_value(&self) -> Option<NumericBound> {
            None
        }
        fn transform(&self) -> &Transform {
            &self.tf
        }
    }

    fn setup_channel(
        dir: &SlotDirectory,
        queue: &DirtyQueue,
        channel_id: i32,
        dev_count: usize,
        pts_per_dev: usize,
    ) -> Vec<DeviceKey> {
        let devs: Vec<DummyDev> = (0..dev_count)
            .map(|i| DummyDev {
                id: channel_id * 1000 + i as i32,
                ch: channel_id,
                name: format!("d-{i}"),
            })
            .collect();
        let pts: Vec<Vec<Arc<dyn RuntimePoint>>> = devs
            .iter()
            .map(|dev| {
                (0..pts_per_dev)
                    .map(|p| {
                        Arc::new(DummyPt {
                            id: dev.id * 1000 + p as i32,
                            dev: dev.id,
                            key: format!("p-{p}"),
                            tf: Transform::default(),
                        }) as Arc<dyn RuntimePoint>
                    })
                    .collect()
            })
            .collect();
        let inputs: Vec<DeviceActivationInput<'_>> = devs
            .iter()
            .zip(pts.iter())
            .map(|(d, p)| DeviceActivationInput {
                device: d,
                points: p,
            })
            .collect();
        let out = dir
            .activate_channel(ChannelActivationInput {
                channel_id,
                channel_name: "ch",
                report_type: ReportType::Change,
                devices: inputs,
            })
            .expect("activate");
        queue.activate_channel(
            &out.topology,
            &out.retired_devices,
            out.device_slot_capacity,
        );
        out.topology.devices.iter().map(|d| d.key).collect()
    }

    #[test]
    fn coalesces_duplicate_marks_and_discards_retired_aba_tokens() {
        let dir = SlotDirectory::new();
        let queue = DirtyQueue::new();
        let keys = setup_channel(&dir, &queue, 1, 2, 130);

        // Repeated marks on device 0 produce strictly ONE queued token.
        assert!(queue.mark_dirty(keys[0], [0, 65, 129]));
        assert!(queue.mark_dirty(keys[0], [1, 65]));
        assert_eq!(queue.queued_len(), 1);
        assert_eq!(queue.slot_state(keys[0]), Some(STATE_QUEUED));

        let weak_old = queue.slot_weak(keys[0]).expect("live old slot");

        // Re-activate channel: same slot reused with next generation; eager compaction reclaims
        // the retired token immediately and the old generation cannot affect new-generation state.
        let new_keys = setup_channel(&dir, &queue, 1, 2, 130);
        assert_eq!(keys[0].slot, new_keys[0].slot);
        assert_ne!(keys[0].generation, new_keys[0].generation);
        assert!(weak_old.upgrade().is_none());
        assert_eq!(queue.queued_len(), 0);
        assert!(queue.mark_dirty(new_keys[0], [3, 128]));
        assert_eq!(queue.queued_len(), 1);

        let batch = queue.dequeue_batch(16);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].device_key, new_keys[0]);
        assert_eq!(batch[0].dirty_offsets, vec![3, 128]);
        assert!(!queue.has_pending());
        assert_eq!(queue.slot_state(new_keys[0]), Some(STATE_IDLE));
    }

    /// Deterministic barrier test for Interleaving 1:
    /// Consumer snapshots the old slot table first, then a new generation activates on the
    /// same slot and enqueues its sole token (no sentinel write afterwards), then consumer
    /// resumes dequeueing. The new generation's final change MUST be delivered.
    #[test]
    fn interleaving_1_consumer_with_old_table_delivers_new_generation_first_token_without_sentinel()
    {
        let dir = Arc::new(SlotDirectory::new());
        let queue = Arc::new(DirtyQueue::new());
        let old_keys = setup_channel(&dir, &queue, 1, 1, 64);
        let weak_old = queue.slot_weak(old_keys[0]).expect("old slot");

        // Enqueue an old-generation token too to prove it cannot consume the new generation.
        assert!(queue.mark_dirty(old_keys[0], [1]));

        let b_entered_old_table = Arc::new(Barrier::new(2));
        let b_new_gen_enqueued = Arc::new(Barrier::new(2));

        let q_cons = Arc::clone(&queue);
        let b1_cons = Arc::clone(&b_entered_old_table);
        let b2_cons = Arc::clone(&b_new_gen_enqueued);
        let consumer = thread::spawn(move || {
            let _held_previous = q_cons.slots.load();
            q_cons.dequeue_batch_step(
                16,
                || {
                    b1_cons.wait();
                    b2_cons.wait();
                },
                DeviceDirtySlot::take_word,
            )
        });

        // Wait until consumer has entered `dequeue_batch` with the old `slots` table snapshot.
        b_entered_old_table.wait();

        // Publish new generation reusing the exact same slot index and enqueue ONLY ONE token.
        let new_keys = setup_channel(&dir, &queue, 1, 1, 64);
        assert_eq!(old_keys[0].slot, new_keys[0].slot);
        assert_ne!(old_keys[0].generation, new_keys[0].generation);
        assert!(queue.mark_dirty(new_keys[0], [42]));
        // Producer stops here permanently — NO sentinel point written!

        b_new_gen_enqueued.wait();
        let drained = consumer.join().expect("consumer thread");

        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].device_key, new_keys[0]);
        assert_eq!(drained[0].dirty_offsets, vec![42]);
        assert!(!queue.has_pending());
        assert!(!queue.has_dirty_bits(new_keys[0]));
        assert_eq!(queue.slot_state(new_keys[0]), Some(STATE_IDLE));
        assert!(weak_old.upgrade().is_none());
    }

    /// Deterministic barrier test for Interleaving 2:
    /// Bounded ring is full; producer increments overflow count and pauses right before
    /// publishing `STATE_OVERFLOW`; recovery thread runs in that exact window; producer
    /// resumes and stops with NO sentinel write. Bounded reconciliation MUST deliver the
    /// overflowed device's final dirty update.
    #[test]
    fn interleaving_2_recovery_between_overflow_count_and_state_publish_never_loses_wake() {
        let dir = SlotDirectory::new();
        let queue = Arc::new(DirtyQueue::with_fixed_ring_capacity(1));
        let keys = setup_channel(&dir, &queue, 1, 2, 64);

        // Fill the 1-slot bounded ring with device 0.
        assert!(queue.mark_dirty(keys[0], [3]));
        assert_eq!(queue.queued_len(), 1);

        let b_overflow_counted = Arc::new(Barrier::new(2));
        let b_recovery_ran = Arc::new(Barrier::new(2));

        let q_prod = Arc::clone(&queue);
        let key1 = keys[1];
        let b1_prod = Arc::clone(&b_overflow_counted);
        let b2_prod = Arc::clone(&b_recovery_ran);
        let producer = thread::spawn(move || {
            assert!(q_prod.mark_dirty_step(key1, [19], || {
                b1_prod.wait();
                b2_prod.wait();
            }));
            // Producer finishes permanently — NO sentinel point written!
        });

        // Wait until producer saw ring-full and incremented overflow_pending_count,
        // right before publishing STATE_OVERFLOW.
        b_overflow_counted.wait();

        // Recovery thread runs right in the middle of the window: drains device 0 from ring
        // and scans the overflow cursor while device 1 is still transitioning.
        let first_pass = queue.dequeue_batch(16);
        assert_eq!(first_pass.len(), 1);
        assert_eq!(first_pass[0].device_key, keys[0]);
        assert_eq!(first_pass[0].dirty_offsets, vec![3]);

        // Allow producer to publish STATE_OVERFLOW and exit.
        b_recovery_ran.wait();
        producer.join().expect("producer thread");

        // Overflow count MUST still be live and bounded reconciliation MUST deliver device 1!
        assert!(queue.has_pending());
        let second_pass = queue.dequeue_batch(16);
        assert_eq!(second_pass.len(), 1);
        assert_eq!(second_pass[0].device_key, keys[1]);
        assert_eq!(second_pass[0].dirty_offsets, vec![19]);
        assert!(!queue.has_pending());
        assert!(!queue.has_dirty_bits(keys[1]));
        assert_eq!(queue.slot_state(keys[1]), Some(STATE_IDLE));
    }

    #[test]
    fn bounded_ring_overflow_recovers_all_devices_via_cursor_without_dropping_dirty_bits() {
        let dir = SlotDirectory::new();
        let queue = DirtyQueue::with_fixed_ring_capacity(2);
        let keys = setup_channel(&dir, &queue, 1, 8, 16);

        for (i, &key) in keys.iter().enumerate() {
            assert!(queue.mark_dirty(key, [i as u32]));
        }
        assert_eq!(queue.overflow_pending_count.load(Ordering::Acquire), 6);

        let mut recovered = HashSet::new();
        for _ in 0..16 {
            let drained = queue.dequeue_batch(3);
            if drained.is_empty() && !queue.has_pending() {
                break;
            }
            for item in drained {
                recovered.insert((item.device_key, item.dirty_offsets));
            }
        }
        assert_eq!(recovered.len(), 8);
        for (i, &key) in keys.iter().enumerate() {
            assert!(recovered.contains(&(key, vec![i as u32])));
            assert!(!queue.has_dirty_bits(key));
        }
        assert!(!queue.has_pending());
    }

    #[test]
    fn fsm_draining_rearmed_retire_capacity_reclamation_and_sparse_100k_bitmap() {
        let dir = SlotDirectory::new();
        let queue = DirtyQueue::new();

        // 1. 100,000-point device: single dirty point scans only 3 hierarchical words (l0 + l1 + leaf).
        let big_keys = setup_channel(&dir, &queue, 1, 1, 100_000);
        assert!(queue.mark_dirty(big_keys[0], [99_999]));
        let (drained, scanned) = queue.dequeue_counted(4);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].dirty_offsets, vec![99_999]);
        assert_eq!(
            scanned, 3,
            "single dirty point on 100k device must touch l0+l1+leaf (3 words), scanned {scanned}"
        );

        // 2. DRAINING -> DRAINING_REARMED transition coalesces and re-enqueues exactly once.
        let slot = queue.slots.load()[big_keys[0].slot_index()]
            .clone()
            .expect("live slot");
        assert!(queue.mark_dirty(big_keys[0], [10]));
        assert_eq!(queue.queued_len(), 1);
        let popped = queue.ring.lock().pop().expect("queued token");
        assert_eq!(popped.device_key, big_keys[0]);
        assert_eq!(queue.queued_len(), 0);
        assert_eq!(
            slot.state.compare_exchange(
                STATE_QUEUED,
                STATE_DRAINING,
                Ordering::AcqRel,
                Ordering::Acquire
            ),
            Ok(STATE_QUEUED)
        );
        // While draining, multiple producer updates set DRAINING_REARMED without pushing duplicate tokens.
        assert!(queue.mark_dirty(big_keys[0], [20]));
        assert!(queue.mark_dirty(big_keys[0], [30]));
        assert_eq!(queue.queued_len(), 0);
        // Drain claimed slot consumes bits and transitions DRAINING_REARMED -> QUEUED (strictly 1 re-queued token).
        let first = queue
            .drain_claimed_slot(big_keys[0], &slot, &mut DeviceDirtySlot::take_word)
            .expect("drained bits");
        assert_eq!(first.dirty_offsets, vec![10, 20, 30]);
        assert_eq!(queue.queued_len(), 1);
        assert_eq!(queue.slot_state(big_keys[0]), Some(STATE_QUEUED));
        // Drain remaining token from ring; no stray dirty bits remain.
        let second = queue.dequeue_batch(4);
        assert!(second.is_empty());
        assert!(!queue.has_pending());
        assert_eq!(queue.slot_state(big_keys[0]), Some(STATE_IDLE));

        // 3. Large spike of channels followed by full retirement reclaims slots, weak refs, and ring capacity.
        let spike_keys = setup_channel(&dir, &queue, 2, 200, 16);
        let spike_ring_cap = queue.ring_capacity();
        assert!(spike_ring_cap >= 400);
        let weak_samples: Vec<Weak<DeviceDirtySlot>> = spike_keys
            .iter()
            .filter_map(|&k| queue.slot_weak(k))
            .collect();
        for &k in &spike_keys {
            assert!(queue.mark_dirty(k, [0]));
        }
        queue.retire_devices(&spike_keys);
        assert_eq!(queue.queued_len(), 0);
        assert!(
            weak_samples.iter().all(|w| w.upgrade().is_none()),
            "all retired DeviceDirtySlot allocations must be reclaimed"
        );
        assert!(
            queue.ring_capacity() < spike_ring_cap,
            "idle ring capacity must shrink after retiring channel burst"
        );
        assert_eq!(queue.slot_table_len(), 1);
    }

    #[test]
    fn concurrent_producer_consumer_never_loses_final_write_without_sentinel() {
        let dir = SlotDirectory::new();
        let queue = Arc::new(DirtyQueue::new());
        let keys = setup_channel(&dir, &queue, 1, 4, 256);
        let done = Arc::new(AtomicBool::new(false));
        let final_offsets: Vec<u32> = vec![211, 222, 233, 244];

        let q_prod = Arc::clone(&queue);
        let prod_keys = keys.clone();
        let prod_finals = final_offsets.clone();
        let producer = thread::spawn(move || {
            for round in 0..2000u32 {
                let idx = (round as usize) % prod_keys.len();
                let offset = round % 200;
                assert!(q_prod.mark_dirty(prod_keys[idx], [offset]));
            }
            // Write each device's unique final offset and STOP immediately — NO sentinel afterwards!
            for (idx, &key) in prod_keys.iter().enumerate() {
                assert!(q_prod.mark_dirty(key, [prod_finals[idx]]));
            }
        });

        let q_cons = Arc::clone(&queue);
        let done_cons = Arc::clone(&done);
        let consumer = thread::spawn(move || {
            let mut observed: HashMap<DeviceKey, HashSet<u32>> = HashMap::new();
            while !done_cons.load(Ordering::Acquire) || q_cons.has_pending() {
                let batch = q_cons.dequeue_batch(4);
                if batch.is_empty() {
                    thread::yield_now();
                    continue;
                }
                for item in batch {
                    let entry = observed.entry(item.device_key).or_default();
                    for offset in item.dirty_offsets {
                        entry.insert(offset);
                    }
                }
            }
            observed
        });

        producer.join().expect("producer");
        done.store(true, Ordering::Release);
        let observed = consumer.join().expect("consumer");
        assert!(!queue.has_pending());
        for (idx, &key) in keys.iter().enumerate() {
            assert!(!queue.has_dirty_bits(key));
            assert!(
                observed
                    .get(&key)
                    .is_some_and(|set| set.contains(&final_offsets[idx])),
                "final write {} for {:?} was lost without sentinel",
                final_offsets[idx],
                key
            );
        }
    }
}
