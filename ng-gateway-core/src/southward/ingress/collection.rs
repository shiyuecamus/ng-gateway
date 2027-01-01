//! Host ownership of polling attempts and cancellation-safe freshness disposition.

use super::{
    collection_fences::BoundSlots,
    preparation::{BatchInput, NativePreparation, PreparedBatches},
    ChannelSampleIngress, PublicationAuthority, SessionFence,
};
use crate::southward::{
    native_driver::RuntimeDriver,
    state::{slots::ChannelTopologySnapshot, snapshot::DefaultStateVersion, ChannelStateStore},
    SouthwardRuntime,
};
#[cfg(ng_measurement)]
use crate::{
    collector::preparation_observer::Probe,
    dirty_observation::DirtyBatch,
    performance_observer::{self, IngressCounts, IngressStart},
    southward::{snapshot_observation, state::pages::SlotValue},
};
use arc_swap::Guard;
use chrono::Utc;
use ng_gateway_models::{
    collection::SessionCapabilities, commissioning::Protocol, sample::Freshness,
};
#[cfg(ng_measurement)]
use ng_gateway_native::collection_observation;
use ng_gateway_native::{collection::ReceivedCollection, operation::NativeObject};
use ng_gateway_runtime::allocation::Buffer;
use ng_gateway_sdk::{
    admission::ByteLease,
    collection::{
        compiled::PlanLayout,
        plan::{CollectionPlan, CollectionPointSpec},
        CollectionContext, CollectionIdentity, CollectionOutcome, CollectionReceipt,
        PointCollectionResult, PointCollectionStatus,
    },
    error::DriverError,
    ingress::{IngressError, IngressGeneration},
    southward::{types::Status, CollectItem},
};
use std::{
    ptr,
    sync::{Arc, Weak},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// Only Core can bind an admitted SDK plan to an installed, immutable slot directory.
/// Keeping a plan cached does not keep obsolete sample pages or the directory alive.
pub(crate) struct CollectionBinding {
    plan: Arc<CollectionPlan>,
    topology: Weak<ChannelTopologySnapshot>,
    generation: IngressGeneration,
    driver: RuntimeDriver,
    revision: u64,
    pub(crate) capabilities: SessionCapabilities,
    adaptive_read: bool,
    pub(super) slots: BoundSlots,
    _owner: ByteLease,
}

impl CollectionBinding {
    /// The original SDK identity passed to both compilation and execution.
    pub(crate) fn plan(&self) -> &Arc<CollectionPlan> {
        &self.plan
    }

    /// The active installation owns both the loaded driver instance and the
    /// revision. Neither identity follows a replacement at the same channel ID.
    pub(crate) fn matches_installation(
        &self,
        driver: &RuntimeDriver,
        revision: u64,
        generation: IngressGeneration,
        topology: &Arc<ChannelTopologySnapshot>,
    ) -> bool {
        self.generation == generation
            && self.revision == revision
            && self.driver.same_instance(driver)
            && self
                .topology
                .upgrade()
                .is_some_and(|bound| Arc::ptr_eq(&bound, topology))
    }

    /// A completed OPC UA Read may have split a rejected interval. That result
    /// remains usable only under the original mapping and a strictly lower
    /// positive node ceiling. Scheduling and retries still require exact equality.
    fn validate_reply(&self) -> Result<(), IngressError> {
        let current = self
            .driver
            .session_capabilities(self.generation)
            .map_err(|_| IngressError::ObsoleteGeneration)?
            .ok_or(IngressError::ObsoleteGeneration)?;
        let issued = self.capabilities;
        if current == issued
            || (self.adaptive_read
                && current.version > issued.version
                && current.namespace_version == issued.namespace_version
                && current.pdu_bytes == issued.pdu_bytes
                && current.max_in_flight_requests == issued.max_in_flight_requests
                && (1..issued.max_items_per_request).contains(&current.max_items_per_request))
        {
            return Ok(());
        }
        Err(IngressError::ObsoleteGeneration)
    }

    pub(super) fn validate_installation(
        &self,
        runtime: &SouthwardRuntime,
        version: &DefaultStateVersion,
        generation: IngressGeneration,
    ) -> Result<(), IngressError> {
        let channel = runtime
            .index
            .channels
            .get(&version.channel_id)
            .ok_or(IngressError::Inactive)?;
        if !self.matches_installation(
            &channel.driver,
            channel.configuration_revision,
            generation,
            &version.topology,
        ) {
            return Err(IngressError::ObsoleteGeneration);
        }
        Ok(())
    }
}

/// A single session cut taken before planning. An older failure must not
/// retire an observation or an uncommitted claim issued after this cut.
pub(crate) struct CollectionCycle {
    pub(crate) before: Arc<DefaultStateVersion>,
    generation: IngressGeneration,
    watermark: u64,
    revision: u64,
    driver: RuntimeDriver,
}

/// The native visitor runs without the session lock. Keep the exact base
/// used for projection through the same pre-publication fence as Rust polls.
enum PollingResult<'a> {
    Native {
        received: &'a ReceivedCollection,
        batches: PreparedBatches<'static>,
        store: &'a Arc<ChannelStateStore>,
        version: Guard<Arc<DefaultStateVersion>>,
    },
    Rust(&'a CollectionOutcome),
}

impl<'a> PollingResult<'a> {
    fn coverage(&self) -> &'a [PointCollectionResult] {
        match self {
            Self::Native { received, .. } => received.coverage(),
            Self::Rust(outcome) => outcome.coverage(),
        }
    }

    #[cfg(ng_measurement)]
    fn point_key_copy_bytes(&self) -> u64 {
        match self {
            Self::Native { received, .. } => received.point_key_copy_bytes(),
            Self::Rust(_) => 0,
        }
    }
}

