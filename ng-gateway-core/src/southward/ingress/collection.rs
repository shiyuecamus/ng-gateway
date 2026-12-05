//! Host ownership of polling attempts and cancellation-safe freshness disposition.

use super::{
    collection_fences::ConfiguredPointIds, preparation::PollingResult, BatchInput,
    ChannelSampleIngress, PreparedBatches, PublicationAuthority, SessionFence,
};
use crate::{
    collector::preparation_observer::Probe,
    dirty_observation::DirtyBatch,
    performance_observer::{self, IngressCounts, IngressStart},
    southward::{snapshot_observation, SouthwardRuntime},
};
use chrono::Utc;
use ng_gateway_models::{
    sample::{Freshness, SampleUpdateKind},
    value::NGValue,
};
use ng_gateway_native::{collection_observation, operation::NativeObject};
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
            IngressStart::observe(),
        );
        self.settle(result)
    }

    /// Accept the independent image's original result while it retains all native permits.
    pub(crate) fn finish_native(
        mut self,
        outcome: &NativeObject,
    ) -> Result<CollectionReceipt, IngressError> {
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
        probe: Option<Probe>,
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
        let plan = {
            let build = || CollectionPlan::from_items(items, runtime.pending_ingress.sdk().clone());
            match probe {
                Some(probe) => probe.coverage(build),
                None => build(),
            }
        };
        match plan {
            Ok(plan) => Ok(plan),
            Err(DriverError::ResourceExhausted { .. }) => {
                self.publish_failed_coverage(
                    &runtime,
                    &mut session,
                    items.iter().flat_map(|(_, points)| {
                        points.iter().map(|point| CollectionPointSpec {
                            device_id: point.device_id(),
                            point_id: point.id(),
                            point_key: point.key(),
                            kind: point.r#type(),
                        })
                    }),
                    None,
                )?;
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
                self.publish_failed_coverage(
                    &runtime,
                    &mut session,
                    expected.points().iter().map(CollectionPointSpec::from),
                    None,
                )?;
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
        ingress_started: Option<IngressStart>,
    ) -> Result<CollectionReceipt, IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        self.validate_collection(&session, context)?;
        if context.remaining().is_err() {
            return Err(IngressError::CollectionExpired);
        }
        let coverage = result.coverage();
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
            context.identity().generation,
            BatchInput::Collection(result),
            None,
        )?;
        let mut failed_points = 0;
        let mut observations = 0;
        for (coverage, point) in coverage.iter().zip(context.expected()) {
            if let Some((_, counts)) = &mut ingress {
                counts.dispositions += 1;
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
        let devices = snapshot_observation::publication_devices(|| batches.batches.len());
        let mut dirty = DirtyBatch::offered(self.channel_id, || context.identity());
        let _committed = self.commit_batches(
            &runtime,
            batches,
            PublicationAuthority::Poll(context),
            dirty.as_mut(),
        )?;
        let ingress_published = ingress.map(|(start, counts)| start.published(counts));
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
            if let Some(devices) = devices {
                snapshot_observation::published(context, devices, observations, |device, point| {
                    let snapshot = runtime.device_snapshots.get(&device)?;
                    let Some(NGValue::UInt16(value)) = snapshot.entry(point)?.sample.value.as_ref()
                    else {
                        return None;
                    };
                    Some(*value)
                });
            }
            drop(session);
            if let Some((dirty, at)) = dirty {
                dirty.committed(
                    observations,
                    failed_points,
                    _committed.receipt.changed_samples,
                    at,
                );
            }
            if let Some(at) = native_at {
                collection_observation::published(context.identity(), at, observations, || {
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
                });
            }
            if let Some(published) = ingress_published {
                performance_observer::record(published, observations, failed_points);
            }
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
        self.publish_failed_coverage(
            &runtime,
            &mut session,
            context.expected().iter().map(CollectionPointSpec::from),
            Some(context.identity().attempt),
        )
    }

    /// Borrow configured coverage even at exhausted capacity. Preflight the whole
    /// still-owned set before publishing any revision under the same group guard.
    fn publish_failed_coverage<'a>(
        &self,
        runtime: &SouthwardRuntime,
        session: &mut SessionFence,
        points: impl Iterator<Item = CollectionPointSpec<'a>> + Clone,
        attempt: Option<u64>,
    ) -> Result<(), IngressError> {
        let publication = self.snapshot_group_gate.write();
        let owns = |session: &SessionFence, id: i32| {
            attempt.is_none_or(|attempt| session.collections.is_current(id, attempt))
        };
        let exhausted = points.clone().any(|point| {
            owns(session, point.point_id)
                && runtime
                    .device_snapshots
                    .get(&point.device_id)
                    .is_some_and(|snapshot| {
                        snapshot.entry(point.point_id).is_some_and(|entry| {
                            entry.sample.point_key.as_ref() == point.point_key
                                && entry.sample.freshness != Freshness::Stale
                                && entry.revision == u64::MAX
                        })
                    })
        });
        let now = Utc::now();
        let mut changed = false;
        for point in points {
            if !owns(session, point.point_id) {
                continue;
            }
            // Exhausted revisions still revoke authority to accept a late result.
            session.collections.invalidate(point.point_id);
            if exhausted {
                continue;
            }
            let Some(mut snapshot) = runtime.device_snapshots.get_mut(&point.device_id) else {
                continue;
            };
            let Some(entry) = snapshot.entry_mut(point.point_id) else {
                continue;
            };
            if entry.sample.point_key.as_ref() == point.point_key
                && entry.sample.freshness != Freshness::Stale
            {
                entry.revision += 1;
                entry.sample.freshness = Freshness::Stale;
                entry.sample.update_kind = SampleUpdateKind::Freshness;
                entry.sample.state_changed_at = now;
                snapshot.last_update = now;
                snapshot.wake_pending = true;
                changed = true;
            }
        }
        drop(publication);
        if exhausted {
            return Err(IngressError::RevisionExhausted);
        }
        if changed {
            self.bus.notify();
        }
        Ok(())
    }
}
