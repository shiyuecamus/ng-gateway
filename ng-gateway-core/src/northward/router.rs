//! Compiled, immutable device-to-app routing table published atomically via `ArcSwap`.
//!
//! All device-to-sink target slices (`all-devices` + specific device subscriptions)
//! are pre-merged, deduplicated, and sorted by `(priority DESC, app_id ASC)` during
//! configuration activation/mutation. Hot-path fan-out borrows a contiguous
//! `&[CompiledRouteTarget]` slice with zero per-message allocations, zero map merges,
//! and zero torn update windows.

use arc_swap::{ArcSwap, Guard};
use broadcast::{Receiver, Sender};
use ng_gateway_models::generation::RouteGeneration;
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, PreparedShared, Shared},
};
use ng_gateway_sdk::northward::runtime_api::ScopeChange;
use parking_lot::{Mutex, RwLock};
use std::{
    cmp::Ordering,
    collections::HashMap,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    sync::Arc,
};
use tokio::sync::broadcast;
use tracing::{debug, info};

/// One pre-compiled destination entry in a device's sorted target slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompiledRouteTarget {
    /// Subscribed northward application identifier.
    pub app_id: i32,
    /// Routing priority (higher processed first).
    pub priority: i16,
    /// Authoritative route generation authorizing this application's current scope.
    pub route_generation: RouteGeneration,
}

/// Authoritative per-application subscription entry retained inside [`CompiledRouteTable`].
#[derive(Clone, Debug)]
pub struct CompiledAppRoute {
    /// Admitted primary subscription storage.
    pub subscription: Shared<SubscriptionInfo>,
    /// Authoritative route generation for this application.
    pub route_generation: RouteGeneration,
}

fn cmp_target(a: &CompiledRouteTarget, b: &CompiledRouteTarget) -> Ordering {
    b.priority
        .cmp(&a.priority)
        .then_with(|| a.app_id.cmp(&b.app_id))
}

/// Subscription information for an app.
#[derive(Debug)]
pub struct SubscriptionInfo {
    /// App ID.
    pub app_id: i32,
    /// Subscribe to all devices?
    pub all_devices: bool,
    /// Specific device IDs (if not `all_devices`).
    device_ids: Buffer<i32>,
    /// Logical unique view; the complete physical array remains admitted.
    device_count: usize,
    /// Priority for routing (higher = processed first).
    pub priority: i16,
    /// `None` and an explicitly empty list preserve different route states.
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

    pub(super) fn permits(&self, device: i32) -> bool {
        self.all_devices || self.device_ids().binary_search(&device).is_ok()
    }

    /// Borrow normalized IDs while the exact original storage owner remains live.
    pub fn device_ids(&self) -> &[i32] {
        &self.device_ids[..self.device_count]
    }
}

/// Immutable whole-gateway compiled routing snapshot published atomically via `ArcSwap`.
#[derive(Debug)]
pub struct CompiledRouteTable {
    /// Strictly monotonic global compiled route generation.
    pub route_generation: RouteGeneration,
    /// Floor generation established by the latest full router clear.
    pub clear_generation: RouteGeneration,
    /// Pre-sorted slice of apps subscribed to all devices.
    all_devices_targets: Box<[CompiledRouteTarget]>,
    /// Pre-merged `(specific + all_devices)` deduplicated sorted target slices per device ID.
    device_targets: HashMap<i32, Box<[CompiledRouteTarget]>>,
    /// Per-app authoritative compiled scope and route generation.
    by_app: HashMap<i32, CompiledAppRoute>,
    /// Per-app latest route generation preserved across removals until a full clear.
    app_generations: HashMap<i32, RouteGeneration>,
}

impl CompiledRouteTable {
    /// Build an empty initial routing table at `RouteGeneration::initial()`.
    fn empty() -> Self {
        let initial = RouteGeneration::initial();
        Self {
            route_generation: initial,
            clear_generation: initial,
            all_devices_targets: Box::new([]),
            device_targets: HashMap::new(),
            by_app: HashMap::new(),
            app_generations: HashMap::new(),
        }
    }

