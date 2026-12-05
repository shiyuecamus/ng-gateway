//! Subscription router for efficient device-to-app mapping
//!
//! Resolves which apps should receive data from specific devices based on subscriptions.
//! Uses DashMap indexes and original-domain immutable subscription data.

use arc_swap::ArcSwap;
use broadcast::{Receiver, Sender};
use dashmap::{mapref::entry::Entry as DashEntry, DashMap};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, PreparedShared, Shared},
};
use ng_gateway_sdk::northward::runtime_api::ScopeChange;
use std::{
    cmp::Ordering,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    sync::{Arc, LazyLock},
};
use tokio::sync::broadcast;
use tracing::{debug, info};

type AppId = i32;
type Priority = i16;
type AppPriority = (AppId, Priority);
type AppPriorityList = Arc<Vec<AppPriority>>;
type DeviceSubscriptions = DashMap<AppId, AppPriorityList>;

static EMPTY_SUBSCRIPTIONS: LazyLock<AppPriorityList> = LazyLock::new(|| Arc::new(Vec::new()));

fn cmp_app_priority(a: &AppPriority, b: &AppPriority) -> Ordering {
    // Higher priority first; tie-break by app_id to keep ordering deterministic.
    b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0))
}

fn sort_by_priority(entries: &mut [AppPriority]) {
    if entries.len() <= 1 {
        return;
    }
    // We do not require stable ordering, only deterministic ordering.
    entries.sort_unstable_by(cmp_app_priority);
}

fn insert_sorted(entries: &mut Vec<AppPriority>, value: AppPriority) {
    // Keep the vector sorted by (priority desc, app_id asc).
    // Binary search gives O(log n) lookup; insert is O(n) due to shifting.
    // This is still typically cheaper than full sort O(n log n) for incremental updates.
    match entries.binary_search_by(|probe| cmp_app_priority(probe, &value)) {
        Ok(pos) | Err(pos) => entries.insert(pos, value),
    }
}

/// Subscription information for an app
#[derive(Debug)]
pub struct SubscriptionInfo {
    /// App ID
    pub app_id: i32,
    /// Subscribe to all devices?
    pub all_devices: bool,
    /// Specific device IDs (if not all_devices)
    device_ids: Buffer<i32>,
    /// Logical unique view; the complete physical array remains admitted.
    device_count: usize,
    /// Priority for routing (higher = processed first)
    pub priority: i16,
    /// None and an explicitly empty list preserve different legacy route states.
    specific: bool,
    /// Identity witness for the existing process domain, never a new quota.
    original: ByteBudget,
}

impl SubscriptionInfo {
    /// Admit real receiving controls and backing before copying accepted IDs.
    pub fn new(
        original: &ByteBudget,
        app_id: i32,
        all_devices: bool,
        ids: Option<&[i32]>,
        priority: i16,
    ) -> StdResult<Shared<Self>> {
        let storage = PreparedShared::try_new(original)?;
        let values = if all_devices {
            &[][..]
        } else {
            ids.unwrap_or_default()
        };
        let mut device_ids = Buffer::try_new(original, values.len(), |index| values[index])?;
        device_ids.sort_unstable();
        let mut device_count = 0;
        for index in 0..device_ids.len() {
            if device_count == 0 || device_ids[index] != device_ids[device_count - 1] {
                device_ids[device_count] = device_ids[index];
                device_count += 1;
            }
        }
        storage.initialize(Self {
            app_id,
            all_devices,
            device_ids,
            device_count,
            priority,
            specific: ids.is_some(),
            original: original.clone(),
        })
    }

    /// Borrow normalized IDs while the exact original storage owner remains live.
    pub fn device_ids(&self) -> &[i32] {
        &self.device_ids[..self.device_count]
    }
}

/// Subscription router with concurrent indexes and admitted primary snapshots.
#[derive(Clone)]
pub struct SubscriptionRouter {
    /// The actual manager's existing original process domain.
    original: ByteBudget,
    /// Device ID -> List of (app_id, priority)
    /// For fast lookup: "which apps subscribe to this device?"
    ///
    /// Stored as a sorted `Arc<Vec<_>>` so the hot-path can merge without allocating or sorting.
    device_subscriptions: Arc<DeviceSubscriptions>,

