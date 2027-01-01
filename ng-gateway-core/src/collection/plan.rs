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

#[cfg(ng_measurement)]
use crate::collector::preparation_observer::Probe;
use crate::{
    native_operation::ComponentBackend,
    southward::{
        ingress::{
            collection::{CollectionBinding, CollectionCycle},
            ChannelSampleIngress,
        },
        native_driver::RuntimeDriver,
        NGSouthwardManager,
    },
};
use ng_gateway_domain::error::{NGError, NGResult};
use ng_gateway_models::collection::CollectionPlanCacheKey;
use ng_gateway_native::operation::collection_plan::NativeCollectionPlan;
use ng_gateway_runtime::allocation::Shared;
#[cfg(ng_measurement)]
use ng_gateway_sdk::collection::CollectionIdentity;
use ng_gateway_sdk::{
    admission::ByteLease,
    allocation::Buffer,
    collection::compiled::{CompiledProtocolPlan, PlanLayout},
    ingress::IngressGeneration,
    southward::{types::Status, CollectItem},
};
use parking_lot::Mutex;
use std::{
    ops::Range,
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
    pub(crate) device_ids: Buffer<i32>,
    /// Pre-validated immutable expected-point plan shared across every tick.
    pub(crate) expected: Arc<CollectionBinding>,
    /// Compiled protocol-level batching/addressing plan.
    pub(crate) backend: CompiledGroupBackend,
    /// Optional preparation probe captured on compile miss for first-use observation.
    #[cfg(ng_measurement)]
    pub(crate) first_use_probe: Mutex<Option<Probe>>,
}

#[cfg(ng_measurement)]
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
    /// Installation revision, independent of the session and protocol capability axes.
    revision: u64,
    /// Pre-resolved collector concurrency limit (`profile.get()`).
    pub(crate) max_in_flight: usize,
    /// Compiled scheduled groups in deterministic order.
    pub(crate) groups: Buffer<CompiledGroupPlan>,
    /// Host-visible native handle storage or the fixture's reported protocol bytes.
    pub(crate) backend_bytes: usize,
    /// The shared plan header remains admitted until its last cached or in-flight owner drops.
    _lease: ByteLease,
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
        cycle: &CollectionCycle,
    ) -> NGResult<Arc<CompiledChannelPlan>> {
        let mut slot = self.cached.lock();
        let state = &cycle.before;
        let revision = {
            let channel = request
                .southward_manager
                .get_channel(request.channel_id)
                .ok_or(NGError::ServiceUnavailable)?;
            if !Arc::ptr_eq(request.ingress, &channel.ingress)
                || !request.driver.same_instance(&channel.driver)
                || request.cache_key.activation_generation != state.activation_generation
                || request.cache_key.session_generation.get()
                    != request.generation.session_epoch.get()
                || usize::from(request.cache_key.concurrency_profile) != request.max_in_flight
                || request.max_in_flight == 0
            {
                return Err(NGError::ServiceUnavailable);
            }
            channel.configuration_revision
        };
        if let Some(existing) = slot.as_ref() {
            if existing.cache_key == request.cache_key
                && existing.revision == revision
                && existing.groups.first().is_none_or(|group| {
                    group.expected.matches_installation(
                        request.driver,
                        revision,
                        request.generation,
                        &state.topology,
                    )
                })
            {
                return Ok(Arc::clone(existing));
            }
            // Only actual executions retain credit after their key is invalidated.
            slot.take();
            self.invalidation_count.fetch_add(1, Ordering::Relaxed);
        }

        let compiled = compile_channel_plan(request, cycle, revision)?;
        debug!(
            channel_id = request.channel_id,
            groups = compiled.groups.len(),
            backend_bytes = compiled.backend_bytes,
            "Compiled capability-fenced channel collection plan"
        );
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
    pub(crate) ingress: &'a Arc<ChannelSampleIngress>,
    /// Southward manager providing live devices and points.
    pub(crate) southward_manager: &'a NGSouthwardManager,
}

struct DeviceEntry {
    group: Option<[u8; 16]>,
    id: i32,
    item: CollectItem,
}

