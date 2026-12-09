//! Capability-fenced, budgeted compiled collection plan cache per channel.
//!
//! Each polling channel compiles its grouping, expected-point coverage, and
//! protocol-specific batching plan once per valid [`CollectionPlanCacheKey`]
//! `(activation_generation, session_generation, capability_version, concurrency_profile_key)`.
//!
//! Steady-state ticks execute the cached [`CompiledChannelPlan`] without
//! reallocating device lists, rebuilding `CollectionPlan`s, or crossing the
//! FFI `southward_prepare_collection` boundary. Whenever the active driver
//! reports `session_capabilities() == None` (handshake or capability discovery
//! incomplete), cached plans are invalidated and reuse is strictly refused.

use crate::{
    collector::preparation_observer::Probe,
    native_operation::ComponentBackend,
    southward::{ingress::ChannelSampleIngress, native_driver::RuntimeDriver, NGSouthwardManager},
};
use ng_gateway_domain::error::{NGError, NGResult};
use ng_gateway_models::collection::CollectionPlanCacheKey;
use ng_gateway_native::operation::{CollectionPrepareCall, NativeCollectionPlan};
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::{
    collection::{compiled::CompiledProtocolPlan, plan::CollectionPlan, CollectionIdentity},
    ingress::IngressGeneration,
    southward::{CollectItem, CollectionGroupKey, RuntimeDevice, RuntimePoint},
};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use tracing::debug;

/// Backend-specific compiled group plan retained across steady-state ticks.
pub(crate) enum CompiledGroupBackend {
    /// Compiled native cdylib collection plan handle (`PreparedCollection`).
    Native(Shared<NativeCollectionPlan>),
    /// Compiled in-process fixture protocol plan handle.
    Fixture(Arc<dyn CompiledProtocolPlan>),
}

/// One compiled scheduled group inside a channel's [`CompiledChannelPlan`].
pub(crate) struct CompiledGroupPlan {
    /// Database device IDs covered by this group (for low-cardinality metric recording).
    pub(crate) device_ids: Box<[i32]>,
    /// Pre-validated immutable expected-point plan shared across every tick.
    pub(crate) expected: Arc<CollectionPlan>,
    /// Compiled protocol-level batching/addressing plan.
    pub(crate) backend: CompiledGroupBackend,
    /// Optional preparation probe captured on compile miss for first-use observation.
    pub(crate) first_use_probe: Mutex<Option<Probe>>,
}

impl CompiledGroupPlan {
    /// Claim the one-shot first-use probe if this compiled plan has not yet executed.
    pub(crate) fn take_first_use_probe(&self) -> Option<Probe> {
        self.first_use_probe.lock().take()
    }
}

/// Immutable compiled collection plan for an entire channel under one cache key.
///
/// Old ticks that already started before a recompile retain their `Arc<Self>`
/// (and therefore all underlying `NativeCollectionPlan` / `CompiledProtocolPlan`
/// leases) until those ticks finish and drop.
pub(crate) struct CompiledChannelPlan {
    /// Exact invalidation key authorizing reuse of this plan.
    pub(crate) cache_key: CollectionPlanCacheKey,
    /// Pre-resolved collector concurrency limit (`profile.get()`).
    pub(crate) max_in_flight: usize,
    /// Compiled scheduled groups in deterministic order.
    pub(crate) groups: Box<[CompiledGroupPlan]>,
    /// Total protocol-reported retained bytes across all groups.
    pub(crate) retained_bytes: usize,
}

/// Per-channel collection plan cache with exact invalidation and compile telemetry.
pub(crate) struct ChannelCollectionPlanner {
    cached: Mutex<Option<Arc<CompiledChannelPlan>>>,
    compile_count: AtomicU64,
    invalidation_count: AtomicU64,
}

impl Default for ChannelCollectionPlanner {
    fn default() -> Self {
        Self::new()
    }
}

