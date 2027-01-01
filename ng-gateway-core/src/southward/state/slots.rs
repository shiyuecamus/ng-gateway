//! Dense generational slot directory and immutable channel topology snapshots.
//!
//! String point keys and database identifiers are resolved at configuration
//! activation and protocol ingress boundaries into 8-byte generational
//! [`DeviceKey`] and [`PointKey`] handles. Retired slots increment their
//! generation counter on reuse and seal permanently if `u32::MAX` is reached,
//! preventing ABA hazards across dirty queues, collection receipts, northward
//! delivery acknowledgements, and future alarm frames.

use super::ChannelStateStore;
use crate::commissioning::verification::output::Routes;
use arc_swap::{ArcSwap, ArcSwapOption, Guard};
use ng_gateway_models::{
    generation::ActivationGeneration,
    key::{DeviceKey, PointKey, SnapshotScope},
    sample::FeedbackBasis,
    value::data_type::DataType,
};
use ng_gateway_sdk::southward::{
    types::{DataPointType, ReportType},
    RuntimeDevice, RuntimePoint,
};
use parking_lot::{Mutex, RwLock};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    num::NonZeroU32,
    ops::Range,
    sync::{atomic::Ordering, Arc},
};
use thiserror::Error;

/// Failure returned when generational slot allocation cannot safely proceed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub(crate) enum SlotError {
    /// A driver-declared attribute namespace contradicts its data category.
    #[error("point {0} declares an inconsistent snapshot scope")]
    InvalidScope(i32),
    /// Monotonic activation generation reached `u64::MAX` and failed closed.
    #[error("activation generation exhausted")]
    ActivationGenerationExhausted,
    /// Global dense slot index space exceeded `u32::MAX`.
    #[error("global slot capacity exhausted")]
    SlotCapacityExhausted,
}

/// Static configuration metadata stored once per configured point in an activation snapshot.
///
/// Hot state pages never duplicate `point_key`, `point_name`, `data_type`, or
/// transform metadata; they reference this dense array by `local_slot`.
#[derive(Clone, Debug)]
pub(crate) struct PointStaticMeta {
    /// Global 8-byte generational point handle.
    pub(crate) key: PointKey,
    /// Zero-based dense slot offset inside the owning channel's state tree.
    pub(crate) local_slot: u32,
    /// Zero-based dense device offset inside the owning channel's topology snapshot.
    pub(crate) local_device_idx: u32,
    /// Database point identifier.
    pub(crate) point_id: i32,
    /// Database device identifier.
    pub(crate) device_id: i32,
    /// Database channel identifier.
    pub(crate) channel_id: i32,
    /// Immutable point key string within the device.
    pub(crate) point_key: Arc<str>,
    /// Fixed point category (telemetry vs attribute).
    pub(crate) point_type: DataPointType,
    /// Immutable snapshot scope bound at configuration activation.
    pub(crate) fixed_scope: SnapshotScope,
    /// Effective logical data type after transform projection.
    pub(crate) logical_data_type: DataType,
    /// The issuing driver's admitted feedback contract for this slot.
    pub(crate) feedback_basis: Option<FeedbackBasis>,
}

impl PointStaticMeta {
    /// Fixed snapshot scope bound at configuration activation.
    pub(crate) fn fixed_scope(&self) -> SnapshotScope {
        self.fixed_scope
    }
}

/// Static device slot descriptor inside one immutable channel activation snapshot.
///
/// Every point belonging to a device occupies a single contiguous range
/// `[point_range.start, point_range.end)` partitioned into `telemetry_range`
/// followed immediately by `attribute_range`.
#[derive(Clone, Debug)]
pub(crate) struct DeviceSlotMeta {
    /// Global 8-byte generational device handle.
    pub(crate) key: DeviceKey,
    /// Zero-based dense device offset inside the owning channel snapshot.
    pub(crate) local_device_idx: u32,
    /// Database device identifier.
    pub(crate) device_id: i32,
    /// Database channel identifier.
    pub(crate) channel_id: i32,
    /// Immutable device name.
    pub(crate) device_name: Arc<str>,
    /// Frozen routing identity shared across all samples of this device.
    pub(crate) device_type: Arc<str>,
    pub(crate) channel_name: Arc<str>,
    /// Contiguous local slot range for telemetry points.
    pub(crate) telemetry_range: Range<u32>,
    /// Contiguous local slot range for attribute points.
    pub(crate) attribute_range: Range<u32>,
    /// Combined contiguous local slot range (`telemetry_range.start..attribute_range.end`).
    pub(crate) point_range: Range<u32>,
}

impl DeviceSlotMeta {
    /// Total configured points belonging to this device.
    pub(crate) fn point_count(&self) -> usize {
        self.point_range.end.saturating_sub(self.point_range.start) as usize
    }

    /// Convert a channel-local point slot into a device-relative zero-based offset.
    pub(crate) fn relative_offset(&self, local_slot: u32) -> Option<u32> {
        if local_slot >= self.point_range.start && local_slot < self.point_range.end {
            Some(local_slot - self.point_range.start)
        } else {
            None
        }
    }
}

