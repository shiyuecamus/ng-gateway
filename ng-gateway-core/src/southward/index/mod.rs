use super::{
    internal::{
        empty_runtime_actions, empty_runtime_points, make_point_path_key, with_point_path_key,
    },
    native_driver::RuntimeDriver,
    ChannelInstance, DeviceInstance,
};
use broadcast::Sender;
use dashmap::{
    mapref::{entry::Entry as DashEntry, one::Ref},
    DashMap,
};
use ng_gateway_domain::{
    domain::control::access::{Access, ControlObject, Grant},
    error::{NGError, NGResult},
    ports::channel_activation::Grants,
};
use ng_gateway_models::identity::{ActionId, ConfigurationRevision, DeviceId, PointId};
use ng_gateway_runtime::{admission::ByteBudget, allocation::Buffer};
use ng_gateway_sdk::{
    northward::model::PointMeta,
    southward::{
        types::{AccessMode, Status},
        RuntimeAction, RuntimeDelta, RuntimeDevice, RuntimePoint,
    },
};
use std::sync::{Arc, Weak};
use tokio::sync::{broadcast, Mutex, MutexGuard, RwLock};

/// Shared runtime point slice stored in the index.
pub type RuntimePointSlice = Arc<[Arc<dyn RuntimePoint>]>;

/// Shared runtime action slice stored in the index.
pub type RuntimeActionSlice = Arc<[Arc<dyn RuntimeAction>]>;

/// The two namespaces cannot substitute for one another.
#[derive(Clone, Copy)]
pub(crate) enum ActionLookup<'a> {
    Id(ActionId),
    Command(&'a str),
}

/// Sorted positions keep private indexes separate from the published order.
/// The index buffers retain their original credits until this entry retires.
pub(super) struct DeviceActions {
    pub(super) entries: RuntimeActionSlice,
    ids: Buffer<usize>,
    commands: Buffer<usize>,
}

impl DeviceActions {
    pub(super) fn new(actions: Vec<Arc<dyn RuntimeAction>>, budget: &ByteBudget) -> NGResult<Self> {
        let mut ids =
            Buffer::try_new(budget, actions.len(), |i| i).map_err(|_| NGError::DataAdmission)?;
        let mut commands =
            Buffer::try_new(budget, actions.len(), |i| i).map_err(|_| NGError::DataAdmission)?;
        ids.sort_unstable_by_key(|&i| actions[i].id());
        commands.sort_unstable_by(|&a, &b| actions[a].command().cmp(actions[b].command()));
        Ok(Self {
            entries: Arc::from(actions.into_boxed_slice()),
            ids,
            commands,
        })
    }
}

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

type ChannelGates = DashMap<i32, Weak<RwLock<ChannelGate>>>;

/// The installation, owned permits and queued futures keep this identity
/// alive. Neither direction of the registry link owns the other endpoint.
pub(crate) struct ChannelGate {
    channel: i32,
    registry: Weak<ChannelGates>,
    identity: Weak<RwLock<Self>>,
}

impl ChannelGate {
    fn create(channel: i32, registry: &Arc<ChannelGates>) -> Arc<RwLock<Self>> {
        Arc::new_cyclic(|identity| {
            RwLock::new(Self {
                channel,
                registry: Arc::downgrade(registry),
                identity: Weak::clone(identity),
            })
        })
    }
}