    /// Apps that subscribe to ALL devices -> priority
    /// Used as the source-of-truth for rebuilds of the sorted cache.
    all_devices_apps: Arc<DashMap<i32, i16>>,

    /// Cached, globally sorted list of all-devices apps (app_id, priority).
    ///
    /// This avoids scanning `all_devices_apps` on every routed message.
    all_devices_sorted: Arc<ArcSwap<Vec<AppPriority>>>,

    /// App ID -> Subscription info
    /// For management operations (update, remove)
    app_subscriptions: Arc<DashMap<i32, Shared<SubscriptionInfo>>>,

    /// Bounded control-plane hint; lagged plugins rescan their scoped metadata.
    scope_changes: Sender<ScopeChange>,
}

/// Iterator merging per-device and all-devices subscriptions without allocating.
pub struct MergedApps {
    device: AppPriorityList,
    all: AppPriorityList,
    i: usize,
    j: usize,
}

impl MergedApps {
    fn new(device: AppPriorityList, all: AppPriorityList) -> Self {
        Self {
            device,
            all,
            i: 0,
            j: 0,
        }
    }
}

impl Iterator for MergedApps {
    type Item = AppId;

    fn next(&mut self) -> Option<Self::Item> {
        let dlen = self.device.len();
        let alen = self.all.len();
        if self.i >= dlen && self.j >= alen {
            return None;
        }

        if self.i >= dlen {
            let (app_id, _) = self.all[self.j];
            self.j += 1;
            return Some(app_id);
        }

        if self.j >= alen {
            let (app_id, _) = self.device[self.i];
            self.i += 1;
            return Some(app_id);
        }

        let (did, dpri) = self.device[self.i];
        let (aid, apri) = self.all[self.j];

        // Defensive de-dup in case an app accidentally appears in both sources.
        if did == aid {
            self.i += 1;
            self.j += 1;
            return Some(did);
        }

        // Merge by priority desc, tie-break by app_id asc for determinism.
        if dpri > apri || (dpri == apri && did < aid) {
            self.i += 1;
            Some(did)
        } else {
            self.j += 1;
            Some(aid)
        }
    }
}

impl SubscriptionRouter {
    /// Create a new empty router
    pub fn new(original: ByteBudget) -> Self {
        let (scope_changes, _) = broadcast::channel(256);
        Self {
            original,
            device_subscriptions: Arc::new(DashMap::new()),
            all_devices_apps: Arc::new(DashMap::new()),
            all_devices_sorted: Arc::new(ArcSwap::from_pointee(Vec::new())),
            app_subscriptions: Arc::new(DashMap::new()),
            scope_changes,
        }
    }

    /// Exact application/device scope without merging every application's route.
    pub fn permits(&self, app_id: i32, device_id: i32) -> bool {
        self.app_subscriptions.get(&app_id).is_some_and(|entry| {
            entry.all_devices || entry.device_ids().binary_search(&device_id).is_ok()
        })
    }

    /// Subscribe before reading the initial scope; a lagged consumer rescans.
    pub fn subscribe_scope_changes(&self) -> Receiver<ScopeChange> {
        self.scope_changes.subscribe()
    }

    /// Resolve which apps should receive data from a device
    ///
    /// Returns app IDs sorted by priority (highest first)
    pub fn resolve(&self, device_id: i32) -> Vec<i32> {
        self.resolve_iter(device_id).collect()
    }

    /// Return a merged iterator over subscribed apps for this device (priority desc).
    ///
    /// This avoids per-message allocations and avoids scanning the all-devices map.
    pub fn resolve_iter(&self, device_id: i32) -> MergedApps {
        let device = self
            .device_subscriptions
            .get(&device_id)
            .map(|entry| Arc::clone(entry.value()))
            .unwrap_or(Arc::clone(&EMPTY_SUBSCRIPTIONS));
        let all = self.all_devices_sorted.load_full();
        MergedApps::new(device, all)
    }