/// Immutable per-channel topology and dense slot layout bound to one `ActivationGeneration`.
#[derive(Debug)]
pub(crate) struct ChannelTopologySnapshot {
    /// Registered only during the finite active proof window in this incarnation.
    pub(crate) output: ArcSwapOption<Routes>,
    /// Owning channel identifier.
    pub(crate) channel_id: i32,
    /// Strictly monotonic activation generation authorizing this topology.
    pub(crate) activation_generation: ActivationGeneration,
    /// Channel reporting policy (`Change` vs `Always`).
    pub(crate) report_type: ReportType,
    /// Dense device table ordered by `device_id`.
    pub(crate) devices: Box<[DeviceSlotMeta]>,
    /// Dense point table indexed directly by `local_slot`.
    pub(crate) points: Box<[PointStaticMeta]>,
    /// O(1) ingress boundary lookup from database `device_id` to `local_device_idx`.
    device_id_to_local: HashMap<i32, u32>,
    /// O(1) ingress boundary lookup from database `point_id` to `local_slot`.
    point_id_to_local: HashMap<i32, u32>,
}

impl ChannelTopologySnapshot {
    /// Total configured point slots in this channel activation.
    pub(crate) fn point_count(&self) -> usize {
        self.points.len()
    }

    /// Total configured devices in this channel activation.
    pub(crate) fn device_count(&self) -> usize {
        self.devices.len()
    }

    /// Look up device metadata by channel-local device index.
    pub(crate) fn device(&self, local_device_idx: u32) -> Option<&DeviceSlotMeta> {
        self.devices.get(local_device_idx as usize)
    }

    /// Look up device metadata by database `device_id`.
    pub(crate) fn device_by_id(&self, device_id: i32) -> Option<&DeviceSlotMeta> {
        let local = *self.device_id_to_local.get(&device_id)?;
        self.devices.get(local as usize)
    }

    /// Look up point metadata by channel-local dense slot index.
    pub(crate) fn point(&self, local_slot: u32) -> Option<&PointStaticMeta> {
        self.points.get(local_slot as usize)
    }

    /// Look up point metadata by database `point_id`.
    pub(crate) fn point_by_id(&self, point_id: i32) -> Option<&PointStaticMeta> {
        let local = *self.point_id_to_local.get(&point_id)?;
        self.points.get(local as usize)
    }

    /// Resolve a database `point_id` to its channel-local dense slot index.
    pub(crate) fn local_slot_by_id(&self, point_id: i32) -> Option<u32> {
        self.point_id_to_local.get(&point_id).copied()
    }

    /// Resolve a database `device_id` to its channel-local dense device index.
    pub(crate) fn local_device_by_id(&self, device_id: i32) -> Option<u32> {
        self.device_id_to_local.get(&device_id).copied()
    }

    /// Construct a topology snapshot directly in unit tests from pre-built dense tables.
    #[cfg(test)]
    pub(crate) fn from_test_parts(
        channel_id: i32,
        activation_generation: ActivationGeneration,
        report_type: ReportType,
        devices: Vec<DeviceSlotMeta>,
        points: Vec<PointStaticMeta>,
    ) -> Self {
        let device_id_to_local = devices
            .iter()
            .map(|dev| (dev.device_id, dev.local_device_idx))
            .collect();
        let point_id_to_local = points
            .iter()
            .map(|pt| (pt.point_id, pt.local_slot))
            .collect();
        Self {
            output: ArcSwapOption::empty(),
            channel_id,
            activation_generation,
            report_type,
            devices: devices.into_boxed_slice(),
            points: points.into_boxed_slice(),
            device_id_to_local,
            point_id_to_local,
        }
    }
}

/// Live device binding stored in the global `SlotDirectorySnapshot`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GlobalDeviceEntry {
    /// Generational device handle.
    pub(crate) key: DeviceKey,
    /// Database device identifier.
    pub(crate) device_id: i32,
    /// Owning channel identifier.
    pub(crate) channel_id: i32,
    /// Activation generation that installed this entry.
    pub(crate) activation_generation: ActivationGeneration,
    /// Channel-local device index inside `ChannelTopologySnapshot::devices`.
    pub(crate) local_device_idx: u32,
    /// Total configured points for this device.
    pub(crate) point_count: u32,
}

/// Live point binding stored in the global `SlotDirectorySnapshot`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GlobalPointEntry {
    /// Generational point handle.
    pub(crate) key: PointKey,
    /// Generational owning device handle.
    pub(crate) device_key: DeviceKey,
    /// Database point identifier.
    pub(crate) point_id: i32,
    /// Database device identifier.
    pub(crate) device_id: i32,
    /// Owning channel identifier.
    pub(crate) channel_id: i32,
    /// Activation generation that installed this entry.
    pub(crate) activation_generation: ActivationGeneration,
    /// Channel-local point slot index inside `ChannelTopologySnapshot::points`.
    pub(crate) local_slot: u32,
    /// Fixed snapshot scope bound at configuration activation.
    pub(crate) fixed_scope: SnapshotScope,
}

/// Immutable global directory mapping 8-byte generational keys to live channel slots.
#[derive(Debug, Default)]
pub(crate) struct SlotDirectorySnapshot {
    /// Storage bound to exactly the lifetimes and local offsets in this publication.
    stores: HashMap<i32, Arc<ChannelStateStore>>,
    /// Dense device slot table indexed by `DeviceKey::slot`.
    devices: Box<[Option<GlobalDeviceEntry>]>,
    /// Dense point slot table indexed by `PointKey::slot`.
    points: Box<[Option<GlobalPointEntry>]>,
    /// O(1) lookup from database `device_id` to live `DeviceKey`.
    device_id_to_key: HashMap<i32, DeviceKey>,
    /// O(1) lookup from database `point_id` to live `PointKey`.
    point_id_to_key: HashMap<i32, PointKey>,
}