    /// Compile a complete immutable routing table from active app subscriptions.
    fn compile(
        route_generation: RouteGeneration,
        clear_generation: RouteGeneration,
        by_app: HashMap<i32, CompiledAppRoute>,
        app_generations: HashMap<i32, RouteGeneration>,
    ) -> Self {
        let mut all_targets: Vec<CompiledRouteTarget> = Vec::new();
        let mut specific_by_device: HashMap<i32, Vec<CompiledRouteTarget>> = HashMap::new();

        for route in by_app.values() {
            let sub = &route.subscription;
            let target = CompiledRouteTarget {
                app_id: sub.app_id,
                priority: sub.priority,
                route_generation: route.route_generation,
            };
            if sub.all_devices {
                all_targets.push(target);
            } else if sub.specific {
                for &device_id in sub.device_ids() {
                    specific_by_device
                        .entry(device_id)
                        .or_default()
                        .push(target);
                }
            }
        }
        all_targets.sort_unstable_by(cmp_target);

        let mut device_targets = HashMap::with_capacity(specific_by_device.len());
        for (device_id, mut targets) in specific_by_device {
            if !all_targets.is_empty() {
                targets.reserve(all_targets.len());
                for &global in &all_targets {
                    if !targets
                        .iter()
                        .any(|existing| existing.app_id == global.app_id)
                    {
                        targets.push(global);
                    }
                }
            }
            targets.sort_unstable_by(cmp_target);
            device_targets.insert(device_id, targets.into_boxed_slice());
        }

        Self {
            route_generation,
            clear_generation,
            all_devices_targets: all_targets.into_boxed_slice(),
            device_targets,
            by_app,
            app_generations,
        }
    }

    /// Borrow the pre-merged, priority-sorted target slice for `device_id` without allocating.
    pub fn targets_for_device(&self, device_id: i32) -> &[CompiledRouteTarget] {
        self.device_targets
            .get(&device_id)
            .map(Box::as_ref)
            .unwrap_or(self.all_devices_targets.as_ref())
    }

    /// Return the authoritative route generation currently authorizing `app_id`.
    pub fn app_route_generation(&self, app_id: i32) -> RouteGeneration {
        self.app_generations
            .get(&app_id)
            .copied()
            .map(|gen| gen.max(self.clear_generation))
            .unwrap_or(self.clear_generation)
    }

    /// Check in O(1) whether `app_id` currently permits access to `device_id`.
    pub fn permits(&self, app_id: i32, device_id: i32) -> bool {
        self.by_app
            .get(&app_id)
            .is_some_and(|route| route.subscription.permits(device_id))
    }

    /// Retrieve the admitted subscription storage for `app_id`, if present.
    pub fn get_subscription_info(&self, app_id: i32) -> Option<Shared<SubscriptionInfo>> {
        self.by_app
            .get(&app_id)
            .map(|route| route.subscription.clone())
    }
}

struct RouterWriteState {
    route_generation: RouteGeneration,
    clear_generation: RouteGeneration,
    by_app: HashMap<i32, CompiledAppRoute>,
    app_generations: HashMap<i32, RouteGeneration>,
}

impl RouterWriteState {
    fn new() -> Self {
        let initial = RouteGeneration::initial();
        Self {
            route_generation: initial,
            clear_generation: initial,
            by_app: HashMap::new(),
            app_generations: HashMap::new(),
        }
    }

    fn advance_generation(&mut self) -> StdResult<RouteGeneration> {
        let next = self
            .route_generation
            .checked_next()
            .ok_or(StdErrorKind::Other)?;
        self.route_generation = next;
        Ok(next)
    }

    fn compile_snapshot(&self) -> Arc<CompiledRouteTable> {
        Arc::new(CompiledRouteTable::compile(
            self.route_generation,
            self.clear_generation,
            self.by_app.clone(),
            self.app_generations.clone(),
        ))
    }
}

/// Subscription router publishing atomic immutable [`CompiledRouteTable`] snapshots.
#[derive(Clone)]
pub struct SubscriptionRouter {
    /// Existing process memory domain governing admitted primary subscription storage.
    original: ByteBudget,
    /// Lock-free compiled route table read on every hot-path fan-out and permission check.
    compiled: Arc<ArcSwap<CompiledRouteTable>>,
    publication: Arc<RwLock<()>>,
    /// Serializes control-plane route mutations so publications never tear.
    write_state: Arc<Mutex<RouterWriteState>>,
    /// Bounded control-plane hint; lagged plugins rescan their scoped metadata.
    scope_changes: Sender<ScopeChange>,
}