    /// Update subscription in the router
    ///
    /// This replaces the previous subscription for this app in the router.
    /// The subscription should already be persisted in the database.
    pub fn update(&self, sub: Shared<SubscriptionInfo>) -> StdResult<()> {
        if !sub.original.is_same_domain(&self.original) {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let app_id = sub.app_id;
        // Remove old subscriptions first
        self.remove_without_notice(app_id);

        if sub.all_devices {
            // Subscribe to all devices
            self.all_devices_apps.insert(app_id, sub.priority);
            self.refresh_all_devices_sorted();
            info!(
                "App {} subscribed to ALL devices (priority {})",
                app_id, sub.priority
            );
        } else if sub.specific {
            for device_id in sub.device_ids() {
                self.upsert_device_subscription(*device_id, app_id, sub.priority);
            }
        }
        if sub.all_devices || sub.specific {
            self.app_subscriptions.insert(app_id, sub);
        }
        let _ = self.scope_changes.send(ScopeChange::App(app_id));
        Ok(())
    }

    /// Remove all subscriptions for an app
    pub fn remove(&self, app_id: i32) {
        if self.remove_without_notice(app_id) {
            let _ = self.scope_changes.send(ScopeChange::App(app_id));
        }
    }

    fn remove_without_notice(&self, app_id: i32) -> bool {
        // Get subscription info
        let sub_info = match self.app_subscriptions.remove(&app_id) {
            Some((_, info)) => info,
            None => {
                debug!("App {} has no subscriptions to remove", app_id);
                return false;
            }
        };

        // Remove from all_devices if applicable
        if sub_info.all_devices {
            self.all_devices_apps.remove(&app_id);
            self.refresh_all_devices_sorted();
            info!("Removed app {} from all-devices subscriptions", app_id);
        } else {
            // Remove from specific device subscriptions
            for device_id in sub_info.device_ids() {
                self.remove_device_subscription(*device_id, app_id);
            }
            debug!(
                "Removed app {} from {} device subscriptions",
                app_id,
                sub_info.device_ids().len()
            );
        }
        true
    }

    /// Check if an app has any subscriptions
    pub fn has_subscriptions(&self, app_id: i32) -> bool {
        self.app_subscriptions.contains_key(&app_id)
    }

    /// Get subscription info for an app
    pub fn get_subscription_info(&self, app_id: i32) -> Option<Shared<SubscriptionInfo>> {
        self.app_subscriptions
            .get(&app_id)
            .map(|entry| entry.value().clone())
    }

    /// Get total number of apps with subscriptions
    pub fn total_apps(&self) -> usize {
        self.app_subscriptions.len()
    }

    /// Get total number of devices with subscriptions
    pub fn total_devices(&self) -> usize {
        self.device_subscriptions.len()
    }

    /// Clear all subscriptions (useful for testing or shutdown)
    pub fn clear(&self) {
        self.device_subscriptions.clear();
        self.all_devices_apps.clear();
        self.all_devices_sorted.store(Arc::new(Vec::new()));
        self.app_subscriptions.clear();
        let _ = self.scope_changes.send(ScopeChange::All);
        info!("Cleared all subscriptions");
    }

    fn refresh_all_devices_sorted(&self) {
        let mut entries: Vec<AppPriority> = self
            .all_devices_apps
            .iter()
            .map(|e| (*e.key(), *e.value()))
            .collect();
        sort_by_priority(&mut entries);
        self.all_devices_sorted.store(Arc::new(entries));
    }

    fn upsert_device_subscription(&self, device_id: i32, app_id: i32, priority: i16) {
        match self.device_subscriptions.entry(device_id) {
            DashEntry::Vacant(v) => {
                v.insert(Arc::new(vec![(app_id, priority)]));
            }
            DashEntry::Occupied(mut o) => {
                let mut vec = (**o.get()).clone();
                insert_sorted(&mut vec, (app_id, priority));
                o.insert(Arc::new(vec));
            }
        }
    }

    fn remove_device_subscription(&self, device_id: i32, app_id: i32) {
        let Some(mut entry) = self.device_subscriptions.get_mut(&device_id) else {
            return;
        };
        let mut vec = (**entry).clone();
        vec.retain(|(id, _)| *id != app_id);

        if vec.is_empty() {
            drop(entry);
            self.device_subscriptions.remove(&device_id);
            return;
        }

        // Order is preserved, no need to re-sort.
        *entry = Arc::new(vec);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult};

    #[test]
    fn scoped_metadata_revisions_follow_exact_app_membership() -> StdResult<()> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let router = SubscriptionRouter::new(original.clone());
        let mut changes = router.subscribe_scope_changes();
        assert!(!router.permits(7, 3));
        router.update(SubscriptionInfo::new(
            &original,
            7,
            false,
            Some(&[9, 3, 9]),
            0,
        )?)?;
        assert_eq!(changes.try_recv().ok(), Some(ScopeChange::App(7)));
        assert!(router.permits(7, 3));
        assert!(router.permits(7, 9));
        assert!(!router.permits(7, 4));
        assert!(!router.permits(8, 3));
        assert_eq!(
            router
                .get_subscription_info(7)
                .map(|info| info.device_ids().to_vec()),
            Some(vec![3, 9])
        );
        router.remove(7);
        assert_eq!(changes.try_recv().ok(), Some(ScopeChange::App(7)));
        assert!(!router.permits(7, 3));
        router.update(SubscriptionInfo::new(&original, 7, true, None, 0)?)?;
        assert_eq!(changes.try_recv().ok(), Some(ScopeChange::App(7)));
        assert!(router.permits(7, 4));
        router.clear();
        assert_eq!(changes.try_recv().ok(), Some(ScopeChange::All));
        assert!(!router.permits(7, 4));
        router.update(SubscriptionInfo::new(&original, 7, false, None, 0)?)?;
        assert!(!router.has_subscriptions(7));
        router.update(SubscriptionInfo::new(&original, 7, false, Some(&[]), 0)?)?;
        assert!(router.has_subscriptions(7));
        assert!(!router.permits(7, 4));
        Ok(())
    }