impl SlotDirectorySnapshot {
    pub(crate) fn device_slot_count(&self) -> usize {
        self.devices.len()
    }

    pub(crate) fn device_at(&self, slot: usize) -> Option<GlobalDeviceEntry> {
        self.devices.get(slot).copied().flatten()
    }

    /// Coalesced failure recovery scans channels only when a loss was reported.
    pub(crate) fn repair_losses(&self) -> bool {
        let mut pending = false;
        for store in self.stores.values() {
            if store.has_pending_loss() && store.repair_loss().is_err() {
                pending = true;
            }
        }
        pending
    }

    pub(crate) fn channel_store(&self, channel_id: i32) -> Option<&ChannelStateStore> {
        self.stores.get(&channel_id).map(Arc::as_ref)
    }

    /// Verify `key` generation and return its live device binding.
    pub(crate) fn resolve_device(&self, key: DeviceKey) -> Option<GlobalDeviceEntry> {
        self.devices
            .get(key.slot_index())
            .and_then(|entry| *entry)
            .filter(|entry| entry.key == key)
    }

    /// Verify `key` generation and return its live point binding.
    pub(crate) fn resolve_point(&self, key: PointKey) -> Option<GlobalPointEntry> {
        self.points
            .get(key.slot_index())
            .and_then(|entry| *entry)
            .filter(|entry| entry.key == key)
    }

    /// Resolve a database `device_id` to its currently live `DeviceKey`.
    pub(crate) fn device_key(&self, device_id: i32) -> Option<DeviceKey> {
        self.device_id_to_key.get(&device_id).copied()
    }

    /// Resolve a database `point_id` to its currently live `PointKey`.
    pub(crate) fn point_key(&self, point_id: i32) -> Option<PointKey> {
        self.point_id_to_key.get(&point_id).copied()
    }
}

/// Control-plane activation input for one device and its runtime points.
pub(crate) struct DeviceActivationInput<'a> {
    /// Runtime device descriptor.
    pub(crate) device: &'a dyn RuntimeDevice,
    /// Runtime points owned by this device.
    pub(crate) points: &'a [Arc<dyn RuntimePoint>],
}

/// Control-plane activation input for one complete channel.
pub(crate) struct ChannelActivationInput<'a> {
    /// Database channel identifier.
    pub(crate) channel_id: i32,
    /// Channel display name.
    pub(crate) channel_name: &'a str,
    /// Channel reporting mode (`Change` vs `Always`).
    pub(crate) report_type: ReportType,
    /// All devices and points active under this channel.
    pub(crate) devices: Vec<DeviceActivationInput<'a>>,
}

/// Result of installing a new channel activation in the global `SlotDirectory`.
#[cfg(test)]
pub(crate) struct ChannelActivationOutcome {
    /// Immutable channel topology snapshot bound to the newly minted generation.
    pub(crate) topology: Arc<ChannelTopologySnapshot>,
    /// Previous device keys retired by this activation.
    pub(crate) retired_devices: Vec<DeviceKey>,
    /// Total device slot table capacity after activation.
    pub(crate) device_slot_capacity: usize,
}

/// Result of atomically installing a multi-channel activation batch in [`SlotDirectory`].
pub(crate) struct BatchActivationOutcome {
    /// Per-channel immutable topology paired with caller-built runtime state.
    pub(crate) outcomes: Vec<(Arc<ChannelTopologySnapshot>, Arc<ChannelStateStore>)>,
    /// All previous device keys retired across the batch.
    pub(crate) retired_devices: Vec<DeviceKey>,
    /// Total device slot table capacity after the batch commits.
    pub(crate) device_slot_capacity: usize,
}

/// Internal per-slot incarnation record owned exclusively by the allocator mutex.
#[derive(Clone)]
struct SlotRecord<T> {
    /// Active payload when occupied, or `None` when retired/free.
    live: Option<T>,
    /// Next generation to mint when allocating this slot (`None` if permanently sealed).
    next_generation: Option<NonZeroU32>,
}

#[derive(Clone)]
struct SlotAllocator {
    next_activation: Option<ActivationGeneration>,
    device_slots: Vec<SlotRecord<GlobalDeviceEntry>>,
    point_slots: Vec<SlotRecord<GlobalPointEntry>>,
    free_device_slots: VecDeque<u32>,
    free_point_slots: VecDeque<u32>,
    device_id_to_slot: HashMap<i32, u32>,
    point_id_to_slot: HashMap<i32, u32>,
    channel_devices: HashMap<i32, Vec<u32>>,
    channel_points: HashMap<i32, Vec<u32>>,
}

impl Default for SlotAllocator {
    fn default() -> Self {
        Self {
            next_activation: Some(ActivationGeneration::initial()),
            device_slots: Vec::new(),
            point_slots: Vec::new(),
            free_device_slots: VecDeque::new(),
            free_point_slots: VecDeque::new(),
            device_id_to_slot: HashMap::new(),
            point_id_to_slot: HashMap::new(),
            channel_devices: HashMap::new(),
            channel_points: HashMap::new(),
        }
    }
}

