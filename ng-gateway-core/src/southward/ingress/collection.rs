//! Host ownership of polling attempts and cancellation-safe freshness disposition.

use super::{
    find_entry, map_rejection, sample_bytes, ChannelSampleIngress, PreparedBatch, SessionFence,
};
use crate::southward::{
    internal::snapshot_now_ms, snapshot_cache::SnapshotScope, SouthwardRuntime,
};
use chrono::Utc;
use ng_gateway_sdk::{
    collection::{
        CollectionContext, CollectionIdentity, CollectionOutcome, CollectionPoint,
        CollectionReceipt, PointCollectionStatus,
    },
    ingress::{IngressError, IngressGeneration},
    sample::Freshness,
    southward::types::Status,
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
        let result = self.ingress.finish_collection(&self.context, &outcome);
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
    /// Register coverage before waiting for global, FFI or native admission.
    pub(crate) fn begin_collection(
        self: &Arc<Self>,
        expected: Arc<[CollectionPoint]>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<CollectionAttempt, IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if !session.active || session.revoked {
            return Err(IngressError::Inactive);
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
        for point in expected.iter() {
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
                || meta.point_key != point.point_key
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
        }
        let context = CollectionContext::new(
            CollectionIdentity {
                generation,
                attempt,
            },
            expected,
            deadline,
            cancel.child_token(),
            Arc::clone(&runtime.pending_ingress_budget),
        )
        .map_err(|_| IngressError::InvalidSample {
            point_id: 0,
            reason: "invalid collection coverage",
        })?;
        for point in context.expected() {
            session.collections.insert(point.point_id, attempt);
        }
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
            session.collections.get(&point.point_id) != Some(&context.identity().attempt)
        }) {
            return Err(IngressError::ObsoleteCollection);
        }
        Ok(())
    }

    fn finish_collection(
        &self,
        context: &CollectionContext,
        outcome: &CollectionOutcome,
    ) -> Result<CollectionReceipt, IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        self.validate_collection(&session, context)?;
        if context.remaining().is_err() {
            return Err(IngressError::CollectionExpired);
        }
        if outcome.identity() != context.identity()
            || outcome.coverage().len() != context.expected().len()
            || !outcome
                .coverage()
                .iter()
                .zip(context.expected())
                .all(|(actual, expected)| actual.point_id == expected.point_id)
        {
            return Err(IngressError::ObsoleteCollection);
        }
        let mut batches =
            self.prepare_batches(&runtime, context.identity().generation, outcome.data())?;
        let mut failed_points = 0;
        let mut observations = 0;
        for (coverage, point) in outcome.coverage().iter().zip(context.expected()) {
            match coverage.status {
                PointCollectionStatus::Observed => observations += 1,
                PointCollectionStatus::Missing => {
                    failed_points += 1;
                    if let Some(batch) = self.prepare_missing_collection_point(&runtime, point)? {
                        batches.push(batch);
                    }
                }
                PointCollectionStatus::Unavailable => {
                    failed_points += 1;
                }
            }
        }
        if context.remaining().is_err() {
            return Err(IngressError::CollectionExpired);
        }
        self.commit_batches(&runtime, batches, None)?;
        for point in context.expected() {
            session.collections.remove(&point.point_id);
        }
        self.bus.notify();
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
            if session.collections.get(&point.point_id) == Some(&context.identity().attempt) {
                self.stale_collection_point(&runtime, point)?;
                session.collections.remove(&point.point_id);
            }
        }
        self.bus.notify();
        Ok(())
    }

    fn prepare_missing_collection_point(
        &self,
        runtime: &SouthwardRuntime,
        point: &CollectionPoint,
    ) -> Result<Option<PreparedBatch>, IngressError> {
        let Some(snapshot) = runtime.device_snapshots.get(&point.device_id) else {
            return Ok(None);
        };
        let Some(current) = find_entry(&snapshot, point.point_id) else {
            return Ok(None);
        };
        if current.sample.point_key != point.point_key {
            return Ok(None);
        }
        let scope = if snapshot.telemetry.contains_key(&point.point_id) {
            SnapshotScope::Telemetry
        } else if snapshot.client_attributes.contains_key(&point.point_id) {
            SnapshotScope::ClientAttribute
        } else if snapshot.shared_attributes.contains_key(&point.point_id) {
            SnapshotScope::SharedAttribute
        } else {
            SnapshotScope::ServerAttribute
        };
        let old_bytes = current
            .allocation
            .as_ref()
            .map_or(0, |allocation| allocation.bytes);
        let old_channel_bytes = current
            .allocation
            .as_ref()
            .filter(|allocation| Arc::ptr_eq(&allocation.channel, &self.retained_bytes))
            .map_or(0, |allocation| allocation.bytes);
        let mut next = current.clone();
        let stale = current.sample.with_freshness(Freshness::Stale, Utc::now());
        let changed = next
            .apply(&stale, snapshot_now_ms())
            .map_err(map_rejection)?;
        let bytes = sample_bytes(&next.sample);
        Ok(Some(PreparedBatch {
            device_id: point.device_id,
            device_name: snapshot.device_name.to_string(),
            staged: vec![(scope, next, bytes)],
            old_bytes,
            old_channel_bytes,
            new_bytes: bytes,
            changed_samples: usize::from(changed),
        }))
    }

    fn stale_collection_point(
        &self,
        runtime: &SouthwardRuntime,
        point: &CollectionPoint,
    ) -> Result<(), IngressError> {
        let Some(mut snapshot) = runtime.device_snapshots.get_mut(&point.device_id) else {
            return Ok(());
        };
        let snapshot = snapshot.value_mut();
        let Some(current) = find_entry(snapshot, point.point_id) else {
            return Ok(());
        };
        if current.sample.point_key != point.point_key {
            return Ok(());
        }
        let stale = current.sample.with_freshness(Freshness::Stale, Utc::now());
        for entries in [
            &mut snapshot.telemetry,
            &mut snapshot.client_attributes,
            &mut snapshot.shared_attributes,
            &mut snapshot.server_attributes,
        ] {
            if let Some(entry) = entries.get_mut(&point.point_id) {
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
