use super::{
    internal::{
        empty_runtime_actions, empty_runtime_points, make_point_path_key, with_point_path_key,
    },
    ChannelInstance, DeviceInstance,
};
use broadcast::Sender;
use dashmap::{mapref::entry::Entry as DashEntry, DashMap};
use ng_gateway_domain::domain::control::access::{Grant, Grants, Subject};
use ng_gateway_sdk::{
    northward::model::PointMeta,
    southward::{types::AccessMode, RuntimeAction, RuntimeDelta, RuntimeDevice, RuntimePoint},
};
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex};

/// Shared runtime point slice stored in the index.
pub type RuntimePointSlice = Arc<[Arc<dyn RuntimePoint>]>;

/// Shared runtime action slice stored in the index.
pub type RuntimeActionSlice = Arc<[Arc<dyn RuntimeAction>]>;

/// device_id -> actions
pub type DeviceActionsIndex = Arc<DashMap<i32, RuntimeActionSlice>>;

/// All points and the allocation-free collection view for one topology revision.
struct DevicePointSnapshot {
    all: RuntimePointSlice,
    readable: RuntimePointSlice,
}

impl DevicePointSnapshot {
    fn new(points: Vec<Arc<dyn RuntimePoint>>) -> Self {
        let all: RuntimePointSlice = Arc::from(points.into_boxed_slice());
        let count = all.iter().filter(|point| point.readable()).count();
        let readable = if count == all.len() {
            Arc::clone(&all)
        } else if count == 0 {
            empty_runtime_points()
        } else {
            let mut points = Vec::with_capacity(count);
            points.extend(all.iter().filter(|point| point.readable()).cloned());
            Arc::from(points.into_boxed_slice())
        };
        Self { all, readable }
    }
}

/// Unified point entry stored in the runtime index.
///
/// Keeping `RuntimePoint` and its derived `PointMeta` together:
/// - avoids dual-map drift
/// - enables single-lookup hot paths (write-point)
/// - reduces the risk of deadlocks caused by cross-DashMap lock ordering
#[derive(Clone)]
pub struct PointEntry {
    read_only: Option<Arc<PointMeta>>,
    pub point: Arc<dyn RuntimePoint>,
    pub meta: Arc<PointMeta>,
}

impl PointEntry {
    /// Precompute the downgraded metadata once. A write-only target is never exposed as readable.
    pub(crate) fn new(point: Arc<dyn RuntimePoint>, meta: Arc<PointMeta>) -> Self {
        let read_only = match meta.access_mode {
            AccessMode::Read => Some(Arc::clone(&meta)),
            AccessMode::ReadWrite => Some(Arc::new(PointMeta {
                access_mode: AccessMode::Read,
                ..(*meta).clone()
            })),
            AccessMode::Write => None,
        };
        Self {
            point,
            meta,
            read_only,
        }
    }
}

/// Aggregated runtime index for channels, devices, and their children.
///
/// Centralizes all high-frequency maps to improve cohesion and encapsulation.
#[derive(Clone)]
pub struct RuntimeIndex {
    // channel_id -> ChannelInstance
    pub channels: Arc<DashMap<i32, ChannelInstance>>,
    grants: Arc<DashMap<i32, Grants>>,
    /// Commit order shared by subscription retirement, grant publication and channel changes.
    /// Take after owner-specific gates. Never keep this through plugin activation or I/O.
    pub(crate) publication: Arc<Mutex<()>>,
    // device_id -> DeviceInstance
    pub devices: Arc<DashMap<i32, DeviceInstance>>,
    // device_name -> device_id
    pub device_name_index: Arc<DashMap<Arc<str>, i32>>,
    // channel_id -> set of device_id
    pub channel_devices: Arc<DashMap<i32, Arc<[i32]>>>,
    // Publish both views through the same entry so collection never sees a stale subset.
    device_points: Arc<DashMap<i32, DevicePointSnapshot>>,
    /// point_id -> point entry (point + meta) for control-plane and northward lookups.
    pub point_entries_by_id: Arc<DashMap<i32, Arc<PointEntry>>>,
    // device_id -> actions (stored as Arc slice to avoid per-read Vec allocations)
    pub device_actions: DeviceActionsIndex,

    /// Reverse lookup: (channel_name, device_name, point_key) -> point_id.
    ///
    /// This is primarily used by write-back paths and topic-based routing.
    pub point_id_by_path: Arc<DashMap<String, i32>>,

    /// Broadcast channel for runtime topology deltas.
    ///
    /// Northward plugins can subscribe to keep local caches in sync.
    pub runtime_delta_tx: Sender<RuntimeDelta>,
}