impl Drop for ChannelGate {
    fn drop(&mut self) {
        // After the last strong reference was released a successor may
        // already have replaced the dead weak entry on the same shard.
        if let Some(registry) = self.registry.upgrade() {
            registry.remove_if(&self.channel, |_, current| current.ptr_eq(&self.identity));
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
    /// Serialize durable cutovers and grant publication after the owner-specific
    /// gates. The value advances before each application or subscription change.
    /// Device identity is protected by installation and never waits on this gate.
    pub(crate) publication: Arc<Mutex<u64>>,
    /// The database publication guard is released before activation. This
    /// separate gate protects removal and installation of the runtime maps.
    pub(crate) install: Arc<RwLock<()>>,
    /// The same channel gate protects configuration, selection and dispatch.
    /// Sharing the runtime index must never create a second set of permits.
    channel_gates: Arc<ChannelGates>,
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
    // Install both lookup orders atomically with the immutable published slice.
    pub(super) device_actions: Arc<DashMap<i32, DeviceActions>>,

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
            publication: Arc::new(Mutex::new(0)),
            install: Arc::new(RwLock::new(())),
            channel_gates: Arc::new(DashMap::new()),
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

/// A single-target review must not copy unrelated writable points. Full
/// invalidation remains necessary on a channel fence or a revision switch.
enum GrantNotice {
    Unchanged,
    Point(DeviceId, PointId),
    Channel,
}

impl GrantNotice {
    fn between(before: Option<&Grants>, after: Option<&Grants>, fenced: bool) -> Self {
        if fenced && before.is_some()
            || matches!((before, after), (Some(a), Some(b)) if a.revision != b.revision)
        {
            return Self::Channel;
        }
        // The activation reader sorts grants by device, target, app and
        // revision. Merge both sets without allocating a second grant table.
        let mut old = before.into_iter().flat_map(|s| s.entries.iter()).peekable();
        let mut new = after.into_iter().flat_map(|s| s.entries.iter()).peekable();
        let mut changed = None;
        loop {
            let row = match (old.peek(), new.peek()) {
                (Some(a), Some(b)) if a == b => {
                    old.next();
                    new.next();
                    continue;
                }
                (Some(a), Some(b)) if a < b => old.next(),
                (Some(_), Some(_)) | (None, Some(_)) => new.next(),
                (Some(_), None) => old.next(),
                (None, None) => break,
            };
            if let Some(Grant {
                device_id,
                target: ControlObject::Point(id),
                ..
            }) = row
            {
                let key = (*device_id, *id);
                if *changed.get_or_insert(key) != key {
                    return Self::Channel;
                }
            }
        }
        match changed {
            Some((device, point)) => Self::Point(device, point),
            None => Self::Unchanged,
        }
    }
}

impl RuntimeIndex {
    /// Select or publish one lock while holding the entry, including when
    /// an old finalizer has started and can no longer be upgraded.
    pub(crate) fn channel_gate(&self, channel_id: i32) -> Arc<RwLock<ChannelGate>> {
        let mut current = self.channel_gates.entry(channel_id).or_default();
        if let Some(owner) = current.upgrade() {
            return owner;
        }
        let owner = ChannelGate::create(channel_id, &self.channel_gates);
        *current = Arc::downgrade(&owner);
        owner
    }

    /// A global installation need not reject an unrelated control. When a
    /// batch is replacing maps, use the first result only to locate an existing
    /// channel gate. Repeat the complete lookup under that permit. An absent,
    /// changing or replaced owner is transient, never a new binding.
    pub(crate) fn select_control_device(
        &self,
        lookup: impl Fn() -> NGResult<(DeviceId, Arc<dyn RuntimeDevice>)>,
    ) -> NGResult<(DeviceId, Arc<dyn RuntimeDevice>)> {
        if let Ok(_installed) = self.install.try_read() {
            return lookup();
        }
        let (id, candidate) = lookup().map_err(|_| NGError::ServiceUnavailable)?;
        let gate = self
            .channel_gates
            .get(&candidate.channel_id())
            .and_then(|entry| entry.upgrade())
            .ok_or(NGError::ServiceUnavailable)?;
        let _stable = gate
            .try_read_owned()
            .map_err(|_| NGError::ServiceUnavailable)?;
        let (confirmed, device) = lookup().map_err(|_| NGError::ServiceUnavailable)?;
        if confirmed != id || !Arc::ptr_eq(&candidate, &device) {
            return Err(NGError::ServiceUnavailable);
        }
        Ok((confirmed, device))
    }

    /// Activation rejects duplicate device names across both the batch and
    /// unaffected channels. Hold the same gate that covers removing and
    /// reinstalling both indexes. The caller must recheck under the channel permit.
    pub(crate) fn resolve_device_identity(
        &self,
        device_id: Option<DeviceId>,
        device_name: Option<&str>,
    ) -> NGResult<(DeviceId, Arc<dyn RuntimeDevice>)> {
        self.select_control_device(|| {
            let rejected = || {
                NGError::ControlTargetRejected("Device target is absent, inconsistent or ambiguous")
            };
            let id = match (device_id, device_name) {
                (Some(id), _) => id,
                (None, Some(name)) => self
                    .device_name_index
                    .get(name)
                    .map(|entry| *entry)
                    .ok_or_else(rejected)?
                    .try_into()?,
                (None, None) => return Err(rejected()),
            };
            let device = self.devices.get(&i32::from(id)).ok_or_else(rejected)?;
            if device.config.id() != i32::from(id)
                || device_name.is_some_and(|name| name != device.config.device_name())
            {
                return Err(rejected());
            }
            Ok((id, Arc::clone(&device.config)))
        })
    }

    /// Recheck the exact device after acquiring its channel gate. A rename
    /// or same-channel replacement must not redirect a pending command.
    pub(crate) fn control_driver(
        &self,
        id: DeviceId,
        selected: &Arc<dyn RuntimeDevice>,
        requested_name: Option<&str>,
    ) -> NGResult<RuntimeDriver> {
        self.devices
            .get(&i32::from(id))
            .filter(|current| {
                Arc::ptr_eq(&current.config, selected)
                    && current.config.id() == i32::from(id)
                    && requested_name.is_none_or(|name| current.config.device_name() == name)
            })
            .map(|current| current.driver.clone())
            .ok_or_else(|| {
                NGError::ConfigurationConflict("Device changed during control resolution".into())
            })
    }

    /// The caller holds the channel gate or publication lock. Recheck the
    /// entire reverse binding, including the converted point, before use.
    pub(crate) fn control_point(&self, device_id: DeviceId, key: &str) -> Option<Arc<PointEntry>> {
        let id = i32::from(device_id);
        let device = Arc::clone(&self.devices.get(&id)?.config);
        let channel = Arc::clone(&self.channels.get(&device.channel_id())?.config);
        let entry = self.point_by_path(channel.name(), device.device_name(), key)?;
        let meta = &entry.meta;
        (device.id() == id && meta.device_id == id && meta.channel_id == device.channel_id())
            .then(|| Arc::clone(entry.value()))
    }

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
            app_id: app_id.try_into().ok()?,
            app_revision: app_revision.try_into().ok()?,
            device_id: entry.meta.device_id.try_into().ok()?,
            target: ControlObject::Point(entry.meta.point_id.try_into().ok()?),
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
    pub(crate) fn authorized(
        &self,
        id: i32,
        revision: ConfigurationRevision,
        grant: Grant,
    ) -> bool {
        self.grants.get(&id).is_some_and(|set| {
            set.revision == revision && set.entries.binary_search(&grant).is_ok()
        })
    }

    /// Invalidate concurrent target projections before the first SQL change,
    /// even if the caller subsequently loses the durable commit acknowledgement.
    pub(crate) async fn begin_application_change(&self) -> NGResult<MutexGuard<'_, u64>> {
        let mut version = self.publication.lock().await;
        *version = version.checked_add(1).ok_or(NGError::ServiceUnavailable)?;
        Ok(version)
    }

    /// The router publishes scope removals separately. Remove cached grant rows before
    /// replacing that router snapshot, so restoring a subscription cannot resurrect a write.
    pub(crate) fn restrict_grants(&self, app: Option<i32>, permits: impl Fn(i32) -> bool) {
        self.grants.retain(|_, claims| {
            claims.entries.retain(|grant| {
                app.is_some_and(|id| id != i32::from(grant.app_id))
                    || permits(grant.device_id.into())
            });
            !claims.entries.is_empty()
        });
    }

    /// Update only the reviewed coordinate of a known, complete activation.
    /// Missing or superseded baselines require a new authoritative read.
    pub(crate) fn publish_access(&self, approved: &Access) -> NGResult<bool> {
        let address = approved.address;
        let channel = i32::from(address.channel_id);
        let device = i32::from(address.device_id);
        let enabled = self.devices.get(&device).is_some_and(|current| {
            current.config.id() == device
                && current.config.channel_id() == channel
                && current.config.status() == Status::Enabled
        });
        let Some(mut grants) = self.grants.get_mut(&channel) else {
            return Ok(false);
        };
        if grants.revision != approved.revision {
            return Ok(false);
        }
        let changed = grants.replace_target(approved, enabled)?;
        drop(grants);
        if let (true, ControlObject::Point(point)) = (changed, address.target) {
            self.notify_grants(channel, GrantNotice::Point(address.device_id, point));
        }
        Ok(true)
    }

    /// Announce the actual access-mode change without generating new point samples.
    pub(crate) fn publish_grants(&self, id: i32, grants: Option<Grants>) {
        let fenced = grants.is_none();
        let previous = match grants {
            Some(claims) if !claims.entries.is_empty() => self.grants.insert(id, claims),
            _ => self.grants.remove(&id).map(|(_, set)| set),
        };
        let notice =
            GrantNotice::between(previous.as_ref(), self.grants.get(&id).as_deref(), fenced);
        self.notify_grants(id, notice);
    }

    fn notify_grants(&self, id: i32, notice: GrantNotice) {
        match notice {
            GrantNotice::Unchanged => return,
            GrantNotice::Point(device, point) => {
                let device_id = i32::from(device);
                let owner = self
                    .devices
                    .get(&device_id)
                    .filter(|entry| entry.config.channel_id() == id)
                    .map(|entry| Arc::clone(&entry.config));
                let updated = self
                    .point_entries_by_id
                    .get(&i32::from(point))
                    .filter(|entry| {
                        entry.meta.device_id == device_id
                            && entry.meta.channel_id == id
                            && entry.point.device_id() == device_id
                            && entry.point.id() == i32::from(point)
                            && entry.point.writable()
                    })
                    .map(|entry| Arc::clone(&entry.point));
                if let (Some(device), Some(point)) = (owner, updated) {
                    let _notified = self.runtime_delta_tx.send(RuntimeDelta::PointsChanged {
                        device,
                        added: Vec::new(),
                        updated: vec![point],
                        removed: Vec::new(),
                    });
                    return;
                }
                // A missing reverse binding cannot justify skipping notification.
            }
            GrantNotice::Channel => {}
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

    /// Snapshot the runtime actions in their publication order.
    pub fn device_actions_slice(&self, device_id: i32) -> Option<RuntimeActionSlice> {
        self.device_actions
            .get(&device_id)
            .map(|e| Arc::clone(&e.entries))
    }

    /// Resolve a unique command or ID without scanning unrelated actions.
    pub(crate) fn control_action(
        &self,
        device: DeviceId,
        key: ActionLookup<'_>,
    ) -> NGResult<Arc<dyn RuntimeAction>> {
        let missing = || NGError::ControlTargetRejected("Control action is unavailable");
        let actions = self
            .device_actions
            .get(&i32::from(device))
            .ok_or_else(missing)?;
        let positions = match key {
            ActionLookup::Id(_) => &actions.ids,
            ActionLookup::Command(_) => &actions.commands,
        };
        let compare = |index: &usize| {
            let action = &actions.entries[*index];
            match key {
                ActionLookup::Id(id) => action.id().cmp(&i32::from(id)),
                ActionLookup::Command(command) => action.command().cmp(command),
            }
        };
        let first = positions.partition_point(|i| compare(i).is_lt());
        let index = positions
            .get(first)
            .filter(|i| compare(i).is_eq())
            .ok_or_else(missing)?;
        if positions.get(first + 1).is_some_and(|i| compare(i).is_eq()) {
            return Err(NGError::ControlTargetRejected(
                "Control command is ambiguous",
            ));
        }
        let action = &actions.entries[*index];
        if action.device_id() != i32::from(device) {
            return Err(missing());
        }
        Ok(Arc::clone(action))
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

    /// Pin the point only after rechecking the requested path against its
    /// current owner. An old reverse ID alone is not a valid binding.
    ///
    /// # Performance
    /// - This uses a thread-local buffer to build the composite key and performs a `DashMap` lookup
    ///   by `&str`, avoiding per-call heap allocations.
    ///
    /// # Safety
    /// - The lookup key is only valid during the call; this function never `.await`.
    pub(crate) fn point_by_path(
        &self,
        channel_name: &str,
        device_name: &str,
        point_key: &str,
    ) -> Option<Ref<'_, i32, Arc<PointEntry>>> {
        let id = with_point_path_key(channel_name, device_name, point_key, |key| {
            self.point_id_by_path.get(key).map(|e| *e.value())
        })?;
        self.point_entries_by_id.get(&id).filter(|entry| {
            let meta = &entry.meta;
            meta.point_id == id
                && meta.channel_name.as_ref() == channel_name
                && meta.device_name.as_ref() == device_name
                && meta.point_key.as_ref() == point_key
                && entry.point.id() == id
                && entry.point.device_id() == meta.device_id
                && entry.point.key() == point_key
        })
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/southward/index.rs"]
mod tests;