impl SlotAllocator {
    fn mint_activation(&mut self) -> Result<ActivationGeneration, SlotError> {
        let current = self
            .next_activation
            .ok_or(SlotError::ActivationGenerationExhausted)?;
        self.next_activation = current.checked_next();
        Ok(current)
    }

    fn alloc_device_slot(&mut self) -> Result<(u32, NonZeroU32), SlotError> {
        while let Some(slot) = self.free_device_slots.pop_front() {
            let record = &mut self.device_slots[slot as usize];
            if let Some(generation) = record.next_generation {
                record.next_generation = generation.get().checked_add(1).and_then(NonZeroU32::new);
                return Ok((slot, generation));
            }
        }
        let slot =
            u32::try_from(self.device_slots.len()).map_err(|_| SlotError::SlotCapacityExhausted)?;
        let generation = NonZeroU32::MIN;
        self.device_slots.push(SlotRecord {
            live: None,
            next_generation: generation.get().checked_add(1).and_then(NonZeroU32::new),
        });
        Ok((slot, generation))
    }

    fn alloc_point_slot(&mut self) -> Result<(u32, NonZeroU32), SlotError> {
        while let Some(slot) = self.free_point_slots.pop_front() {
            let record = &mut self.point_slots[slot as usize];
            if let Some(generation) = record.next_generation {
                record.next_generation = generation.get().checked_add(1).and_then(NonZeroU32::new);
                return Ok((slot, generation));
            }
        }
        let slot =
            u32::try_from(self.point_slots.len()).map_err(|_| SlotError::SlotCapacityExhausted)?;
        let generation = NonZeroU32::MIN;
        self.point_slots.push(SlotRecord {
            live: None,
            next_generation: generation.get().checked_add(1).and_then(NonZeroU32::new),
        });
        Ok((slot, generation))
    }

    fn retire_channel_inner(&mut self, channel_id: i32, retired_devices: &mut Vec<DeviceKey>) {
        if let Some(slots) = self.channel_devices.remove(&channel_id) {
            for slot in slots {
                if let Some(record) = self.device_slots.get_mut(slot as usize) {
                    if let Some(entry) = record.live.take() {
                        retired_devices.push(entry.key);
                        self.device_id_to_slot.remove(&entry.device_id);
                        if record.next_generation.is_some() {
                            self.free_device_slots.push_back(slot);
                        }
                    }
                }
            }
        }
        if let Some(slots) = self.channel_points.remove(&channel_id) {
            for slot in slots {
                if let Some(record) = self.point_slots.get_mut(slot as usize) {
                    if let Some(entry) = record.live.take() {
                        self.point_id_to_slot.remove(&entry.point_id);
                        if record.next_generation.is_some() {
                            self.free_point_slots.push_back(slot);
                        }
                    }
                }
            }
        }
    }

    fn build_snapshot(
        &self,
        stores: HashMap<i32, Arc<ChannelStateStore>>,
    ) -> Arc<SlotDirectorySnapshot> {
        let mut devices = Vec::with_capacity(self.device_slots.len());
        let mut device_id_to_key = HashMap::with_capacity(self.device_id_to_slot.len());
        for record in &self.device_slots {
            if let Some(entry) = record.live {
                device_id_to_key.insert(entry.device_id, entry.key);
                devices.push(Some(entry));
            } else {
                devices.push(None);
            }
        }
        let mut points = Vec::with_capacity(self.point_slots.len());
        let mut point_id_to_key = HashMap::with_capacity(self.point_id_to_slot.len());
        for record in &self.point_slots {
            if let Some(entry) = record.live {
                point_id_to_key.insert(entry.point_id, entry.key);
                points.push(Some(entry));
            } else {
                points.push(None);
            }
        }
        Arc::new(SlotDirectorySnapshot {
            stores,
            devices: devices.into_boxed_slice(),
            points: points.into_boxed_slice(),
            device_id_to_key,
            point_id_to_key,
        })
    }