impl SubscriptionRouter {
    /// Create a new empty compiled subscription router.
    pub fn new(original: ByteBudget) -> Self {
        let (scope_changes, _) = broadcast::channel(256);
        Self {
            original,
            publication: Arc::default(),
            compiled: Arc::new(ArcSwap::from_pointee(CompiledRouteTable::empty())),
            write_state: Arc::new(Mutex::new(RouterWriteState::new())),
            scope_changes,
        }
    }

    /// Fence synchronous admission to a destination selected from a previous route read.
    pub(super) fn try_admit<T>(
        &self,
        app_id: i32,
        device_id: i32,
        generation: RouteGeneration,
        action: impl FnOnce() -> T,
    ) -> Option<T> {
        let _publication = self.publication.try_read()?;
        let table = self.compiled.load();
        (table.app_route_generation(app_id) == generation && table.permits(app_id, device_id))
            .then(action)
    }

    /// Pin the currently published compiled route table without locking or allocating.
    pub fn load_table(&self) -> Guard<Arc<CompiledRouteTable>> {
        self.compiled.load()
    }

    /// Return the current global monotonic route generation.
    pub fn route_generation(&self) -> RouteGeneration {
        self.compiled.load().route_generation
    }

    /// Return the authoritative route generation currently authorizing `app_id`.
    pub fn app_route_generation(&self, app_id: i32) -> RouteGeneration {
        self.compiled.load().app_route_generation(app_id)
    }

    /// Exact application/device scope without merging every application's route.
    pub fn permits(&self, app_id: i32, device_id: i32) -> bool {
        self.compiled.load().permits(app_id, device_id)
    }

    /// Subscribe before reading the initial scope; a lagged consumer rescans.
    pub fn subscribe_scope_changes(&self) -> Receiver<ScopeChange> {
        self.scope_changes.subscribe()
    }

    /// Resolve which apps should receive data from a device (priority desc, app_id asc).
    pub fn resolve(&self, device_id: i32) -> Vec<i32> {
        let table = self.compiled.load();
        table
            .targets_for_device(device_id)
            .iter()
            .map(|target| target.app_id)
            .collect()
    }