impl Default for RuntimeIndex {
    fn default() -> Self {
        let (runtime_delta_tx, _) = broadcast::channel(1024);
        Self {
            channels: Arc::new(DashMap::new()),
            grants: Arc::new(DashMap::new()),
            publication: Arc::new(Mutex::new(())),
            devices: Arc::new(DashMap::new()),
            device_name_index: Arc::new(DashMap::new()),
            channel_devices: Arc::new(DashMap::new()),
            device_points: Arc::new(DashMap::new()),
            point_entries_by_id: Arc::new(DashMap::new()),
            device_actions: Arc::new(DashMap::new()),
            point_id_by_path: Arc::new(DashMap::new()),
            runtime_delta_tx,
        }
    }
}

impl RuntimeIndex {
    /// Clear all in-memory runtime tables (best-effort).
    ///
    /// # Notes
    /// - This is a **control-plane** operation intended for shutdown paths.
    /// - This does **not** reset `runtime_delta_tx` to keep subscribers stable.
    pub fn clear(&self) {
        self.grants.clear();
        self.device_points.clear();
        self.point_entries_by_id.clear();
        self.point_id_by_path.clear();
        self.device_actions.clear();
        self.channel_devices.clear();
        self.device_name_index.clear();
        self.devices.clear();
        self.channels.clear();
    }

    /// Read and execute permissions remain distinct even for an all-devices subscription.
    pub(crate) fn application_meta(
        &self,
        entry: &PointEntry,
        app_id: i32,
        app_revision: u64,
    ) -> Option<Arc<PointMeta>> {
        if !entry.meta.writable() {
            return Some(Arc::clone(&entry.meta));
        }
        let grant = Grant {
            app_id,
            app_revision,
            subject: Subject::Point,
            device_id: entry.meta.device_id,
            target_id: entry.meta.point_id,
        };
        if self
            .grants
            .get(&entry.meta.channel_id)
            .is_some_and(|set| set.entries.binary_search(&grant).is_ok())
        {
            Some(Arc::clone(&entry.meta))
        } else {
            entry.read_only.as_ref().map(Arc::clone)
        }
    }

    /// Recheck the submitted app and target against the same installed permission snapshot.
    pub(crate) fn authorized(&self, id: i32, revision: u64, grant: Grant) -> bool {
        self.grants.get(&id).is_some_and(|set| {
            set.revision == revision && set.entries.binary_search(&grant).is_ok()
        })
    }

    /// The router publishes scope removals separately. Remove cached grant rows before
    /// replacing that router snapshot, so restoring a subscription cannot resurrect a write.
    pub(crate) fn restrict_grants(&self, app: Option<i32>, permits: impl Fn(i32) -> bool) {
        self.grants.retain(|_, claims| {
            claims.entries.retain(|grant| {
                app.is_some_and(|id| id != grant.app_id) || permits(grant.device_id)
            });
            !claims.entries.is_empty()
        });
    }

    /// Announce the actual access-mode change without generating new point samples.
    pub(crate) fn publish_grants(&self, id: i32, grants: Option<Grants>) {
        let previous = match grants {
            Some(claims) if !claims.entries.is_empty() => self.grants.insert(id, claims),
            _ => self.grants.remove(&id).map(|(_, set)| set),
        };
        if previous.is_none() && !self.grants.contains_key(&id) {
            return;
        }
        for device_id in self.channel_device_ids(id) {
            let Some(device) = self
                .devices
                .get(&device_id)
                .map(|item| Arc::clone(&item.config))
            else {
                continue;
            };
            let updated = self.get_writable_data_points(device_id);
            if updated.is_empty() {
                continue;
            }
            let _notified = self.runtime_delta_tx.send(RuntimeDelta::PointsChanged {
                device,
                added: Vec::new(),
                updated,
                removed: Vec::new(),
            });
        }
    }

    /// Get device ids bound to a channel (best-effort snapshot).
    ///
    /// # Notes
    /// This is a control-plane helper. It rebuilds a `Vec` from an `Arc<[i32]>`.
    pub fn channel_device_ids(&self, channel_id: i32) -> Vec<i32> {
        self.channel_devices
            .get(&channel_id)
            .map(|e| e.value().iter().copied().collect())
            .unwrap_or_default()
    }

