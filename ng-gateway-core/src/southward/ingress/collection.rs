//! Host ownership of polling attempts and cancellation-safe freshness disposition.

use super::{
    collection_fences::ConfiguredPointIds, map_rejection, preparation::PollingResult, BatchInput,
    ChannelSampleIngress, PreparedBatches, SessionFence,
};
#[cfg(feature = "phase01-observation")]
use crate::dirty_observation::DirtyBatch;
use crate::southward::{internal::snapshot_now_ms, SouthwardRuntime};
#[cfg(feature = "phase01-observation")]
use crate::{
    collector::preparation_observer::Probe,
    performance_observer::{IngressCounts, IngressStart},
    southward::snapshot_observation,
};
use chrono::Utc;
use ng_gateway_models::sample::Freshness;
#[cfg(feature = "phase01-observation")]
use ng_gateway_models::value::NGValue;
#[cfg(feature = "phase01-observation")]
use ng_gateway_native::collection_observation;
#[cfg(test)]
use ng_gateway_sdk::collection::CollectionOutcome;
use ng_gateway_sdk::{
    collection::{
        plan::{CollectionPlan, CollectionPointSpec},
        CollectionContext, CollectionIdentity, CollectionReceipt, PointCollectionStatus,
    },
    error::DriverError,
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
    #[cfg(test)]
    pub(crate) fn finish(
        mut self,
        outcome: CollectionOutcome,
    ) -> Result<CollectionReceipt, IngressError> {
        let result = self.ingress.finish_collection(
            &self.context,
            outcome.identity(),
            PollingResult::Rust(&outcome),
            #[cfg(feature = "phase01-observation")]
            IngressStart::now(),
        );
        self.settle(result)
    }

    /// Accept the independent image's original result while it retains all native permits.
    pub(crate) fn finish_native(
        mut self,
        outcome: &ng_gateway_native::operation::NativeObject,
    ) -> Result<CollectionReceipt, IngressError> {
        #[cfg(feature = "phase01-observation")]
        let ingress_started = IngressStart::now();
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
                    ng_gateway_sdk::ffi::abi::NG_STATUS_RESOURCE_RETIRED => {
                        IngressError::ObsoleteCollection
                    }
                    ng_gateway_sdk::ffi::abi::NG_STATUS_SAMPLE_CAPACITY => {
                        IngressError::BudgetExceeded {
                            scope: "native collection receiving",
                            limit: pending.host().limit(),
                        }
                    }
                    _ => IngressError::InvalidSample {
                        point_id: 0,
                        reason: "invalid native collection result",
                    },
                })?;
            self.ingress.finish_collection(
                &self.context,
                self.context.identity(),
                PollingResult::Native(&decoded),
                #[cfg(feature = "phase01-observation")]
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
    /// Build coverage once, before queueing, and retain host failure semantics
    /// even when no variable metadata can be admitted.
    pub(crate) fn collection_plan(
        &self,
        items: &[CollectItem],
        #[cfg(feature = "phase01-observation")] probe: Option<Probe>,
    ) -> Result<Arc<CollectionPlan>, IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if !session.active || session.revoked {
            return Err(IngressError::Inactive);
        }
        for (device, points) in items {
            for point in points.iter() {
                if point.device_id() != device.id() {
                    return Err(IngressError::UnregisteredPoint {
                        point_id: point.id(),
                    });
                }
                self.validate_collection_point(
                    &runtime,
                    CollectionPointSpec {
                        device_id: device.id(),
                        point_id: point.id(),
                        point_key: point.key(),
                        kind: point.r#type(),
                    },
                )?;
            }
        }
        #[cfg(feature = "phase01-observation")]
        let plan = {
            let build = || CollectionPlan::from_items(items, runtime.pending_ingress.sdk().clone());
            match probe {
                Some(probe) => probe.coverage(build),
                None => build(),
            }
        };
        #[cfg(not(feature = "phase01-observation"))]
        let plan = CollectionPlan::from_items(items, runtime.pending_ingress.sdk().clone());
        match plan {
            Ok(plan) => Ok(plan),
            Err(DriverError::ResourceExhausted { .. }) => {
                // No queued owner exists. Invalidate older attempts while the same
                // session lock excludes newer observations, then record failure.
                for (_, points) in items {
                    for point in points.iter() {
                        session.collections.invalidate(point.id());
                        self.stale_collection_point(
                            &runtime,
                            point.device_id(),
                            point.id(),
                            point.key(),
                        )?;
                    }
                }
                self.bus.notify();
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

    /// Validate borrowed or admitted coverage against the current configuration.
    fn validate_collection_point(
        &self,
        runtime: &SouthwardRuntime,
        point: CollectionPointSpec<'_>,
    ) -> Result<(), IngressError> {
        let registered = runtime
            .index
            .point_entries_by_id
            .get(&point.point_id)
            .ok_or(IngressError::UnregisteredPoint {
                point_id: point.point_id,
            })?;
        let meta = &registered.meta;
        if meta.channel_id != self.channel_id
            || meta.device_id != point.device_id
            || meta.point_key.as_ref() != point.point_key
            || meta.point_type != point.kind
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

    /// Register coverage before waiting for global, FFI or native admission.
    pub(crate) fn begin_collection(
        self: &Arc<Self>,
        expected: Arc<CollectionPlan>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<CollectionAttempt, IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if !session.active || session.revoked {
            return Err(IngressError::Inactive);
        }
        if !expected.is_admitted_by(runtime.pending_ingress.sdk()) {
            return Err(IngressError::Unavailable);
        }
        // Even an already expired attempt must retain a host failure owner.
        // Context::remaining prevents dispatch; dropping the owner still marks
        // the expected points stale when planning exhausted the original budget.
        let generation = IngressGeneration {
            config_epoch: self.config_epoch,
            session_epoch: session.session_epoch,
        };
        let attempt = session
            .next_collection
            .checked_add(1)
            .ok_or(IngressError::RevisionExhausted)?;
        for point in expected.points() {
            self.validate_collection_point(&runtime, point.into())?;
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
                // No native owner was issued. Revoke older claims and preserve
                // values while recording failure under the same session lock.
                for point in expected.points() {
                    session.collections.invalidate(point.point_id);
                    self.stale_collection_point(
                        &runtime,
                        point.device_id,
                        point.point_id,
                        &point.point_key,
                    )?;
                }
                self.bus.notify();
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
        #[cfg(feature = "phase01-observation")] ingress_started: IngressStart,
    ) -> Result<CollectionReceipt, IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        self.validate_collection(&session, context)?;
        if context.remaining().is_err() {
            return Err(IngressError::CollectionExpired);
        }
        let coverage = result.coverage();
        #[cfg(feature = "phase01-observation")]
        let mut ingress_counts = IngressCounts {
            point_key_copy_bytes: result.point_key_copy_bytes(),
            ..IngressCounts::default()
        };
        if identity != context.identity()
            || coverage.len() != context.expected().len()
            || !coverage
                .iter()
                .zip(context.expected())
                .all(|(actual, expected)| {
                    #[cfg(feature = "phase01-observation")]
                    {
                        ingress_counts.checks += 1;
                    }
                    actual.point_id == expected.point_id
                })
        {
            return Err(IngressError::ObsoleteCollection);
        }
        let mut batches = PreparedBatches::new(
            self,
            &runtime,
            context.identity().generation,
            BatchInput::Collection(result),
            None,
        )?;
        let mut failed_points = 0;
        let mut observations = 0;
        for (coverage, point) in coverage.iter().zip(context.expected()) {
            #[cfg(feature = "phase01-observation")]
            {
                ingress_counts.dispositions += 1;
            }
            match coverage.status {
                PointCollectionStatus::Observed => observations += 1,
                PointCollectionStatus::Missing => {
                    failed_points += 1;
                    batches.push_missing(self, &runtime, point)?;
                }
                PointCollectionStatus::Unavailable => {
                    failed_points += 1;
                }
            }
        }
        if context.remaining().is_err() {
            return Err(IngressError::CollectionExpired);
        }
        #[cfg(feature = "phase01-observation")]
        let devices = batches.batches.len();
        #[cfg(feature = "phase01-observation")]
        let mut dirty = DirtyBatch::offered(self.channel_id, context.identity());
        let _committed = self.commit_batches(
            &runtime,
            batches,
            None,
            #[cfg(feature = "phase01-observation")]
            dirty.as_mut(),
        )?;
        #[cfg(feature = "phase01-observation")]
        let ingress_published = ingress_started.published(ingress_counts);
        for point in context.expected() {
            session.collections.invalidate(point.point_id);
        }
        self.bus.notify();
        #[cfg(feature = "phase01-observation")]
        {
            snapshot_observation::published(context, devices, observations, |device, point| {
                let snapshot = runtime.device_snapshots.get(&device)?;
                let Some(NGValue::UInt16(value)) = snapshot.entry(point)?.sample.value.as_ref()
                else {
                    return None;
                };
                Some(*value)
            });
            drop(session);
            if let Some(dirty) = dirty {
                dirty.committed(
                    observations,
                    failed_points,
                    _committed.receipt.changed_samples,
                    ingress_published.published,
                );
            }
            collection_observation::published(
                context.identity(),
                ingress_published.published,
                observations,
                || {
                    let Some(first) = context.expected().first() else {
                        return 0;
                    };
                    let Some(snapshot) = runtime.device_snapshots.get(&first.device_id) else {
                        return 0;
                    };
                    context.expected().iter().filter(|point| {
                        let address = point.point_key.strip_prefix("p1-0-")
                            .and_then(|value| value.parse::<u16>().ok());
                        let sample = snapshot.entry(point.point_id)
                            .and_then(|entry| entry.sample.value.as_ref());
                        point.device_id == first.device_id
                            && matches!(sample, Some(NGValue::UInt16(value)) if Some(*value) == address)
                    }).count()
                },
            );
            crate::performance_observer::record(ingress_published, observations, failed_points);
        }
        Ok(CollectionReceipt {
            accepted_samples: observations,
            failed_points,
        })
    }

    fn fail_collection(&self, context: &CollectionContext) -> Result<(), IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if session.revoked
            || !session.active
            || context.identity().generation.config_epoch != self.config_epoch
            || context.identity().generation.session_epoch != session.session_epoch
        {
            return Err(IngressError::ObsoleteGeneration);
        }
        for point in context.expected() {
            if session
                .collections
                .is_current(point.point_id, context.identity().attempt)
            {
                self.stale_collection_point(
                    &runtime,
                    point.device_id,
                    point.point_id,
                    &point.point_key,
                )?;
                session.collections.invalidate(point.point_id);
            }
        }
        self.bus.notify();
        Ok(())
    }

    fn stale_collection_point(
        &self,
        runtime: &SouthwardRuntime,
        device_id: i32,
        point_id: i32,
        point_key: &str,
    ) -> Result<(), IngressError> {
        let Some(mut snapshot) = runtime.device_snapshots.get_mut(&device_id) else {
            return Ok(());
        };
        let snapshot = snapshot.value_mut();
        let Some(current) = snapshot.entry(point_id) else {
            return Ok(());
        };
        if current.sample.point_key.as_ref() != point_key {
            return Ok(());
        }
        let stale = current.sample.with_freshness(Freshness::Stale, Utc::now());
        for entries in [
            &mut snapshot.telemetry,
            &mut snapshot.client_attributes,
            &mut snapshot.shared_attributes,
            &mut snapshot.server_attributes,
        ] {
            if let Some(entry) = entries.get_mut(&point_id) {
                entry
                    .apply(&stale, snapshot_now_ms())
                    .map_err(map_rejection)?;
            }
        }
        snapshot.last_update = Utc::now();
        snapshot.wake_pending = true;
        Ok(())
    }
}