    /// Atomically update or remove an application's compiled subscription and advance its route generation.
    pub fn update(&self, sub: Shared<SubscriptionInfo>) -> StdResult<()> {
        if !sub.original.is_same_domain(&self.original) {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let app_id = sub.app_id;
        let all_devices = sub.all_devices;
        let priority = sub.priority;
        {
            let mut state = self.write_state.lock();
            let next_generation = state.advance_generation()?;
            if sub.all_devices || sub.specific {
                state.by_app.insert(
                    app_id,
                    CompiledAppRoute {
                        subscription: sub,
                        route_generation: next_generation,
                    },
                );
            } else {
                state.by_app.remove(&app_id);
            }
            state.app_generations.insert(app_id, next_generation);
            let next_table = state.compile_snapshot();
            let _publish = self.publication.write();
            self.compiled.store(next_table);
        }
        if all_devices {
            info!("App {app_id} subscribed to ALL devices (priority {priority})");
        }
        let _ = self.scope_changes.send(ScopeChange::App(app_id));
        Ok(())
    }

    /// Atomically remove all subscriptions for `app_id` and advance its route generation.
    pub fn remove(&self, app_id: i32) {
        let removed = {
            let mut state = self.write_state.lock();
            let Some(previous) = state.by_app.remove(&app_id) else {
                debug!("App {app_id} has no subscriptions to remove");
                return;
            };
            if let Ok(next_generation) = state.advance_generation() {
                state.app_generations.insert(app_id, next_generation);
            }
            let next_table = state.compile_snapshot();
            let _publish = self.publication.write();
            self.compiled.store(next_table);
            previous
        };
        if removed.subscription.all_devices {
            info!("Removed app {app_id} from all-devices subscriptions");
        } else {
            debug!(
                "Removed app {app_id} from {} device subscriptions",
                removed.subscription.device_ids().len()
            );
        }
        let _ = self.scope_changes.send(ScopeChange::App(app_id));
    }

    /// Check if an app currently has an active subscription entry.
    pub fn has_subscriptions(&self, app_id: i32) -> bool {
        self.compiled.load().by_app.contains_key(&app_id)
    }

    /// Get subscription info for an app.
    pub fn get_subscription_info(&self, app_id: i32) -> Option<Shared<SubscriptionInfo>> {
        self.compiled.load().get_subscription_info(app_id)
    }

    /// Get total number of apps with subscriptions.
    pub fn total_apps(&self) -> usize {
        self.compiled.load().by_app.len()
    }

    /// Get total number of explicitly indexed device routes.
    pub fn total_devices(&self) -> usize {
        self.compiled.load().device_targets.len()
    }

    /// Atomically clear all subscriptions and advance the global route generation floor.
    pub fn clear(&self) {
        {
            let mut state = self.write_state.lock();
            state.by_app.clear();
            if let Ok(next_generation) = state.advance_generation() {
                state.clear_generation = next_generation;
                state.app_generations.clear();
            }
            let next_table = state.compile_snapshot();
            let _publish = self.publication.write();
            self.compiled.store(next_table);
        }
        let _ = self.scope_changes.send(ScopeChange::All);
        info!("Cleared all subscriptions");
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

    #[test]
    fn route_generations_advance_monotonically_across_update_remove_and_clear() -> StdResult<()> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let router = SubscriptionRouter::new(original.clone());
        let g0 = router.route_generation();
        assert_eq!(g0, RouteGeneration::initial());
        assert_eq!(router.app_route_generation(7), g0);

        router.update(SubscriptionInfo::new(
            &original,
            7,
            false,
            Some(&[1, 2]),
            0,
        )?)?;
        let g1 = router.route_generation();
        assert!(g1 > g0);
        assert_eq!(router.app_route_generation(7), g1);
        assert_eq!(router.app_route_generation(8), g0);

        router.update(SubscriptionInfo::new(&original, 8, true, None, 0)?)?;
        let g2 = router.route_generation();
        assert!(g2 > g1);
        assert_eq!(router.app_route_generation(7), g1);
        assert_eq!(router.app_route_generation(8), g2);

        router.remove(7);
        let g3 = router.route_generation();
        assert!(g3 > g2);
        assert_eq!(router.app_route_generation(7), g3);
        assert_eq!(router.app_route_generation(8), g2);

        router.clear();
        let g4 = router.route_generation();
        assert!(g4 > g3);
        assert_eq!(router.app_route_generation(7), g4);
        assert_eq!(router.app_route_generation(8), g4);
        Ok(())
    }

    #[test]
    fn captured_route_cannot_admit_after_withdrawal_or_replacement() -> StdResult<()> {
        let budget = ByteBudget::try_new(128 * 1024)?;
        let router = SubscriptionRouter::new(budget.clone());
        router.update(SubscriptionInfo::new(&budget, 1, false, Some(&[7, 8]), 0)?)?;
        let old_table = router.load_table();
        let old = old_table.targets_for_device(7)[0];
        router.update(SubscriptionInfo::new(&budget, 1, false, Some(&[8]), 0)?)?;
        assert!(router
            .try_admit(1, 7, old.route_generation, || ())
            .is_none());
        assert!(router
            .try_admit(1, 8, old.route_generation, || ())
            .is_none());
        assert!(router
            .try_admit(1, 8, router.app_route_generation(1), || ())
            .is_some());
        Ok(())
    }

    #[test]
    fn compiled_table_pre_merges_priorities_and_exposes_borrowed_target_slices() -> StdResult<()> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let router = SubscriptionRouter::new(original.clone());
        router.update(SubscriptionInfo::new(&original, 10, true, None, 5)?)?;
        router.update(SubscriptionInfo::new(&original, 20, false, Some(&[1]), 10)?)?;
        router.update(SubscriptionInfo::new(&original, 5, false, Some(&[1]), 5)?)?;

        let table = router.load_table();
        let dev1: Vec<i32> = table
            .targets_for_device(1)
            .iter()
            .map(|target| target.app_id)
            .collect();
        // Priority DESC (20: 10), then priority 5 tie-broken by app_id ASC (5 before 10).
        assert_eq!(dev1, vec![20, 5, 10]);

        let dev2: Vec<i32> = table
            .targets_for_device(2)
            .iter()
            .map(|target| target.app_id)
            .collect();
        assert_eq!(dev2, vec![10]);
        Ok(())
    }
}