    /// Atomically add one device id into the `channel_id -> [device_id]` mapping.
    ///
    /// # Concurrency
    /// This method updates the entry under a `DashMap` entry guard to avoid lost updates.
    pub fn add_device_to_channel(&self, channel_id: i32, device_id: i32) {
        match self.channel_devices.entry(channel_id) {
            DashEntry::Occupied(mut occ) => {
                let mut ids: Vec<i32> = occ.get().iter().copied().collect();
                if !ids.contains(&device_id) {
                    ids.push(device_id);
                    *occ.get_mut() = Arc::from(ids.into_boxed_slice());
                }
            }
            DashEntry::Vacant(vac) => {
                vac.insert(Arc::from(vec![device_id].into_boxed_slice()));
            }
        }
    }

    /// Atomically remove one device id from the `channel_id -> [device_id]` mapping.
    ///
    /// # Notes
    /// This keeps empty slices instead of removing the key to avoid races deleting concurrent inserts.
    pub fn remove_device_from_channel(&self, channel_id: i32, device_id: i32) {
        match self.channel_devices.entry(channel_id) {
            DashEntry::Occupied(mut occ) => {
                let mut ids: Vec<i32> = occ.get().iter().copied().collect();
                let before = ids.len();
                ids.retain(|x| *x != device_id);
                if ids.len() != before {
                    *occ.get_mut() = Arc::from(ids.into_boxed_slice());
                }
            }
            DashEntry::Vacant(_) => {}
        }
    }

    /// Snapshot the runtime point slice for a device, if present.
    pub fn device_points_slice(&self, device_id: i32) -> Option<RuntimePointSlice> {
        self.device_points
            .get(&device_id)
            .map(|entry| Arc::clone(&entry.all))
    }

    /// Replace a device's points with a new slice (atomic write).
    pub fn set_device_points(&self, device_id: i32, points: Vec<Arc<dyn RuntimePoint>>) {
        self.device_points
            .insert(device_id, DevicePointSnapshot::new(points));
    }

    /// Remove both point views together and return all points for topology retirement.
    pub(super) fn remove_device_points(&self, device_id: i32) -> Option<RuntimePointSlice> {
        self.device_points
            .remove(&device_id)
            .map(|(_, points)| points.all)
    }

    /// Snapshot the precomputed readable points for a collection tick.
    pub(crate) fn readable_device_points(&self, device_id: i32) -> RuntimePointSlice {
        self.device_points
            .get(&device_id)
            .map(|entry| Arc::clone(&entry.readable))
            .unwrap_or_else(empty_runtime_points)
    }

    /// Atomically mutate device points under the DashMap entry guard.
    ///
    /// # Safety
    /// The closure MUST NOT touch other `DashMap`s to avoid lock ordering risks.
    pub fn mutate_device_points<R>(
        &self,
        device_id: i32,
        f: impl FnOnce(&mut Vec<Arc<dyn RuntimePoint>>) -> R,
    ) -> R {
        match self.device_points.entry(device_id) {
            DashEntry::Occupied(mut occ) => {
                let mut points = occ.get().all.to_vec();
                let result = f(&mut points);
                *occ.get_mut() = DevicePointSnapshot::new(points);
                result
            }
            DashEntry::Vacant(vac) => {
                let mut points = Vec::new();
                let result = f(&mut points);
                vac.insert(DevicePointSnapshot::new(points));
                result
            }
        }
    }

    /// Snapshot the runtime action slice for a device, if present.
    pub fn device_actions_slice(&self, device_id: i32) -> Option<RuntimeActionSlice> {
        self.device_actions
            .get(&device_id)
            .map(|e| Arc::clone(e.value()))
    }

    /// Replace a device's actions with a new slice (atomic write).
    pub fn set_device_actions(&self, device_id: i32, actions: Vec<Arc<dyn RuntimeAction>>) {
        match self.device_actions.entry(device_id) {
            DashEntry::Occupied(mut occ) => {
                *occ.get_mut() = Arc::from(actions.into_boxed_slice());
            }
            DashEntry::Vacant(vac) => {
                vac.insert(Arc::from(actions.into_boxed_slice()));
            }
        }
    }

    /// Atomically mutate device actions under the DashMap entry guard.
    ///
    /// # Safety
    /// The closure MUST NOT touch other `DashMap`s to avoid lock ordering risks.
    pub fn mutate_device_actions<R>(
        &self,
        device_id: i32,
        f: impl FnOnce(&mut Vec<Arc<dyn RuntimeAction>>) -> R,
    ) -> R {
        match self.device_actions.entry(device_id) {
            DashEntry::Occupied(mut occ) => {
                let mut v: Vec<Arc<dyn RuntimeAction>> = occ.get().iter().cloned().collect();
                let r = f(&mut v);
                *occ.get_mut() = Arc::from(v.into_boxed_slice());
                r
            }
            DashEntry::Vacant(vac) => {
                let mut v: Vec<Arc<dyn RuntimeAction>> = Vec::new();
                let r = f(&mut v);
                vac.insert(Arc::from(v.into_boxed_slice()));
                r
            }
        }
    }