    fn activate_channel_on(
        &mut self,
        mut input: ChannelActivationInput<'_>,
        retired_devices: &mut Vec<DeviceKey>,
    ) -> Result<Arc<ChannelTopologySnapshot>, SlotError> {
        input.devices.sort_by_key(|entry| entry.device.id());

        let activation_generation = self.mint_activation()?;
        self.retire_channel_inner(input.channel_id, retired_devices);

        // Also retire any moved device IDs previously bound to other channels if any linger.
        let mut moved_device_slots = HashSet::new();
        for entry in &input.devices {
            if let Some(old_slot) = self.device_id_to_slot.get(&entry.device.id()).copied() {
                moved_device_slots.insert(old_slot);
            }
        }
        for old_slot in moved_device_slots {
            let retired_entry = self
                .device_slots
                .get_mut(old_slot as usize)
                .and_then(|record| {
                    record
                        .live
                        .take()
                        .map(|entry| (entry, record.next_generation.is_some()))
                });
            if let Some((old_entry, reusable)) = retired_entry {
                retired_devices.push(old_entry.key);
                self.device_id_to_slot.remove(&old_entry.device_id);
                if reusable {
                    self.free_device_slots.push_back(old_slot);
                }
            }
        }

        let channel_name: Arc<str> = Arc::from(input.channel_name);
        let mut devices_meta = Vec::with_capacity(input.devices.len());
        let mut points_meta = Vec::new();
        let mut device_id_to_local = HashMap::with_capacity(input.devices.len());
        let mut point_id_to_local = HashMap::new();
        let mut owned_device_slots = Vec::with_capacity(input.devices.len());
        let mut owned_point_slots = Vec::new();

        for (local_device_idx_usize, device_input) in input.devices.iter().enumerate() {
            let local_device_idx = u32::try_from(local_device_idx_usize)
                .map_err(|_| SlotError::SlotCapacityExhausted)?;
            let (dev_slot, dev_gen) = self.alloc_device_slot()?;
            let device_key = DeviceKey::new(dev_slot, dev_gen);
            let device_id = device_input.device.id();
            let device_name: Arc<str> = Arc::from(device_input.device.device_name());

            let mut sorted_points: Vec<&Arc<dyn RuntimePoint>> =
                device_input.points.iter().collect();
            sorted_points.sort_by_key(|point| {
                (
                    matches!(point.r#type(), DataPointType::Attribute),
                    point.id(),
                )
            });

            let telemetry_start =
                u32::try_from(points_meta.len()).map_err(|_| SlotError::SlotCapacityExhausted)?;
            let mut telemetry_end = telemetry_start;

            for point in sorted_points {
                if let Some(old_slot) = self.point_id_to_slot.get(&point.id()).copied() {
                    let retired_entry =
                        self.point_slots
                            .get_mut(old_slot as usize)
                            .and_then(|record| {
                                record
                                    .live
                                    .take()
                                    .map(|entry| (entry, record.next_generation.is_some()))
                            });
                    if let Some((old_entry, reusable)) = retired_entry {
                        self.point_id_to_slot.remove(&old_entry.point_id);
                        if reusable {
                            self.free_point_slots.push_back(old_slot);
                        }
                    }
                }

                let local_slot = u32::try_from(points_meta.len())
                    .map_err(|_| SlotError::SlotCapacityExhausted)?;
                let (pt_slot, pt_gen) = self.alloc_point_slot()?;
                let point_key_handle = PointKey::new(pt_slot, pt_gen);
                let point_type = point.r#type();
                let fixed_scope = point.snapshot_scope();
                if (fixed_scope == SnapshotScope::Telemetry)
                    != (point_type == DataPointType::Telemetry)
                {
                    return Err(SlotError::InvalidScope(point.id()));
                }
                if point_type == DataPointType::Telemetry {
                    telemetry_end = local_slot
                        .checked_add(1)
                        .ok_or(SlotError::SlotCapacityExhausted)?;
                }

                self.point_slots[pt_slot as usize].live = Some(GlobalPointEntry {
                    key: point_key_handle,
                    device_key,
                    point_id: point.id(),
                    device_id,
                    channel_id: input.channel_id,
                    activation_generation,
                    local_slot,
                    fixed_scope,
                });
                self.point_id_to_slot.insert(point.id(), pt_slot);
                owned_point_slots.push(pt_slot);
                point_id_to_local.insert(point.id(), local_slot);

                points_meta.push(PointStaticMeta {
                    key: point_key_handle,
                    local_slot,
                    local_device_idx,
                    point_id: point.id(),
                    device_id,
                    channel_id: input.channel_id,
                    point_key: Arc::from(point.key()),
                    point_type,
                    fixed_scope,
                    logical_data_type: point.logical_data_type(),
                    feedback_basis: point.feedback_basis(),
                });
            }

            let attribute_end =
                u32::try_from(points_meta.len()).map_err(|_| SlotError::SlotCapacityExhausted)?;
            let point_count = attribute_end.saturating_sub(telemetry_start);

            self.device_slots[dev_slot as usize].live = Some(GlobalDeviceEntry {
                key: device_key,
                device_id,
                channel_id: input.channel_id,
                activation_generation,
                local_device_idx,
                point_count,
            });
            self.device_id_to_slot.insert(device_id, dev_slot);
            owned_device_slots.push(dev_slot);
            device_id_to_local.insert(device_id, local_device_idx);

            devices_meta.push(DeviceSlotMeta {
                key: device_key,
                local_device_idx,
                device_id,
                channel_id: input.channel_id,
                device_name,
                channel_name: Arc::clone(&channel_name),
                device_type: Arc::from(device_input.device.device_type()),
                telemetry_range: telemetry_start..telemetry_end,
                attribute_range: telemetry_end..attribute_end,
                point_range: telemetry_start..attribute_end,
            });
        }

        self.channel_devices
            .insert(input.channel_id, owned_device_slots);
        self.channel_points
            .insert(input.channel_id, owned_point_slots);

        Ok(Arc::new(ChannelTopologySnapshot {
            output: ArcSwapOption::empty(),
            channel_id: input.channel_id,
            activation_generation,
            report_type: input.report_type,
            devices: devices_meta.into_boxed_slice(),
            points: points_meta.into_boxed_slice(),
            device_id_to_local,
            point_id_to_local,
        }))
    }
}

/// Process-wide generational slot allocator and lock-free `ArcSwap` directory.
pub(crate) struct SlotDirectory {
    publication: RwLock<()>,
    snapshot: ArcSwap<SlotDirectorySnapshot>,
    allocator: Mutex<SlotAllocator>,
}

impl Default for SlotDirectory {
    fn default() -> Self {
        Self::new()
    }
}

impl SlotDirectory {
    fn publish(&self, next: Arc<SlotDirectorySnapshot>, replaced: impl IntoIterator<Item = i32>) {
        let previous = {
            let _publication = self.publication.write();
            self.snapshot.swap(next)
        };
        // A pinned reader may outlive this activation. Its ring must still reach EOF.
        for channel_id in replaced {
            if let Some(store) = previous.channel_store(channel_id) {
                store.retire_observations();
            }
        }
    }