    /// Real primary backing stays charged through management aliases after route removal.
    #[test]
    fn persistent_primary_storage_retires_with_its_last_alias() -> StdResult<()> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let router = SubscriptionRouter::new(original.clone());
        let values = [7; 4096];
        let prepared = SubscriptionInfo::new(&original, 7, false, Some(&values), 10)?;
        assert_eq!(prepared.device_ids(), &[7]);
        assert!(original.used_bytes() >= 16 * 1024);
        router.update(prepared)?;
        let first = router
            .get_subscription_info(7)
            .ok_or_else(|| IoError::from(StdErrorKind::NotFound))?;
        let before = original.used_bytes();
        let last = first.clone();
        assert!(Shared::ptr_eq(&first, &last));
        assert_eq!(original.used_bytes(), before);
        router.remove(7);
        drop(first);
        assert!(original.used_bytes() >= 16 * 1024);
        assert_eq!(last.device_ids(), &[7]);
        drop(last);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }

    /// Numeric quota equality cannot authorize a foreign persistent snapshot.
    #[test]
    fn full_and_foreign_original_domains_cannot_replace_live_primary_data() -> StdResult<()> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let foreign = ByteBudget::try_new(64 * 1024 * 1024)?;
        let router = SubscriptionRouter::new(original.clone());
        router.update(SubscriptionInfo::new(&original, 7, false, Some(&[3]), 1)?)?;
        let occupied = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
        assert!(SubscriptionInfo::new(&original, 7, false, Some(&[9]), 2)
            .is_err_and(|error| error.kind() == StdErrorKind::OutOfMemory));
        assert!(router.permits(7, 3));
        assert!(!router.permits(7, 9));
        drop(occupied);
        let snapshot = SubscriptionInfo::new(&foreign, 7, false, Some(&[9]), 2)?;
        assert!(router
            .update(snapshot)
            .is_err_and(|error| error.kind() == StdErrorKind::InvalidInput));
        assert!(router.permits(7, 3));
        router.clear();
        assert_eq!(original.used_bytes(), 24);
        assert_eq!(foreign.used_bytes(), 24);
        Ok(())
    }
}