    /// Get points for a specific device (returns a cached empty slice when missing).
    pub fn get_device_points(&self, device_id: i32) -> RuntimePointSlice {
        self.device_points_slice(device_id)
            .unwrap_or_else(empty_runtime_points)
    }

    /// Get actions for a specific device (returns a cached empty slice when missing).
    pub fn get_device_actions(&self, device_id: i32) -> RuntimeActionSlice {
        self.device_actions_slice(device_id)
            .unwrap_or_else(empty_runtime_actions)
    }

    /// Get readable points for a device (best-effort snapshot).
    pub fn get_readable_data_points(&self, device_id: i32) -> Vec<Arc<dyn RuntimePoint>> {
        self.readable_device_points(device_id).to_vec()
    }

    /// Get writable points for a device (best-effort snapshot).
    pub fn get_writable_data_points(&self, device_id: i32) -> Vec<Arc<dyn RuntimePoint>> {
        self.get_device_points(device_id)
            .iter()
            .filter(|&p| p.writable())
            .cloned()
            .collect()
    }

    /// Upsert point entry indexes for a runtime point.
    ///
    /// # Notes
    /// This is called on topology changes and is not a hot path.
    pub fn upsert_point_entry(
        &self,
        channel_name: &str,
        device: &Arc<dyn RuntimeDevice>,
        point: &Arc<dyn RuntimePoint>,
        description: Option<Arc<str>>,
    ) {
        // If path changes, remove the old reverse mapping first (drop map guard before removal).
        let old_key = self.point_entries_by_id.get(&point.id()).map(|old| {
            let m = &old.value().meta;
            make_point_path_key(
                m.channel_name.as_ref(),
                m.device_name.as_ref(),
                m.point_key.as_ref(),
            )
        });
        if let Some(old_key) = old_key {
            self.point_id_by_path.remove(&old_key);
        }

        let channel_id = device.channel_id();
        let meta = PointMeta {
            point_id: point.id(),
            channel_id,
            channel_name: channel_name.into(),
            device_id: device.id(),
            device_name: device.device_name().into(),
            point_name: point.name().into(),
            point_key: point.key().into(),
            data_type: point.data_type(),
            point_type: point.r#type(),
            access_mode: point.access_mode(),
            unit: point.unit().map(Into::into),
            min_value: point.min_value(),
            max_value: point.max_value(),
            transform: *point.transform(),
            description: description.map(Into::into),
        };
        let meta = Arc::new(meta);
        let entry = Arc::new(PointEntry::new(Arc::clone(point), Arc::clone(&meta)));
        let key = make_point_path_key(
            meta.channel_name.as_ref(),
            meta.device_name.as_ref(),
            meta.point_key.as_ref(),
        );
        // Insert the entry first so `point_id -> meta` is immediately consistent.
        self.point_entries_by_id.insert(meta.point_id, entry);
        self.point_id_by_path.insert(key, meta.point_id);
    }

    /// Remove one point entry by `point_id` and clear its reverse mapping.
    pub fn remove_point_by_id(&self, point_id: i32) {
        // Remove the entry first and derive the reverse key from the removed value.
        // This avoids an extra DashMap lookup on hot paths like bulk delete/clear.
        if let Some((_k, entry)) = self.point_entries_by_id.remove(&point_id) {
            let m = &entry.meta;
            let old_key = make_point_path_key(
                m.channel_name.as_ref(),
                m.device_name.as_ref(),
                m.point_key.as_ref(),
            );
            self.point_id_by_path.remove(&old_key);
        }
    }

    /// Lookup `point_id` by `(channel_name, device_name, point_key)` without allocating.
    ///
    /// # Performance
    /// - This uses a thread-local buffer to build the composite key and performs a `DashMap` lookup
    ///   by `&str`, avoiding per-call heap allocations.
    ///
    /// # Safety
    /// - The lookup key is only valid during the call; this function never `.await`.
    pub fn lookup_point_path_id(
        &self,
        channel_name: &str,
        device_name: &str,
        point_key: &str,
    ) -> Option<i32> {
        with_point_path_key(channel_name, device_name, point_key, |key| {
            self.point_id_by_path.get(key).map(|e| *e.value())
        })
    }
}