    pub(crate) fn try_at_publication<T>(
        &self,
        action: impl FnOnce(&SlotDirectorySnapshot) -> T,
    ) -> Option<T> {
        let _publication = self.publication.try_read()?;
        Some(action(&self.snapshot.load()))
    }

    /// Serialize only the final consumer admission against the atomic root replacement.
    pub(crate) fn at_publication<T>(&self, action: impl FnOnce(&SlotDirectorySnapshot) -> T) -> T {
        let _publication = self.publication.read();
        action(&self.snapshot.load())
    }

    /// Construct an empty generational slot directory.
    pub(crate) fn new() -> Self {
        Self {
            publication: RwLock::new(()),
            snapshot: ArcSwap::from_pointee(SlotDirectorySnapshot::default()),
            allocator: Mutex::new(SlotAllocator::default()),
        }
    }

    /// Borrow the latest global directory snapshot via a short wait-free guard.
    pub(crate) fn load(&self) -> Guard<Arc<SlotDirectorySnapshot>> {
        self.snapshot.load()
    }

    /// Verify that the global slot directory can mint `channels` activations, `devices`
    /// device slots, and `points` point slots without exhausting `u64`/`u32` bounds.
    pub(crate) fn check_capacity(
        &self,
        channels: usize,
        devices: usize,
        points: usize,
    ) -> Result<(), SlotError> {
        let allocator = self.allocator.lock();
        if channels > 0 {
            let next = allocator
                .next_activation
                .ok_or(SlotError::ActivationGenerationExhausted)?;
            let extra = u64::try_from(channels - 1)
                .map_err(|_| SlotError::ActivationGenerationExhausted)?;
            next.get()
                .checked_add(extra)
                .ok_or(SlotError::ActivationGenerationExhausted)?;
        }
        let max_devices = allocator.device_slots.len().checked_add(devices);
        if max_devices.is_none_or(|total| u32::try_from(total).is_err()) {
            return Err(SlotError::SlotCapacityExhausted);
        }
        let max_points = allocator.point_slots.len().checked_add(points);
        if max_points.is_none_or(|total| u32::try_from(total).is_err()) {
            return Err(SlotError::SlotCapacityExhausted);
        }
        Ok(())
    }

    /// Install or replace one channel's topology and publish an updated directory snapshot.
    ///
    /// Rolls back completely without mutating the live directory if slot allocation fails.
    #[cfg(test)]
    pub(crate) fn activate_channel(
        &self,
        input: ChannelActivationInput<'_>,
    ) -> Result<ChannelActivationOutcome, SlotError> {
        let mut allocator = self.allocator.lock();
        let mut staged = allocator.clone();
        let mut retired_devices = Vec::new();
        staged.retire_channel_inner(input.channel_id, &mut retired_devices);
        let mut stores = self.snapshot.load().stores.clone();
        stores.remove(&input.channel_id);
        let topology = staged.activate_channel_on(input, &mut retired_devices)?;
        let device_slot_capacity = staged.device_slots.len();
        self.publish(staged.build_snapshot(stores), [topology.channel_id]);
        *allocator = staged;
        Ok(ChannelActivationOutcome {
            topology,
            retired_devices,
            device_slot_capacity,
        })
    }

    /// Atomically install a multi-channel activation batch and validate dependent state stores.
    ///
    /// Every slot allocation and the caller-supplied `build` closure run against an isolated
    /// candidate allocator state; if any channel or store construction fails, neither the
    /// live allocator nor the published `ArcSwap` snapshot is mutated.
    pub(crate) fn activate_channels_atomic<E>(
        &self,
        inputs: Vec<ChannelActivationInput<'_>>,
        mut build: impl FnMut(usize, &Arc<ChannelTopologySnapshot>) -> Result<Arc<ChannelStateStore>, E>,
    ) -> Result<BatchActivationOutcome, E>
    where
        E: From<SlotError>,
    {
        let mut allocator = self.allocator.lock();
        let mut candidate = allocator.clone();
        let mut retired_devices = Vec::new();
        // Retire every replaced channel upfront so moved devices across channels in the same
        // batch release their old slots cleanly before re-allocation.
        for input in &inputs {
            candidate.retire_channel_inner(input.channel_id, &mut retired_devices);
        }
        let mut outcomes = Vec::with_capacity(inputs.len());
        let mut stores = self.snapshot.load().stores.clone();
        let topologies = inputs
            .into_iter()
            .map(|input| candidate.activate_channel_on(input, &mut retired_devices))
            .collect::<Result<Vec<_>, _>>()?;
        for (idx, topology) in topologies.into_iter().enumerate() {
            let store = build(idx, &topology)?;
            stores.insert(topology.channel_id, Arc::clone(&store));
            outcomes.push((topology, store));
        }
        let device_slot_capacity = candidate.device_slots.len();
        let global_snapshot = candidate.build_snapshot(stores);
        *allocator = candidate;
        self.publish(
            global_snapshot,
            outcomes.iter().map(|(topology, _)| topology.channel_id),
        );
        Ok(BatchActivationOutcome {
            outcomes,
            retired_devices,
            device_slot_capacity,
        })
    }