/// The collector retains this guard until authoritative host disposition.
pub(crate) struct CollectionAttempt {
    ingress: Arc<ChannelSampleIngress>,
    context: CollectionContext,
    binding: Arc<CollectionBinding>,
    owns_coverage: bool,
}

impl CollectionAttempt {
    /// Borrow the immutable context forwarded through the driver and FFI queue.
    pub(crate) fn context(&self) -> &CollectionContext {
        &self.context
    }

    /// Accept a result while its native output permits are still retained.
    pub(crate) fn finish(
        mut self,
        outcome: CollectionOutcome,
    ) -> Result<CollectionReceipt, IngressError> {
        if !outcome.belongs_to(&self.context) {
            return self.settle(Err(IngressError::ObsoleteCollection));
        }
        let result = self.ingress.finish_collection(
            &self.context,
            &self.binding,
            outcome.identity(),
            PollingResult::Rust(&outcome),
            #[cfg(ng_measurement)]
            IngressStart::observe(),
        );
        self.settle(result)
    }

    /// Accept the independent image's original result while it retains all native permits.
    pub(crate) fn finish_native(
        mut self,
        outcome: &NativeObject,
    ) -> Result<CollectionReceipt, IngressError> {
        #[cfg(ng_measurement)]
        let ingress_started = IngressStart::observe();
        let result = (|| {
            let runtime = self.ingress.runtime()?;
            let store = self.ingress.require_state_store()?;
            let version = {
                let session = self
                    .ingress
                    .session
                    .lock()
                    .map_err(|_| IngressError::Unavailable)?;
                self.ingress
                    .validate_collection(&session, &self.context, &self.binding)?;
                if self.context.remaining().is_err() {
                    return Err(IngressError::CollectionExpired);
                }
                self.binding.validate_installation(
                    &runtime,
                    &store.load(),
                    self.context.identity().generation,
                )?;
                store.repair_loss()?;
                store.load()
            };
            let mut pending = NativePreparation::new(
                &self.ingress,
                &runtime,
                &store,
                &version,
                &self.binding,
                self.context.identity().generation,
            )?;
            let decoded = outcome.receive_collection(
                &self.context,
                &runtime.pending_ingress,
                |ordinal, sample| pending.stage(ordinal, sample),
            )?;
            self.ingress.finish_collection(
                &self.context,
                &self.binding,
                self.context.identity(),
                PollingResult::Native {
                    received: &decoded,
                    batches: pending.batches,
                    store: &store,
                    version,
                },
                #[cfg(ng_measurement)]
                ingress_started,
            )
        })();
        self.settle(result)
    }

    fn settle(
        &mut self,
        result: Result<CollectionReceipt, IngressError>,
    ) -> Result<CollectionReceipt, IngressError> {
        if result.is_err() {
            if let Err(error) = self.ingress.fail_collection(&self.context, &self.binding) {
                if !matches!(
                    error,
                    IngressError::Inactive | IngressError::ObsoleteGeneration
                ) {
                    tracing::error!(%error, "Rejected collection could not record freshness");
                }
            }
        }
        self.owns_coverage = false;
        result
    }
}