fn compile_channel_plan(
    request: CollectionPlanRequest<'_>,
    cycle: &CollectionCycle,
    revision: u64,
) -> NGResult<Arc<CompiledChannelPlan>> {
    let CollectionPlanRequest {
        channel_id: _,
        cache_key,
        max_in_flight,
        generation,
        driver,
        ingress,
        southward_manager,
    } = request;
    let state = &cycle.before;
    let sdk_budget = southward_manager.runtime.pending_ingress.sdk();
    let owner = PlanLayout::shared::<CompiledChannelPlan>()
        .reserve(sdk_budget)
        .map_err(|error| NGError::DriverError(error.to_string()))?;
    let mut entries = Buffer::try_with_capacity(sdk_budget, state.topology.devices.len())?;
    for device in &state.topology.devices {
        let id = device.device_id;
        let model = {
            let dev = southward_manager.get_device(id).ok_or_else(|| {
                NGError::InvalidStateError(format!("Collection device {id} is no longer installed"))
            })?;
            if dev.status != Status::Enabled {
                continue;
            }
            Arc::clone(&dev.config)
        };
        let points = southward_manager.runtime.index.readable_device_points(id);
        if !points.is_empty() {
            let group = driver
                .collection_group_key(model.as_ref())
                .map_err(|error| NGError::DriverError(error.to_string()))?
                .map(|key| key.0);
            entries.try_push_with(|| DeviceEntry {
                group,
                id,
                item: (model, points),
            })?;
        }
    }
    entries.sort_unstable_by_key(|entry| (entry.group, entry.id));
    let same_group = |a: &DeviceEntry, b: &DeviceEntry| a.group.is_some() && a.group == b.group;
    let mut ranges = Buffer::try_with_capacity(sdk_budget, entries.chunk_by(same_group).count())?;
    let mut offset = 0;
    for group in entries.chunk_by(same_group) {
        let end = offset + group.len();
        ranges.try_push_with(|| offset..end)?;
        offset = end;
    }
    // Preserve protocol-group priority and each group's minimum configured device ID.
    ranges.sort_unstable_by_key(|r: &Range<usize>| {
        (entries[r.start].group.is_none(), entries[r.start].id)
    });
    let mut items = Buffer::try_with_capacity(sdk_budget, entries.len())?;
    for entry in entries {
        items.try_push_with(|| entry.item)?;
    }
    let mut compiled_groups = Buffer::try_with_capacity(sdk_budget, ranges.len())?;
    let mut backend_bytes = 0usize;
    for range in ranges {
        let group = &items[range];
        #[cfg(ng_measurement)]
        let probe = Probe::offer();
        let expected = ingress
            .collection_plan(
                cycle,
                group,
                #[cfg(ng_measurement)]
                probe,
            )
            .map_err(|error| NGError::DriverError(error.to_string()))?;
        if expected.capabilities != cache_key.capabilities
            || !expected.matches_installation(driver, revision, generation, &state.topology)
        {
            return Err(NGError::ServiceUnavailable);
        }
        let mut device_ids = Buffer::try_with_capacity(sdk_budget, group.len())?;
        for (dev, _) in group {
            device_ids.try_push_with(|| dev.id())?;
        }

        let (backend, group_bytes) = match driver.backend() {
            ComponentBackend::Native(native) => {
                #[cfg(ng_measurement)]
                let next_attempt = ingress
                    .peek_next_attempt()
                    .map_err(|error| NGError::DriverError(error.to_string()))?;
                #[cfg(ng_measurement)]
                let compile_identity = CollectionIdentity {
                    generation,
                    attempt: next_attempt,
                };
                let prepare = || {
                    native.prepare_collection(
                        group,
                        Arc::clone(expected.plan()),
                        generation,
                        cache_key,
                    )
                };
                #[cfg(ng_measurement)]
                let native_plan = match probe {
                    Some(probe) => probe.native(compile_identity, prepare),
                    None => prepare(),
                };
                #[cfg(not(ng_measurement))]
                let native_plan = prepare();
                let native_plan =
                    native_plan.map_err(|error| NGError::DriverError(error.to_string()))?;
                let bytes = native_plan.retained_bytes();
                (CompiledGroupBackend::Native(native_plan), bytes)
            }
            ComponentBackend::Fixture(fixture) => {
                let protocol_plan = fixture
                    .compile_collection_plan(
                        generation,
                        group,
                        expected.plan(),
                        cache_key,
                        sdk_budget,
                    )
                    .map_err(|error| NGError::DriverError(error.to_string()))?;
                let bytes = protocol_plan.retained_bytes();
                (CompiledGroupBackend::Fixture(protocol_plan), bytes)
            }
        };

        backend_bytes = backend_bytes.saturating_add(group_bytes);
        compiled_groups.try_push_with(|| CompiledGroupPlan {
            device_ids,
            expected,
            backend,
            #[cfg(ng_measurement)]
            first_use_probe: Mutex::new(probe),
        })?;
    }

    Ok(Arc::new(CompiledChannelPlan {
        cache_key,
        revision,
        max_in_flight,
        groups: compiled_groups,
        backend_bytes,
        _lease: owner,
    }))
}