    /// Replace one read-only projection on an existing association. The caller
    /// holds its producer fence. All allocation and validation precedes transfer.
    pub(crate) fn extend_reads<E>(
        &self,
        input: ChannelActivationInput<'_>,
        old: &Arc<ChannelStateStore>,
        build: impl FnOnce(Arc<ChannelTopologySnapshot>) -> Result<Arc<ChannelStateStore>, E>,
    ) -> Result<Arc<ChannelStateStore>, E>
    where
        E: From<SlotError>,
    {
        let id = input.channel_id;
        let mut allocator = self.allocator.lock();
        let mut candidate = allocator.clone();
        let mut retired = Vec::new();
        candidate.retire_channel_inner(id, &mut retired);
        let topology = candidate.activate_channel_on(input, &mut retired)?;
        let next = build(Arc::clone(&topology))?;
        let mut stores = self.snapshot.load().stores.clone();
        stores.insert(id, Arc::clone(&next));
        let root = candidate.build_snapshot(stores);
        let capacity = candidate.device_slots.len();
        let before = old.load();
        {
            let _publication = self.publication.write();
            old.dirty_queue
                .extend_reads(&before.topology, &topology, &retired, capacity);
            let charge = old.logical_bytes.swap(0, Ordering::AcqRel);
            next.logical_bytes.store(charge, Ordering::Release);
            *allocator = candidate;
            self.snapshot.store(root);
        }
        old.retire_observations();
        Ok(next)
    }

    /// Retire all device and point slots belonging to the specified channels.
    pub(crate) fn retire_channels(&self, channel_ids: &[i32]) -> Vec<DeviceKey> {
        let mut allocator = self.allocator.lock();
        let mut retired = Vec::new();
        let mut stores = self.snapshot.load().stores.clone();
        for &channel_id in channel_ids {
            stores.remove(&channel_id);
            allocator.retire_channel_inner(channel_id, &mut retired);
        }
        let global_snapshot = allocator.build_snapshot(stores);
        self.publish(global_snapshot, channel_ids.iter().copied());
        retired
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ChannelActivationInput, DeviceActivationInput, SlotAllocator, SlotDirectory, SlotError,
    };
    use ng_gateway_models::value::{data_type::DataType, range::NumericBound};
    use ng_gateway_sdk::{
        southward::{
            types::{AccessMode, DataPointType, ReportType, Status},
            RuntimeDevice, RuntimePoint,
        },
        transform::Transform,
    };
    use std::{num::NonZeroU32, sync::Arc};

    #[derive(Debug)]
    struct StubDevice {
        id: i32,
        channel_id: i32,
        name: String,
    }

    impl RuntimeDevice for StubDevice {
        fn id(&self) -> i32 {
            self.id
        }
        fn device_name(&self) -> &str {
            &self.name
        }
        fn device_type(&self) -> &str {
            "meter"
        }
        fn channel_id(&self) -> i32 {
            self.channel_id
        }
        fn status(&self) -> Status {
            Status::Enabled
        }
    }

    #[derive(Debug)]
    struct StubPoint {
        id: i32,
        device_id: i32,
        key: String,
        kind: DataPointType,
        transform: Transform,
    }

    impl RuntimePoint for StubPoint {
        fn id(&self) -> i32 {
            self.id
        }
        fn device_id(&self) -> i32 {
            self.device_id
        }
        fn name(&self) -> &str {
            &self.key
        }
        fn key(&self) -> &str {
            &self.key
        }
        fn r#type(&self) -> DataPointType {
            self.kind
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
            &self.transform
        }
    }