impl ChannelCollectionPlanner {
    /// Construct an empty collection planner for one channel instance.
    pub(crate) fn new() -> Self {
        Self {
            cached: Mutex::new(None),
            compile_count: AtomicU64::new(0),
            invalidation_count: AtomicU64::new(0),
        }
    }

    /// Return the total number of full channel plan compilations performed.
    #[cfg(test)]
    pub(crate) fn compile_count(&self) -> u64 {
        self.compile_count.load(Ordering::Acquire)
    }

    /// Return the total number of explicit cache invalidations or key misses.
    #[cfg(test)]
    pub(crate) fn invalidation_count(&self) -> u64 {
        self.invalidation_count.load(Ordering::Acquire)
    }

    /// Drop any cached compiled plan immediately (e.g., when capabilities become `None`).
    pub(crate) fn invalidate(&self) {
        let previous = self.cached.lock().take();
        if previous.is_some() {
            self.invalidation_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Return the cached plan if its `cache_key` matches, or compile and cache a new plan.
    pub(crate) fn get_or_compile(
        &self,
        request: CollectionPlanRequest<'_>,
    ) -> NGResult<Arc<CompiledChannelPlan>> {
        if let Some(existing) = self.cached.lock().as_ref() {
            if existing.cache_key == request.cache_key {
                return Ok(Arc::clone(existing));
            }
        }

        let compiled = compile_channel_plan(request)?;
        debug!(
            channel_id = request.channel_id,
            groups = compiled.groups.len(),
            retained_bytes = compiled.retained_bytes,
            "Compiled capability-fenced channel collection plan"
        );
        let mut slot = self.cached.lock();
        if slot.is_some() {
            self.invalidation_count.fetch_add(1, Ordering::Relaxed);
        }
        self.compile_count.fetch_add(1, Ordering::AcqRel);
        *slot = Some(Arc::clone(&compiled));
        Ok(compiled)
    }
}

/// Borrowed inputs required to look up or compile one channel collection plan.
#[derive(Clone, Copy)]
pub(crate) struct CollectionPlanRequest<'a> {
    /// Owning channel database identifier.
    pub(crate) channel_id: i32,
    /// Exact invalidation key authorizing cache reuse.
    pub(crate) cache_key: CollectionPlanCacheKey,
    /// Pre-resolved collector concurrency limit.
    pub(crate) max_in_flight: usize,
    /// Active ingress generation bound to the channel session.
    pub(crate) generation: IngressGeneration,
    /// Active runtime driver handle.
    pub(crate) driver: &'a RuntimeDriver,
    /// Active channel sample ingress.
    pub(crate) ingress: &'a ChannelSampleIngress,
    /// Southward manager providing live devices and points.
    pub(crate) southward_manager: &'a NGSouthwardManager,
}

struct DeviceEntry {
    device_id: i32,
    runtime_device: Arc<dyn RuntimeDevice>,
    points: Arc<[Arc<dyn RuntimePoint>]>,
}

fn compile_channel_plan(request: CollectionPlanRequest<'_>) -> NGResult<Arc<CompiledChannelPlan>> {
    let CollectionPlanRequest {
        channel_id,
        cache_key,
        max_in_flight,
        generation,
        driver,
        ingress,
        southward_manager,
    } = request;
    let device_ids = southward_manager.get_collectable_device_ids(channel_id);
    let mut entries = Vec::with_capacity(device_ids.len());
    for device_id in device_ids {
        let runtime_device = {
            let dev = southward_manager
                .get_device(device_id)
                .ok_or_else(|| NGError::Error(format!("Device {device_id} not found")))?;
            Arc::clone(&dev.config)
        };
        let points = southward_manager
            .runtime
            .index
            .readable_device_points(device_id);
        if points.is_empty() {
            continue;
        }
        entries.push(DeviceEntry {
            device_id,
            runtime_device,
            points,
        });
    }

    if entries.is_empty() {
        return Ok(Arc::new(CompiledChannelPlan {
            cache_key,
            max_in_flight,
            groups: Box::new([]),
            retained_bytes: 0,
        }));
    }

    let raw_groups = build_grouped_items(driver, entries)?;
    let mut compiled_groups = Vec::with_capacity(raw_groups.len());
    let mut total_retained = 0usize;
    let sdk_budget = southward_manager.runtime.pending_ingress.sdk();

    for items in raw_groups {
        let probe = Probe::offer();
        let expected = ingress
            .collection_plan(&items, probe)
            .map_err(|error| NGError::DriverError(error.to_string()))?;
        let device_ids: Box<[i32]> = items.iter().map(|(dev, _)| dev.id()).collect();

        let (backend, group_bytes) = match driver.backend() {
            ComponentBackend::Native(native) => {
                let next_attempt = ingress
                    .peek_next_attempt()
                    .map_err(|error| NGError::DriverError(error.to_string()))?;
                let compile_identity = CollectionIdentity {
                    generation,
                    attempt: next_attempt,
                };
                let prepare = |callback: &mut CollectionPrepareCall| {
                    native.prepare_collection(
                        &items,
                        Arc::clone(&expected),
                        generation,
                        cache_key,
                        callback,
                    )
                };
                let native_plan = match probe {
                    Some(probe) => probe.native(compile_identity, prepare),
                    None => prepare(&mut CollectionPrepareCall::default()),
                }
                .map_err(|error| NGError::DriverError(error.to_string()))?;
                let bytes = native_plan.retained_bytes();
                (CompiledGroupBackend::Native(native_plan), bytes)
            }
            ComponentBackend::Fixture(fixture) => {
                let protocol_plan = fixture
                    .compile_collection_plan(generation, &items, &expected, cache_key, sdk_budget)
                    .map_err(|error| NGError::DriverError(error.to_string()))?;
                let bytes = protocol_plan.retained_bytes();
                (CompiledGroupBackend::Fixture(protocol_plan), bytes)
            }
        };

        total_retained = total_retained.saturating_add(group_bytes);
        compiled_groups.push(CompiledGroupPlan {
            device_ids,
            expected,
            backend,
            first_use_probe: Mutex::new(probe),
        });
    }

    Ok(Arc::new(CompiledChannelPlan {
        cache_key,
        max_in_flight,
        groups: compiled_groups.into_boxed_slice(),
        retained_bytes: total_retained,
    }))
}

fn build_grouped_items(
    driver: &RuntimeDriver,
    entries: Vec<DeviceEntry>,
) -> NGResult<Vec<Vec<CollectItem>>> {
    let mut keyed: HashMap<CollectionGroupKey, Vec<DeviceEntry>> = HashMap::new();
    let mut singles: Vec<DeviceEntry> = Vec::new();

    for entry in entries {
        match driver
            .collection_group_key(entry.runtime_device.as_ref())
            .map_err(|error| NGError::DriverError(error.to_string()))?
        {
            Some(key) => keyed.entry(key).or_default().push(entry),
            None => singles.push(entry),
        }
    }

    let mut groups = Vec::with_capacity(keyed.len() + singles.len());
    let mut keyed_vec: Vec<(CollectionGroupKey, Vec<DeviceEntry>)> = keyed.into_iter().collect();
    keyed_vec.sort_by_key(|(_, entries)| entries.iter().map(|e| e.device_id).min().unwrap_or(0));

    for (_, mut vec) in keyed_vec {
        vec.sort_by_key(|entry| entry.device_id);
        let items: Vec<CollectItem> = vec
            .into_iter()
            .map(|entry| (entry.runtime_device, entry.points))
            .collect();
        if !items.is_empty() {
            groups.push(items);
        }
    }
    singles.sort_by_key(|entry| entry.device_id);
    for entry in singles {
        groups.push(vec![(entry.runtime_device, entry.points)]);
    }
    Ok(groups)
}