impl Drop for CollectionAttempt {
    fn drop(&mut self) {
        self.context.cancellation().cancel();
        if self.owns_coverage {
            if let Err(error) = self.ingress.fail_collection(&self.context, &self.binding) {
                if !matches!(
                    error,
                    IngressError::Inactive | IngressError::ObsoleteGeneration
                ) {
                    tracing::error!(%error, "Collection failure could not be recorded in current state");
                }
            }
        }
    }
}

impl ChannelSampleIngress {
    /// Capture the installation and outstanding attempt boundary in one session.
    pub(crate) fn collection_cycle(
        &self,
        generation: IngressGeneration,
    ) -> Result<CollectionCycle, IngressError> {
        let runtime = self.runtime()?;
        let session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        self.check_session_generation(&session, generation)?;
        let before = self.require_state_store()?.load_full();
        let channel = runtime
            .index
            .channels
            .get(&self.channel_id)
            .ok_or(IngressError::Inactive)?;
        if !ptr::eq(channel.ingress.as_ref(), self) {
            return Err(IngressError::ObsoleteGeneration);
        }
        Ok(CollectionCycle {
            before,
            generation,
            watermark: session.next_collection,
            revision: channel.configuration_revision,
            driver: channel.driver.clone(),
        })
    }

    /// Build coverage once using the channel activation's generational `PointKey`s,
    /// retaining host failure semantics even when no variable metadata can be admitted.
    pub(crate) fn collection_plan(
        &self,
        cycle: &CollectionCycle,
        items: &[CollectItem],
        #[cfg(ng_measurement)] probe: Option<Probe>,
    ) -> Result<Arc<CollectionBinding>, IngressError> {
        let runtime = self.runtime()?;
        let topology = &cycle.before.topology;
        let generation = cycle.generation;
        let build = || {
            let plan = CollectionPlan::from_items_with_resolver(
                items,
                runtime.pending_ingress.sdk().clone(),
                |_device_id, point_id, _kind| {
                    let meta = topology.point_by_id(point_id).ok_or_else(|| {
                        DriverError::ValidationError("unregistered collection point".into())
                    })?;
                    Ok((meta.key, meta.fixed_scope()))
                },
            )
            .map_err(|error| match error {
                DriverError::ResourceExhausted { .. } => IngressError::BudgetExceeded {
                    scope: "collection metadata",
                    limit: runtime.pending_ingress.host().limit(),
                },
                _ => IngressError::InvalidSample {
                    point_id: 0,
                    reason: "invalid collection coverage",
                },
            })?;
            let binding = self.bind_collection(plan)?;
            if binding.generation != generation
                || !binding.topology.ptr_eq(&Arc::downgrade(topology))
            {
                return Err(IngressError::ObsoleteGeneration);
            }
            Ok(binding)
        };
        #[cfg(not(ng_measurement))]
        let result = build();
        #[cfg(ng_measurement)]
        let result = match probe {
            Some(probe) => probe.coverage(build),
            None => build(),
        };
        if matches!(result, Err(IngressError::BudgetExceeded { .. })) {
            // Only the live readable configuration can authorize the failure set.
            // Rejection of one descriptor aborts this entire unstarted channel poll.
            self.fail_collection_plan(cycle)?;
        }
        result
    }

