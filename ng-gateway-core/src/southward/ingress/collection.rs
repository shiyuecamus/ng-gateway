//! Host ownership of polling attempts and cancellation-safe freshness disposition.

use super::{
    collection_fences::ConfiguredPointIds,
    preparation::{BatchInput, PollingResult, PreparedBatches},
    ChannelSampleIngress, PublicationAuthority, SessionFence,
};
use crate::southward::{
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
use chrono::Utc;
use ng_gateway_models::sample::Freshness;
#[cfg(ng_measurement)]
use ng_gateway_native::collection_observation;
use ng_gateway_native::operation::NativeObject;
use ng_gateway_sdk::{
    collection::{
        plan::{CollectionPlan, CollectionPointSpec},
        CollectionContext, CollectionIdentity, CollectionOutcome, CollectionReceipt,
        PointCollectionStatus,
    },
    error::DriverError,
    ffi::abi,
    ingress::{IngressError, IngressGeneration},
    southward::{types::Status, CollectItem},
};
use std::{sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;

/// The collector retains this guard until authoritative host disposition.
pub(crate) struct CollectionAttempt {
    ingress: Arc<ChannelSampleIngress>,
    context: CollectionContext,
    finished: bool,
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
        let result = self.ingress.finish_collection(
            &self.context,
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
            {
                let session = self
                    .ingress
                    .session
                    .lock()
                    .map_err(|_| IngressError::Unavailable)?;
                self.ingress.validate_collection(&session, &self.context)?;
                if self.context.remaining().is_err() {
                    return Err(IngressError::CollectionExpired);
                }
            }
            let pending = &runtime.pending_ingress;
            let decoded = outcome
                .receive_collection(&self.context, pending)
                .map_err(|code| match code {
                    abi::NG_STATUS_RESOURCE_RETIRED => IngressError::ObsoleteCollection,
                    abi::NG_STATUS_SAMPLE_CAPACITY => IngressError::BudgetExceeded {
                        scope: "native collection receiving",
                        limit: pending.host().limit(),
                    },
                    _ => IngressError::InvalidSample {
                        point_id: 0,
                        reason: "invalid native collection result",
                    },
                })?;
            self.ingress.finish_collection(
                &self.context,
                self.context.identity(),
                PollingResult::Native(&decoded),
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
            if let Err(error) = self.ingress.fail_collection(&self.context) {
                if !matches!(
                    error,
                    IngressError::Inactive | IngressError::ObsoleteGeneration
                ) {
                    tracing::error!(%error, "Rejected collection could not record freshness");
                }
            }
        }
        self.finished = true;
        result
    }
}

impl Drop for CollectionAttempt {
    fn drop(&mut self) {
        self.context.cancellation().cancel();
        if !self.finished {
            if let Err(error) = self.ingress.fail_collection(&self.context) {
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
    /// Build coverage once using the channel activation's generational `PointKey`s,
    /// retaining host failure semantics even when no variable metadata can be admitted.
    pub(crate) fn collection_plan(
        &self,
        items: &[CollectItem],
        #[cfg(ng_measurement)] probe: Option<Probe>,
    ) -> Result<Arc<CollectionPlan>, IngressError> {
        let runtime = self.runtime()?;
        let store = self.require_state_store()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if !session.active || session.revoked {
            return Err(IngressError::Inactive);
        }
        let version = store.load_full();
        for (device, points) in items {
            for point in points.iter() {
                if point.device_id() != device.id() {
                    return Err(IngressError::UnregisteredPoint {
                        point_id: point.id(),
                    });
                }
                let meta = version.topology.point_by_id(point.id()).ok_or(
                    IngressError::UnregisteredPoint {
                        point_id: point.id(),
                    },
                )?;
                self.validate_collection_point(
                    &runtime,
                    &version.topology,
                    CollectionPointSpec {
                        device_id: device.id(),
                        point_id: point.id(),
                        key: meta.key,
                        scope: meta.fixed_scope(),
                        point_key: point.key(),
                        kind: point.r#type(),
                    },
                )?;
            }
        }
        let plan = {
            let topology = &version.topology;
            let build = || {
                CollectionPlan::from_items_with_resolver(
                    items,
                    runtime.pending_ingress.sdk().clone(),
                    |_device_id, point_id, _kind| {
                        let meta = topology.point_by_id(point_id).ok_or_else(|| {
                            DriverError::ValidationError("unregistered collection point".into())
                        })?;
                        Ok((meta.key, meta.fixed_scope()))
                    },
                )
            };
            #[cfg(not(ng_measurement))]
            {
                build()
            }
            #[cfg(ng_measurement)]
            match probe {
                Some(probe) => probe.coverage(build),
                None => build(),
            }
        };
        match plan {
            Ok(plan) => Ok(plan),
            Err(DriverError::ResourceExhausted { .. }) => {
                let mut failed_ids = Vec::new();
                for (_, points) in items {
                    for point in points.iter() {
                        failed_ids.push((point.id(), point.key()));
                    }
                }
                self.publish_failed_coverage(&store, &mut session, &failed_ids, None)?;
                Err(IngressError::BudgetExceeded {
                    scope: "collection metadata",
                    limit: runtime.pending_ingress.host().limit(),
                })
            }
            Err(_) => Err(IngressError::InvalidSample {
                point_id: 0,
                reason: "invalid collection coverage",
            }),
        }
    }

    fn validate_collection_point(
        &self,
        runtime: &SouthwardRuntime,
        topology: &ChannelTopologySnapshot,
        point: CollectionPointSpec<'_>,
    ) -> Result<(), IngressError> {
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
        Ok(())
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

    /// Register coverage before waiting for global, FFI, or native admission.
    pub(crate) fn begin_collection(
        self: &Arc<Self>,
        generation: IngressGeneration,
        expected: Arc<CollectionPlan>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<CollectionAttempt, IngressError> {
        let runtime = self.runtime()?;
        let store = self.require_state_store()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        self.check_session_generation(&session, generation)?;
        if !expected.is_admitted_by(runtime.pending_ingress.sdk()) {
            return Err(IngressError::Unavailable);
        }
        let attempt = session
            .next_collection
            .checked_add(1)
            .ok_or(IngressError::RevisionExhausted)?;
        let version = store.load_full();
        for point in expected.points() {
            self.validate_collection_point(&runtime, &version.topology, point.into())?;
        }
        let admission = session
            .collections
            .register(expected.points(), attempt, || {
                let configured = ConfiguredPointIds::new(&runtime.index, self.channel_id);
                (configured.clone().count(), configured)
            })
            .and_then(|()| {
                CollectionContext::new(
                    CollectionIdentity {
                        generation,
                        attempt,
                    },
                    Arc::clone(&expected),
                    deadline,
                    cancel,
                )
                .map_err(|cause| match cause {
                    DriverError::ResourceExhausted { .. } => IngressError::BudgetExceeded {
                        scope: "collection cancellation",
                        limit: runtime.pending_ingress.host().limit(),
                    },
                    _ => IngressError::InvalidSample {
                        point_id: 0,
                        reason: "invalid collection coverage",
                    },
                })
            });
        let context = match admission {
            Ok(context) => context,
            Err(cause) => {
                let failed: Vec<(i32, &str)> = expected
                    .points()
                    .iter()
                    .map(|p| (p.point_id, p.point_key.as_ref()))
                    .collect();
                self.publish_failed_coverage(&store, &mut session, &failed, None)?;
                return Err(cause);
            }
        };
        session.next_collection = attempt;
        Ok(CollectionAttempt {
            ingress: Arc::clone(self),
            context,
            finished: false,
        })
    }

    fn validate_collection(
        &self,
        session: &SessionFence,
        context: &CollectionContext,
    ) -> Result<(), IngressError> {
        if session.revoked
            || context.identity().generation.config_epoch != self.config_epoch
            || context.identity().generation.session_epoch != session.session_epoch
        {
            return Err(IngressError::ObsoleteGeneration);
        }
        if !session.active {
            return Err(IngressError::Inactive);
        }
        if context.expected().iter().any(|point| {
            !session
                .collections
                .is_current(point.point_id, context.identity().attempt)
        }) {
            return Err(IngressError::ObsoleteCollection);
        }
        Ok(())
    }

    fn finish_collection(
        &self,
        context: &CollectionContext,
        identity: CollectionIdentity,
        result: PollingResult<'_>,
        #[cfg(ng_measurement)] ingress_started: Option<IngressStart>,
    ) -> Result<CollectionReceipt, IngressError> {
        let runtime = self.runtime()?;
        let store = self.require_state_store()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        self.validate_collection(&session, context)?;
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
        let mut batches = PreparedBatches::new(
            self,
            &runtime,
            &store,
            context.identity().generation,
            BatchInput::Collection(result),
            None,
        )?;
        let mut failed_points = 0;
        let mut observations = 0;
        for (coverage, point) in coverage.iter().zip(context.expected()) {
            #[cfg(ng_measurement)]
            if let Some((_, counts)) = &mut ingress {
                counts.dispositions += 1;
            }
            match coverage.status {
                PointCollectionStatus::Observed => observations += 1,
                PointCollectionStatus::Missing => {
                    failed_points += 1;
                    batches.push_missing(&store, point)?;
                }
                PointCollectionStatus::Unavailable => {
                    failed_points += 1;
                }
            }
        }
        if context.remaining().is_err() {
            return Err(IngressError::CollectionExpired);
        }
        #[cfg(ng_measurement)]
        let devices = snapshot_observation::publication_devices(|| batches.device_count);
        #[cfg(ng_measurement)]
        let mut dirty = DirtyBatch::offered(self.channel_id, || context.identity());
        let _committed = self.commit_batches(
            &runtime,
            &store,
            batches,
            PublicationAuthority::Poll(context),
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
        for point in context.expected() {
            session.collections.invalidate(point.point_id);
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
    pub(crate) fn fail_collection_plan(
        &self,
        generation: IngressGeneration,
        before: &DefaultStateVersion,
    ) -> Result<(), IngressError> {
        let runtime = self.runtime()?;
        let store = self.require_state_store()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        self.check_session_generation(&session, generation)?;
        let current = store.load_full();
        if current.activation_generation != before.activation_generation {
            return Err(IngressError::ObsoleteGeneration);
        }
        let mut slots = Vec::new();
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
                if let Some(view) = current.slot_by_point_id(point.id()) {
                    if view.slot.last_channel_version <= before.version
                        && view.slot.flags.freshness() != Freshness::Stale
                    {
                        slots.push(view.meta.local_slot);
                        session.collections.invalidate(point.id());
                    }
                }
            }
        }
        if store.mark_slots_stale(&slots, Utc::now(), |view| {
            view.slot.last_channel_version <= before.version
        })? != 0
        {
            self.bus.notify();
        }
        Ok(())
    }

    fn fail_collection(&self, context: &CollectionContext) -> Result<(), IngressError> {
        let runtime = self.runtime()?;
        let store = self.require_state_store()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if session.revoked
            || !session.active
            || context.identity().generation.config_epoch != self.config_epoch
            || context.identity().generation.session_epoch != session.session_epoch
        {
            return Err(IngressError::ObsoleteGeneration);
        }
        let _ = runtime;
        let failed: Vec<(i32, &str)> = context
            .expected()
            .iter()
            .map(|point| (point.point_id, point.point_key.as_ref()))
            .collect();
        self.publish_failed_coverage(
            &store,
            &mut session,
            &failed,
            Some(context.identity().attempt),
        )
    }

    /// Atomically mark still-owned failed points stale via one `ChannelStateStore` commit.
    fn publish_failed_coverage(
        &self,
        store: &ChannelStateStore,
        session: &mut SessionFence,
        points: &[(i32, &str)],
        attempt: Option<u64>,
    ) -> Result<(), IngressError> {
        let owns = |session: &SessionFence, id: i32| {
            attempt.is_none_or(|attempt| session.collections.is_current(id, attempt))
        };
        let current = store.load_full();
        let mut target_slots = Vec::new();
        let mut exhausted = false;

        for &(point_id, point_key) in points {
            if !owns(session, point_id) {
                continue;
            }
            session.collections.invalidate(point_id);
            let Some(meta) = current.topology.point_by_id(point_id) else {
                continue;
            };
            if meta.point_key.as_ref() != point_key {
                continue;
            }
            if let Some(slot) = current.tree.get(meta.local_slot) {
                if slot.flags.freshness() != Freshness::Stale {
                    if slot.revisions.semantic == u64::MAX {
                        exhausted = true;
                    } else {
                        target_slots.push(meta.local_slot);
                    }
                }
            }
        }
        if exhausted {
            return Err(IngressError::RevisionExhausted);
        }
        let changed = store.mark_slots_stale(&target_slots, Utc::now(), |view| {
            view.slot.flags.freshness() != Freshness::Stale
        })?;
        if changed != 0 {
            self.bus.notify();
        }
        Ok(())
    }
}