    #[test]
    fn activation_lays_out_scopes_contiguously_and_prevents_aba_on_reincarnation() {
        let dir = SlotDirectory::new();
        let dev = StubDevice {
            id: 10,
            channel_id: 1,
            name: "dev-10".into(),
        };
        let points: Vec<Arc<dyn RuntimePoint>> = vec![
            Arc::new(StubPoint {
                id: 3,
                device_id: 10,
                key: "attr-a".into(),
                kind: DataPointType::Attribute,
                transform: Transform::default(),
            }),
            Arc::new(StubPoint {
                id: 1,
                device_id: 10,
                key: "tel-a".into(),
                kind: DataPointType::Telemetry,
                transform: Transform::default(),
            }),
            Arc::new(StubPoint {
                id: 2,
                device_id: 10,
                key: "tel-b".into(),
                kind: DataPointType::Telemetry,
                transform: Transform::default(),
            }),
        ];
        let first = dir
            .activate_channel(ChannelActivationInput {
                channel_id: 1,
                channel_name: "ch-1",
                report_type: ReportType::Change,
                devices: vec![DeviceActivationInput {
                    device: &dev,
                    points: &points,
                }],
            })
            .expect("first activation");
        let dev_meta = first.topology.device_by_id(10).expect("device meta");
        assert_eq!(dev_meta.telemetry_range, 0..2);
        assert_eq!(dev_meta.attribute_range, 2..3);
        assert_eq!(dev_meta.point_range, 0..3);
        let old_dev_key = dev_meta.key;
        let old_pt_key = first.topology.point_by_id(1).expect("point 1").key;

        let second = dir
            .activate_channel(ChannelActivationInput {
                channel_id: 1,
                channel_name: "ch-1",
                report_type: ReportType::Change,
                devices: vec![DeviceActivationInput {
                    device: &dev,
                    points: &points,
                }],
            })
            .expect("second activation");
        let new_dev_key = second.topology.device_by_id(10).expect("device meta").key;
        let new_pt_key = second.topology.point_by_id(1).expect("point 1").key;

        assert_eq!(second.retired_devices, vec![old_dev_key]);
        assert!(second.topology.activation_generation > first.topology.activation_generation);
        assert_eq!(old_dev_key.slot, new_dev_key.slot);
        assert_eq!(new_dev_key.generation, old_dev_key.generation + 1);
        assert_eq!(new_pt_key.generation, old_pt_key.generation + 1);

        let snap = dir.load();
        assert!(snap.resolve_device(old_dev_key).is_none());
        assert!(snap.resolve_point(old_pt_key).is_none());
        assert!(snap.resolve_device(new_dev_key).is_some());
        assert!(snap.resolve_point(new_pt_key).is_some());
    }

    #[test]
    fn slot_seals_permanently_when_generation_reaches_max() {
        let mut allocator = SlotAllocator::default();
        let (slot, first_gen) = allocator.alloc_device_slot().expect("initial slot");
        assert_eq!(slot, 0);
        assert_eq!(first_gen, NonZeroU32::MIN);
        allocator.device_slots[0].next_generation = NonZeroU32::new(u32::MAX);
        allocator.free_device_slots.push_back(0);

        let (reused_slot, max_gen) = allocator.alloc_device_slot().expect("max generation slot");
        assert_eq!(reused_slot, 0);
        assert_eq!(max_gen.get(), u32::MAX);
        assert!(allocator.device_slots[0].next_generation.is_none());

        // Even if pushed back into free list, sealed slot must never wrap; allocator must mint slot 1.
        allocator.free_device_slots.push_back(0);
        let (next_slot, next_gen) = allocator.alloc_device_slot().expect("sealed skip");
        assert_eq!(next_slot, 1);
        assert_eq!(next_gen, NonZeroU32::MIN);
    }

    #[test]
    fn atomic_batch_activation_rolls_back_completely_on_store_failure() {
        let dir = SlotDirectory::new();
        let dev1 = StubDevice {
            id: 10,
            channel_id: 1,
            name: "dev-10".into(),
        };
        let pts1: Vec<Arc<dyn RuntimePoint>> = vec![Arc::new(StubPoint {
            id: 100,
            device_id: 10,
            key: "p100".into(),
            kind: DataPointType::Telemetry,
            transform: Transform::default(),
        })];
        let initial = dir
            .activate_channel(ChannelActivationInput {
                channel_id: 1,
                channel_name: "ch-1",
                report_type: ReportType::Change,
                devices: vec![DeviceActivationInput {
                    device: &dev1,
                    points: &pts1,
                }],
            })
            .expect("initial install");
        let original_dev_key = initial.topology.device_by_id(10).expect("dev 10").key;
        let original_pt_key = initial.topology.point_by_id(100).expect("pt 100").key;

        let dev2 = StubDevice {
            id: 20,
            channel_id: 2,
            name: "dev-20".into(),
        };
        let pts2: Vec<Arc<dyn RuntimePoint>> = vec![Arc::new(StubPoint {
            id: 200,
            device_id: 20,
            key: "p200".into(),
            kind: DataPointType::Telemetry,
            transform: Transform::default(),
        })];
        #[derive(Debug)]
        enum FailErr {
            Slot,
            StoreFailed,
        }
        impl From<SlotError> for FailErr {
            fn from(_: SlotError) -> Self {
                Self::Slot
            }
        }
        let result = dir.activate_channels_atomic(
            vec![
                ChannelActivationInput {
                    channel_id: 1,
                    channel_name: "ch-1-v2",
                    report_type: ReportType::Change,
                    devices: vec![DeviceActivationInput {
                        device: &dev1,
                        points: &pts1,
                    }],
                },
                ChannelActivationInput {
                    channel_id: 2,
                    channel_name: "ch-2",
                    report_type: ReportType::Change,
                    devices: vec![DeviceActivationInput {
                        device: &dev2,
                        points: &pts2,
                    }],
                },
            ],
            |_, _| Err(FailErr::StoreFailed),
        );
        assert!(matches!(result, Err(FailErr::StoreFailed)));

        // Old generation must remain completely live and channel 2 must not be visible.
        let snap = dir.load();
        assert_eq!(snap.device_key(10), Some(original_dev_key));
        assert_eq!(snap.point_key(100), Some(original_pt_key));
        assert!(snap.resolve_device(original_dev_key).is_some());
        assert!(snap.resolve_point(original_pt_key).is_some());
        assert_eq!(snap.device_key(20), None);
        assert_eq!(snap.point_key(200), None);
    }
}