    /// Authenticate the full static projection once, before any attempt can be issued.
    pub(crate) fn bind_collection(
        &self,
        plan: Arc<CollectionPlan>,
    ) -> Result<Arc<CollectionBinding>, IngressError> {
        let runtime = self.runtime()?;
        let budget = runtime.pending_ingress.sdk();
        if !plan.is_admitted_by(budget) {
            return Err(IngressError::Unavailable);
        }
        let session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if !session.active || session.revoked {
            return Err(IngressError::Inactive);
        }
        let generation = IngressGeneration {
            config_epoch: self.config_epoch,
            session_epoch: session.session_epoch.ok_or(IngressError::Inactive)?,
        };
        let store = self.require_state_store()?;
        let version = store.load();
        let capacity = || IngressError::BudgetExceeded {
            scope: "collection metadata",
            limit: budget.limit(),
        };
        let owner = PlanLayout::shared::<CollectionBinding>()
            .reserve(budget)
            .map_err(|_| capacity())?;
        let slots = BoundSlots::compile(
            runtime.pending_ingress.host(),
            plan.points().iter().map(|point| {
                self.validate_collection_point(&runtime, &version.topology, point.into())
            }),
        )?;
        let channel = runtime
            .index
            .channels
            .get(&self.channel_id)
            .ok_or(IngressError::Inactive)?;
        let revision = channel.configuration_revision;
        let driver = channel.driver.clone();
        let adaptive_read = channel.registration.identity().driver_type == Protocol::OpcUa.as_str();
        drop(channel);
        drop(session);
        // Supervised drivers call back into ingress.generation() during this query.
        let capabilities = driver
            .session_capabilities(generation)
            .map_err(|_| IngressError::Unavailable)?
            .ok_or(IngressError::Inactive)?;
        Ok(Arc::new(CollectionBinding {
            plan,
            generation,
            driver,
            revision,
            capabilities,
            adaptive_read,
            slots,
            topology: Arc::downgrade(&version.topology),
            _owner: owner,
        }))
    }

    fn validate_collection_point(
        &self,
        runtime: &SouthwardRuntime,
        topology: &ChannelTopologySnapshot,
        point: CollectionPointSpec<'_>,
    ) -> Result<u32, IngressError> {
        let meta = topology
            .point_by_id(point.point_id)
            .ok_or(IngressError::UnregisteredPoint {
                point_id: point.point_id,
            })?;
        if meta.channel_id != self.channel_id
            || meta.device_id != point.device_id
            || meta.key != point.key
            || meta.point_key.as_ref() != point.point_key
            || meta.point_type != point.kind
            || meta.fixed_scope != point.scope
        {
            return Err(IngressError::InvalidSample {
                point_id: point.point_id,
                reason: "collection coverage differs from configuration",
            });
        }
        if !runtime
            .index
            .devices
            .get(&point.device_id)
            .is_some_and(|device| device.status == Status::Enabled)
        {
            return Err(IngressError::UnregisteredDevice {
                device_id: point.device_id,
            });
        }
        Ok(meta.local_slot)
    }

    /// Preview the next positive collection attempt identifier for preparation tracing.
    #[cfg(any(test, ng_measurement))]
    pub(crate) fn peek_next_attempt(&self) -> Result<u64, IngressError> {
        let session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        session
            .next_collection
            .checked_add(1)
            .ok_or(IngressError::RevisionExhausted)
    }

    /// Pre-admit every cancellation owner outside the session lock. No guard
    /// has disposition responsibility until all groups can be registered.
    pub(crate) fn begin_cycle<'a>(
        self: &Arc<Self>,
        cycle: &CollectionCycle,
        groups: impl ExactSizeIterator<Item = &'a Arc<CollectionBinding>>,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Buffer<(usize, CollectionAttempt)>, IngressError> {
        let runtime = self.runtime()?;
        let budget = runtime.pending_ingress.host();
        let capacity = |_| IngressError::BudgetExceeded {
            scope: "collection attempts",
            limit: budget.limit(),
        };
        let mut attempts = Buffer::try_with_capacity(budget, groups.len()).map_err(capacity)?;
        let mut id = cycle.watermark;
        for (index, binding) in groups.enumerate() {
            if !binding.matches_installation(
                &cycle.driver,
                cycle.revision,
                cycle.generation,
                &cycle.before.topology,
            ) {
                return Err(IngressError::ObsoleteGeneration);
            }
            id = id.checked_add(1).ok_or(IngressError::RevisionExhausted)?;
            let owner = self.prepare_attempt(
                &runtime,
                CollectionIdentity {
                    generation: cycle.generation,
                    attempt: id,
                },
                Arc::clone(binding),
                deadline,
                cancel.clone(),
            )?;
            attempts
                .try_push_with(|| (index, owner))
                .map_err(capacity)?;
        }
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        self.check_session_generation(&session, cycle.generation)?;
        if session.next_collection != cycle.watermark {
            return Err(IngressError::ObsoleteCollection);
        }
        let store = self.require_state_store()?;
        let current = store.load();
        if let Some((_, first)) = attempts.first() {
            first
                .binding
                .validate_installation(&runtime, &current, cycle.generation)?;
        }
        // All groups share a checked topology. The first registration reserves
        // its full slot domain, so no later group needs to grow this table.
        for (_, owner) in attempts.iter() {
            session.collections.register(
                &owner.binding.slots,
                owner.context.identity().attempt,
                || current.topology.point_count(),
            )?;
        }
        session.next_collection = id;
        for (_, owner) in attempts.iter_mut() {
            owner.owns_coverage = true;
        }
        Ok(attempts)
    }

    fn prepare_attempt(
        self: &Arc<Self>,
        runtime: &SouthwardRuntime,
        identity: CollectionIdentity,
        binding: Arc<CollectionBinding>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<CollectionAttempt, IngressError> {
        let context =
            CollectionContext::new(identity, Arc::clone(binding.plan()), deadline, cancel)
                .map_err(|cause| match cause {
                    DriverError::ResourceExhausted { .. } => IngressError::BudgetExceeded {
                        scope: "collection cancellation",
                        limit: runtime.pending_ingress.host().limit(),
                    },
                    _ => IngressError::InvalidSample {
                        point_id: 0,
                        reason: "invalid collection coverage",
                    },
                })?;
        Ok(CollectionAttempt {
            ingress: Arc::clone(self),
            context,
            binding,
            owns_coverage: false,
        })
    }

    /// Register one retry against its exact original binding.
    pub(crate) fn begin_collection(
        self: &Arc<Self>,
        generation: IngressGeneration,
        binding: Arc<CollectionBinding>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<CollectionAttempt, IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        self.check_session_generation(&session, generation)?;
        let store = self.require_state_store()?;
        binding.validate_installation(&runtime, &store.load(), generation)?;
        let attempt = session
            .next_collection
            .checked_add(1)
            .ok_or(IngressError::RevisionExhausted)?;
        let admission = session
            .collections
            .register(&binding.slots, attempt, || {
                store.load().topology.point_count()
            })
            .and_then(|()| {
                self.prepare_attempt(
                    &runtime,
                    CollectionIdentity {
                        generation,
                        attempt,
                    },
                    Arc::clone(&binding),
                    deadline,
                    cancel,
                )
            });
        let mut owner = match admission {
            Ok(owner) => owner,
            Err(cause) => {
                self.publish_failed_coverage(&store, &mut session, binding.slots.iter(), None)?;
                return Err(cause);
            }
        };
        session.next_collection = attempt;
        owner.owns_coverage = true;
        Ok(owner)
    }

    fn validate_collection(
        &self,
        session: &SessionFence,
        context: &CollectionContext,
        binding: &CollectionBinding,
    ) -> Result<(), IngressError> {
        if session.revoked
            || context.identity().generation.config_epoch != self.config_epoch
            || Some(context.identity().generation.session_epoch) != session.session_epoch
        {
            return Err(IngressError::ObsoleteGeneration);
        }
        if !session.active {
            return Err(IngressError::Inactive);
        }
        if binding.slots.iter().any(|slot| {
            !session
                .collections
                .is_current(slot, context.identity().attempt)
        }) {
            return Err(IngressError::ObsoleteCollection);
        }
        Ok(())
    }

    fn finish_collection(
        &self,
        context: &CollectionContext,
        binding: &CollectionBinding,
        identity: CollectionIdentity,
        result: PollingResult<'_>,
        #[cfg(ng_measurement)] ingress_started: Option<IngressStart>,
    ) -> Result<CollectionReceipt, IngressError> {
        let runtime = self.runtime()?;
        let session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        let store = self.require_state_store()?;
        self.validate_collection(&session, context, binding)?;
        binding.validate_installation(&runtime, &store.load(), context.identity().generation)?;
        if context.remaining().is_err() {
            return Err(IngressError::CollectionExpired);
        }
        let coverage = result.coverage();
        #[cfg(ng_measurement)]
        let mut ingress = ingress_started.map(|start| {
            (
                start,
                IngressCounts {
                    point_key_copy_bytes: result.point_key_copy_bytes(),
                    ..IngressCounts::default()
                },
            )
        });
        if identity != context.identity()
            || coverage.len() != context.expected().len()
            || !coverage
                .iter()
                .zip(context.expected())
                .all(|(actual, expected)| {
                    #[cfg(ng_measurement)]
                    if let Some((_, counts)) = &mut ingress {
                        counts.checks += 1;
                    }
                    actual.point_id == expected.point_id
                })
        {
            return Err(IngressError::ObsoleteCollection);
        }
        let (mut batches, version) = match result {
            PollingResult::Rust(outcome) => {
                let batches = PreparedBatches::new(
                    self,
                    &runtime,
                    &store,
                    context.identity().generation,
                    BatchInput::Collection(outcome, binding),
                    None,
                )
                .map_err(|failure| failure.cause)?;
                (batches, store.load())
            }
            PollingResult::Native {
                received,
                mut batches,
                store: original,
                version,
            } => {
                if !Arc::ptr_eq(&store, original) {
                    return Err(IngressError::ObsoleteGeneration);
                }
                if batches.updates.len()
                    != coverage
                        .iter()
                        .filter(|entry| entry.status != PointCollectionStatus::Missing)
                        .count()
                {
                    return Err(IngressError::ObsoleteCollection);
                }
                batches.device_count = received.envelopes();
                (batches, version)
            }
        };
        let mut failed_points = 0;
        let mut observations = 0;
        for (index, coverage) in coverage.iter().enumerate() {
            #[cfg(ng_measurement)]
            if let Some((_, counts)) = &mut ingress {
                counts.dispositions += 1;
            }
            match coverage.status {
                PointCollectionStatus::Observed => observations += 1,
                PointCollectionStatus::Missing => {
                    failed_points += 1;
                    let slot = binding
                        .slots
                        .get(index)
                        .ok_or(IngressError::ObsoleteCollection)?;
                    batches.push_missing(&version, slot)?;
                }
                PointCollectionStatus::Unavailable => {
                    failed_points += 1;
                }
            }
        }
        if context.remaining().is_err() {
            return Err(IngressError::CollectionExpired);
        }
        // Never enter a native callback under the session or state writer lock.
        // A push, replacement or competing collection can run while the driver
        // confirms the completed read. Recheck ownership before using the staging.
        drop(session);
        binding.validate_reply()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        self.validate_collection(&session, context, binding)?;
        if !Arc::ptr_eq(&store, &self.require_state_store()?) {
            return Err(IngressError::ObsoleteGeneration);
        }
        let latest = store.load();
        if latest.version != version.version
            && binding.slots.iter().any(|local| {
                latest
                    .tree
                    .get(local)
                    .is_some_and(|slot| slot.last_channel_version > version.version)
            })
        {
            return Err(IngressError::ObsoleteCollection);
        }
        drop(latest);
        drop(version);
        #[cfg(ng_measurement)]
        let devices = snapshot_observation::publication_devices(|| batches.device_count);
        #[cfg(ng_measurement)]
        let mut dirty = DirtyBatch::offered(self.channel_id, || context.identity());
        let _committed = self.commit_batches(
            &runtime,
            &store,
            batches,
            PublicationAuthority::Poll(context, binding),
            #[cfg(ng_measurement)]
            dirty.as_mut(),
        )?;
        #[cfg(ng_measurement)]
        let ingress_published = ingress.map(|(start, counts)| start.published(counts));
        #[cfg(ng_measurement)]
        let (dirty, native_at) = {
            let mut at = ingress_published.as_ref().map(|sample| sample.published);
            let dirty = dirty.map(|capture| (capture, *at.get_or_insert_with(Instant::now)));
            (dirty, collection_observation::publication_time(at))
        };
        for local in binding.slots.iter() {
            session.collections.invalidate(local);
        }
        self.bus.notify();
        {
            #[cfg(ng_measurement)]
            if let Some(devices) = devices {
                let latest = store.load();
                snapshot_observation::published(context, devices, observations, |_, point| {
                    let view = latest.slot_by_point_id(point)?;
                    match view.slot.value {
                        SlotValue::UInt16(value) => Some(value),
                        _ => None,
                    }
                });
            }
            drop(session);
            #[cfg(ng_measurement)]
            if let Some((dirty, at)) = dirty {
                dirty.committed(
                    observations,
                    failed_points,
                    _committed.receipt.changed_samples,
                    at,
                );
            }
            #[cfg(ng_measurement)]
            if let Some(at) = native_at {
                collection_observation::published(context.identity(), at, observations, || {
                    let Some(first) = context.expected().first() else {
                        return 0;
                    };
                    let latest = store.load();
                    context
                        .expected()
                        .iter()
                        .filter(|point| {
                            let address = point
                                .point_key
                                .strip_prefix("p1-0-")
                                .and_then(|value| value.parse::<u16>().ok());
                            let val = latest
                                .slot_by_point_id(point.point_id)
                                .map(|view| &view.slot.value);
                            point.device_id == first.device_id
                                && matches!(val, Some(SlotValue::UInt16(value)) if Some(*value) == address)
                        })
                        .count()
                });
            }
            #[cfg(ng_measurement)]
            if let Some(published) = ingress_published {
                performance_observer::record(published, observations, failed_points);
            }
        }
        Ok(CollectionReceipt {
            accepted_samples: observations,
            failed_points,
        })
    }

    /// A compile refusal precedes attempt registration. Retire only readable points
    /// which still belong to the captured incarnation and have not since been refreshed.
    pub(crate) fn fail_collection_plan(&self, cycle: &CollectionCycle) -> Result<(), IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        let store = self.require_state_store()?;
        self.check_session_generation(&session, cycle.generation)?;
        let current = store.load();
        {
            let channel = runtime
                .index
                .channels
                .get(&self.channel_id)
                .ok_or(IngressError::Inactive)?;
            if !Arc::ptr_eq(&current.topology, &cycle.before.topology)
                || !ptr::eq(channel.ingress.as_ref(), self)
                || channel.configuration_revision != cycle.revision
                || !cycle.driver.same_instance(&channel.driver)
            {
                return Err(IngressError::ObsoleteGeneration);
            }
        }
        let mut slots = store.freshness_targets();
        for device in &current.topology.devices {
            if !runtime
                .index
                .devices
                .get(&device.device_id)
                .is_some_and(|dev| dev.status == Status::Enabled)
            {
                continue;
            }
            for point in runtime
                .index
                .readable_device_points(device.device_id)
                .iter()
            {
                let Some(local) = current.topology.local_slot_by_id(point.id()) else {
                    continue;
                };
                let slot = current.tree.get(local);
                if session.collections.issued_after(local, cycle.watermark)
                    || slot.is_some_and(|state| state.last_channel_version > cycle.before.version)
                {
                    continue;
                }
                // Even an empty or already stale slot can have a late predecessor.
                session.collections.invalidate(local);
                if slot.is_some_and(|state| state.flags.freshness() != Freshness::Stale) {
                    slots.insert(local)?;
                }
            }
        }
        if store.mark_slots_stale(slots, Utc::now())? != 0 {
            self.bus.notify();
        }
        Ok(())
    }

    fn fail_collection(
        &self,
        context: &CollectionContext,
        binding: &CollectionBinding,
    ) -> Result<(), IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        let store = self.require_state_store()?;
        if session.revoked
            || !session.active
            || context.identity().generation.config_epoch != self.config_epoch
            || Some(context.identity().generation.session_epoch) != session.session_epoch
        {
            return Err(IngressError::ObsoleteGeneration);
        }
        binding.validate_installation(&runtime, &store.load(), context.identity().generation)?;
        self.publish_failed_coverage(
            &store,
            &mut session,
            binding.slots.iter(),
            Some(context.identity().attempt),
        )
    }

    /// Atomically mark still-owned failed points stale via one `ChannelStateStore` commit.
    fn publish_failed_coverage(
        &self,
        store: &ChannelStateStore,
        session: &mut SessionFence,
        slots: impl Iterator<Item = u32> + Clone,
        attempt: Option<u64>,
    ) -> Result<(), IngressError> {
        let current = store.load();
        // Retire every owned fence, even if an exhausted revision prevents
        // the entire group from advancing. No subset may leak into later repair.
        let eligible = |local: u32| {
            current
                .tree
                .get(local)
                .filter(|slot| slot.flags.freshness() != Freshness::Stale)
        };
        let exhausted = slots.clone().any(|local| {
            attempt.is_none_or(|id| session.collections.is_current(local, id))
                && eligible(local).is_some_and(|slot| slot.revisions.semantic == u64::MAX)
        });
        let mut target_slots = store.freshness_targets();
        for local in slots {
            if attempt.is_some_and(|attempt| !session.collections.is_current(local, attempt)) {
                continue;
            }
            if !exhausted && eligible(local).is_some() {
                target_slots.insert(local)?;
            }
            session.collections.invalidate(local);
        }
        if exhausted {
            return Err(IngressError::RevisionExhausted);
        }
        let changed = store.mark_slots_stale(target_slots, Utc::now())?;
        if changed != 0 {
            self.bus.notify();
        }
        Ok(())
    }
}
