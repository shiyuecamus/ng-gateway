//! Authoritative, generation-fenced admission of southward point state.

use parking_lot::RwLock;
pub(crate) mod capacity;
pub(crate) mod collection;
mod collection_fences;
mod preparation;

use self::{
    capacity::{BatchReservation, ChannelRetainedBudget},
    collection_fences::CollectionFences,
    preparation::{BatchInput, PreparedBatches},
};

use super::{
    bus::SouthwardDataBus,
    internal::snapshot_now_ms,
    snapshot_cache::{SampleRejection, SnapshotScope},
    DeviceDataSnapshot, PointSnapshotEntry, SouthwardRuntime,
};
use crate::dirty_observation::DirtyBatch;
use chrono::Utc;
use ng_gateway_common::metrics::{southward::SouthwardChannelMetricHandles, NGMetricsHub};
use ng_gateway_domain::domain::resource_quota::southward_retained_state::ChannelRetainedStateQuotaSnapshot;
use ng_gateway_models::{
    sample::{Freshness, PointSample, RawQuality, SampleUpdateKind},
    value::NGValue,
};
use ng_gateway_native::sample_batch::{NativeSampleSink, ReceivedSampleEnvelope};
use ng_gateway_sdk::{
    collection::CollectionContext,
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    northward::{model::PointMeta, NorthwardData},
    southward::types::{DataPointType, DeviceState, Status},
    supervision::state::{ConnectionState, FailureKind, FailurePhase, FailureReport, Phase},
};
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    mem::size_of,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Barrier, Mutex, OnceLock, Weak,
    },
    time::Instant,
};

/// Accounting retained only by the authoritative entry. Snapshot copies are
/// charged by their consumers, not by a second latest-state accounting owner.
#[derive(Debug)]
pub(crate) struct SampleAllocation {
    bytes: usize,
    channel_id: i32,
    global: Arc<AtomicUsize>,
    channel: Arc<ChannelRetainedBudget>,
}

impl SampleAllocation {
    /// Retire the previous charge and report whether its channel owner matches.
    fn transfer_to(&mut self, channel: &Arc<ChannelRetainedBudget>) -> bool {
        let same_channel = Arc::ptr_eq(&self.channel, channel);
        if !same_channel {
            self.channel.release(self.bytes);
        }
        self.bytes = 0;
        same_channel
    }
}

impl Drop for SampleAllocation {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.global.fetch_sub(self.bytes, Ordering::AcqRel);
            self.channel.release(self.bytes);
        }
    }
}

#[derive(Debug)]
struct SessionFence {
    session_epoch: u64,
    active: bool,
    revoked: bool,
    shutdown_confirmed: bool,
    phase: Phase,
    next_collection: u64,
    collections: CollectionFences,
}

#[derive(Clone, Copy)]
enum BatchSource<'a> {
    Rust(&'a [NorthwardData]),
    Native(&'a [ReceivedSampleEnvelope]),
}

impl<'a> BatchSource<'a> {
    fn len(self) -> usize {
        match self {
            Self::Rust(values) => values.len(),
            Self::Native(values) => values.len(),
        }
    }

    fn is_empty(self) -> bool {
        self.len() == 0
    }

    fn iter(self) -> impl ExactSizeIterator<Item = SampleEnvelope<'a>> {
        (0..self.len()).map(move |index| match self {
            Self::Rust(values) => {
                let value = &values[index];
                let observations = match value {
                    NorthwardData::Telemetry(data) => Some(ObservationGroups {
                        telemetry: true,
                        points: [&data.values, &[], &[]],
                    }),
                    NorthwardData::Attributes(data) => Some(ObservationGroups {
                        telemetry: false,
                        points: [
                            &data.client_attributes,
                            &data.shared_attributes,
                            &data.server_attributes,
                        ],
                    }),
                    _ => None,
                };
                SampleEnvelope {
                    device_id: value.device_id(),
                    observations,
                }
            }
            Self::Native(values) => {
                let item = &values[index];
                SampleEnvelope {
                    device_id: item.device_id,
                    observations: Some(ObservationGroups {
                        telemetry: item.telemetry,
                        points: item.groups(),
                    }),
                }
            }
        })
    }
}

#[derive(Clone, Copy)]
struct ObservationGroups<'a> {
    telemetry: bool,
    points: [&'a [PointSample]; 3],
}

impl<'a> ObservationGroups<'a> {
    fn scoped(self) -> [(SnapshotScope, &'a [PointSample]); 3] {
        if self.telemetry {
            [
                (SnapshotScope::Telemetry, self.points[0]),
                (SnapshotScope::ClientAttribute, &[]),
                (SnapshotScope::SharedAttribute, &[]),
            ]
        } else {
            [
                (SnapshotScope::ClientAttribute, self.points[0]),
                (SnapshotScope::SharedAttribute, self.points[1]),
                (SnapshotScope::ServerAttribute, self.points[2]),
            ]
        }
    }
}

struct SampleEnvelope<'a> {
    device_id: i32,
    observations: Option<ObservationGroups<'a>>,
}

impl<'a> SampleEnvelope<'a> {
    fn observations(&self) -> Result<ObservationGroups<'a>, IngressError> {
        self.observations.ok_or(IngressError::UnsupportedEnvelope)
    }
}

struct PreparedBatch {
    device_id: i32,
    device_name: String,
    staged: Vec<(SnapshotScope, PointSnapshotEntry, usize)>,
    old_bytes: usize,
    old_channel_bytes: usize,
    new_bytes: usize,
    changed_samples: usize,
}

/// Publication authority belongs to the ingress caller or the original polling attempt.
enum PublicationAuthority<'a> {
    Push(Option<Instant>),
    Poll(&'a CollectionContext),
}

impl PublicationAuthority<'_> {
    /// The caller holds the publication lock when it records this admission instant.
    fn admit(&self, at: Instant) -> Result<(), IngressError> {
        match self {
            Self::Push(Some(deadline)) if at >= *deadline => Err(IngressError::AdmissionExpired),
            Self::Poll(context)
                if at >= context.deadline() || context.cancellation().is_cancelled() =>
            {
                Err(IngressError::CollectionExpired)
            }
            _ => Ok(()),
        }
    }
}

/// Host capability bound to exactly one channel configuration instance.
pub(crate) struct ChannelSampleIngress {
    runtime: Weak<SouthwardRuntime>,
    bus: Arc<SouthwardDataBus>,
    prom: Arc<SouthwardChannelMetricHandles>,
    channel_id: i32,
    config_epoch: u64,
    session: Mutex<SessionFence>,
    pub(crate) snapshot_group_gate: RwLock<()>,
    retained_budget: Arc<ChannelRetainedBudget>,
    pub(crate) commit_pause: OnceLock<Arc<CommitPause>>,
}

pub(crate) struct CommitPause {
    pub entered: Barrier,
    pub release: Barrier,
    armed: AtomicBool,
}

impl CommitPause {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self {
            entered: Barrier::new(2),
            release: Barrier::new(2),
            armed: AtomicBool::new(true),
        }
    }

    fn enter_once(&self) {
        if self.armed.swap(false, Ordering::AcqRel) {
            self.entered.wait();
            self.release.wait();
        }
    }
}

impl Debug for ChannelSampleIngress {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("ChannelSampleIngress")
            .field("channel_id", &self.channel_id)
            .field("config_epoch", &self.config_epoch)
            .finish_non_exhaustive()
    }
}

impl ChannelSampleIngress {
    /// Notify only after associated lifecycle index changes are committed.
    pub(crate) fn notify(&self) {
        self.bus.notify_lifecycle();
    }
    pub(crate) fn new(
        runtime: &Arc<SouthwardRuntime>,
        bus: Arc<SouthwardDataBus>,
        prom: Arc<SouthwardChannelMetricHandles>,
        channel_id: i32,
    ) -> Result<Arc<Self>, IngressError> {
        let config_epoch = bus.next_configuration_epoch()?;
        // A configuration replacement retains the channel's current samples.
        // Reuse their accounting domain even if the old ChannelInstance has
        // already been removed during restart.
        let retained_budget = runtime
            .index
            .channels
            .get(&channel_id)
            .map(|channel| Arc::clone(&channel.ingress.retained_budget))
            .or_else(|| {
                runtime.device_snapshots.iter().find_map(|snapshot| {
                    [
                        &snapshot.telemetry,
                        &snapshot.client_attributes,
                        &snapshot.shared_attributes,
                        &snapshot.server_attributes,
                    ]
                    .into_iter()
                    .flat_map(|entries| entries.values())
                    .filter_map(|entry| entry.allocation.as_ref())
                    .find(|allocation| allocation.channel_id == channel_id)
                    .map(|allocation| Arc::clone(&allocation.channel))
                })
            })
            .unwrap_or_else(|| Arc::new(ChannelRetainedBudget::new(&runtime.retained_memory)));
        Ok(Arc::new(Self {
            runtime: Arc::downgrade(runtime),
            bus,
            prom,
            channel_id,
            config_epoch,
            session: Mutex::new(SessionFence {
                session_epoch: 0,
                active: false,
                revoked: false,
                shutdown_confirmed: false,
                phase: Phase::Disconnected,
                next_collection: 0,
                collections: CollectionFences::new(runtime.pending_ingress.host())?,
            }),
            snapshot_group_gate: RwLock::new(()),
            retained_budget,
            commit_pause: OnceLock::new(),
        }))
    }

    /// Read the active topology without waiting behind report publication or policy changes.
    pub(crate) fn retained_quota_snapshot(
        &self,
        runtime: &SouthwardRuntime,
        configuration_revision: u64,
        gateway_accepting: bool,
    ) -> Option<ChannelRetainedStateQuotaSnapshot> {
        let session = self.session.try_lock().ok()?;
        if session.revoked {
            return None;
        }
        runtime.retained_state_quota.channel_snapshot(
            self.channel_id,
            &self.retained_budget,
            configuration_revision,
            self.config_epoch,
            session.active && gateway_accepting,
        )
    }

    fn runtime(&self) -> Result<Arc<SouthwardRuntime>, IngressError> {
        let runtime = self.runtime.upgrade().ok_or(IngressError::Unavailable)?;
        let current_epoch = runtime
            .index
            .channels
            .get(&self.channel_id)
            .map(|entry| entry.ingress.config_epoch)
            .ok_or(IngressError::Inactive)?;
        if current_epoch != self.config_epoch {
            return Err(IngressError::ObsoleteGeneration);
        }
        Ok(runtime)
    }

    /// Update the session fence and authoritative lifecycle as one serialized
    /// transition. Connected does not invalidate the token captured by init.
    pub(crate) fn on_state(
        &self,
        state: &ConnectionState,
        metrics: &NGMetricsHub,
    ) -> Result<(), IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if session.revoked {
            return Err(IngressError::ObsoleteGeneration);
        }
        let phase = state.phase;
        let changed = session.phase != phase;
        if changed && phase == Phase::Connecting {
            session.collections.clear();
            session.shutdown_confirmed = false;
            session.session_epoch = session
                .session_epoch
                .checked_add(1)
                .ok_or(IngressError::RevisionExhausted)?;
            session.active = true;
        } else if matches!(
            phase,
            Phase::Reconnecting | Phase::Disconnected | Phase::Failed
        ) {
            session.active = false;
        }
        session.phase = phase;
        {
            let mut channel = runtime
                .index
                .channels
                .get_mut(&self.channel_id)
                .ok_or(IngressError::Inactive)?;
            if channel.ingress.config_epoch != self.config_epoch {
                return Err(IngressError::ObsoleteGeneration);
            }
            channel.state = Arc::new(state.clone());
            channel.touch_activity(Utc::now());
        }
        if changed {
            let freshness = match phase {
                Phase::Connecting => Some(Freshness::Recovering),
                Phase::Reconnecting | Phase::Disconnected | Phase::Failed => Some(Freshness::Stale),
                _ => None,
            };
            if let Some(freshness) = freshness {
                self.mark_freshness(&runtime, freshness)?;
            }
        }
        let mut activated = 0;
        let mut deactivated = 0;
        for device_id in runtime.index.channel_device_ids(self.channel_id) {
            if let Some(mut device) = runtime.index.devices.get_mut(&device_id) {
                let was_active = device.state == DeviceState::Active;
                let active = phase == Phase::Connected && device.status == Status::Enabled;
                device.state = if active {
                    DeviceState::Active
                } else {
                    DeviceState::Inactive
                };
                activated += u64::from(active && !was_active);
                deactivated += u64::from(was_active && !active);
            }
        }
        // Publish before releasing this generation fence so revoke cannot overtake the delta.
        metrics.record_southward_device_activity(activated, deactivated);
        Ok(())
    }

    /// Permanently revoke a configuration binding before replacing its topology.
    /// Returning true means its authoritative phase was Connected before revoke.
    pub(crate) fn revoke(&self, metrics: &NGMetricsHub) -> Result<bool, IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        session.revoked = true;
        session.active = false;
        session.phase = Phase::Reconnecting;
        let was_connected = {
            let mut channel = runtime
                .index
                .channels
                .get_mut(&self.channel_id)
                .ok_or(IngressError::Inactive)?;
            if channel.ingress.config_epoch != self.config_epoch {
                return Err(IngressError::ObsoleteGeneration);
            }
            let connected = channel.state.phase.is_connected();
            channel.state = ConnectionState::arc_now(Phase::Reconnecting, 0);
            connected
        };
        self.mark_freshness(&runtime, Freshness::Recovering)?;
        let mut deactivated = 0;
        for device_id in runtime.index.channel_device_ids(self.channel_id) {
            if let Some(mut device) = runtime.index.devices.get_mut(&device_id) {
                deactivated += u64::from(device.state == DeviceState::Active);
                device.state = DeviceState::Inactive;
            }
        }
        metrics.record_southward_device_activity(0, deactivated);
        self.prom.set_connected(false);
        self.bus.notify_lifecycle();
        Ok(was_connected)
    }

    pub(crate) fn is_revoked(&self) -> Result<bool, IngressError> {
        self.session
            .lock()
            .map(|session| session.revoked)
            .map_err(|_| IngressError::Unavailable)
    }

    /// Record the owning driver's successful stop-and-join result, never merely
    /// a disconnected or failed protocol phase.
    pub(crate) fn confirm_shutdown(&self) -> Result<(), IngressError> {
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if !session.revoked {
            return Err(IngressError::Inactive);
        }
        session.shutdown_confirmed = true;
        Ok(())
    }

    pub(crate) fn shutdown_confirmed(&self) -> Result<bool, IngressError> {
        self.session
            .lock()
            .map(|session| session.revoked && session.shutdown_confirmed)
            .map_err(|_| IngressError::Unavailable)
    }

    /// Close the activation state of the revoked generation. An error from a
    /// discarded activation cannot overwrite a replacement's live state.
    pub(super) fn record_activation_failure(&self, reason: &str) -> Result<(), IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if !session.revoked {
            return Ok(());
        }
        let state = ConnectionState::arc_now_with_failure(
            Phase::Failed,
            0,
            Some(Arc::new(FailureReport {
                phase: FailurePhase::Init,
                kind: FailureKind::Fatal,
                summary: Arc::from(reason),
                code: Some(Arc::from("configuration_activation_failed")),
            })),
        );
        {
            let mut channel = runtime
                .index
                .channels
                .get_mut(&self.channel_id)
                .ok_or(IngressError::Inactive)?;
            if channel.ingress.config_epoch != self.config_epoch {
                return Err(IngressError::ObsoleteGeneration);
            }
            channel.state = Arc::clone(&state);
            channel.touch_activity(Utc::now());
        }
        session.phase = Phase::Failed;
        self.prom.set_connected(false);
        self.prom.set_state_value(state.as_value());
        self.prom.record_state_change_ms(state.emitted_at_unix_ms);
        let result = self.mark_freshness(&runtime, Freshness::Stale);
        drop(session);
        self.notify();
        result
    }

    fn mark_freshness(
        &self,
        runtime: &SouthwardRuntime,
        freshness: Freshness,
    ) -> Result<(), IngressError> {
        let publication_guard = self.snapshot_group_gate.write();
        let now = Utc::now();
        for device_id in runtime.index.channel_device_ids(self.channel_id) {
            if let Some(mut snapshot) = runtime.device_snapshots.get_mut(&device_id) {
                let snapshot = snapshot.value_mut();
                for entries in [
                    &mut snapshot.telemetry,
                    &mut snapshot.client_attributes,
                    &mut snapshot.shared_attributes,
                    &mut snapshot.server_attributes,
                ] {
                    for entry in entries.values_mut() {
                        let incoming = entry.sample.with_freshness(freshness, now);
                        entry
                            .apply(&incoming, snapshot_now_ms())
                            .map_err(map_rejection)?;
                    }
                }
                snapshot.last_update = now;
                snapshot.wake_pending = true;
            }
        }
        drop(publication_guard);
        Ok(())
    }

    /// A rejected observation makes only its established, matching source stale.
    /// This is a gateway freshness transition, not acceptance of the bad value.
    fn mark_rejected_observations_stale(
        &self,
        runtime: &SouthwardRuntime,
        generation: IngressGeneration,
        data: SampleEnvelope<'_>,
    ) -> Result<(usize, usize), IngressError> {
        let device_id = data.device_id;
        let Some(mut snapshot) = runtime.device_snapshots.get_mut(&device_id) else {
            return Ok((0, 0));
        };
        let Some(observations) = data.observations else {
            return Ok((0, 0));
        };
        let now = Utc::now();
        let mut changed = 0;
        let mut known_lost = 0;
        for (scope, incoming) in observations.scoped() {
            for incoming in incoming {
                if incoming.update_kind != SampleUpdateKind::Observation
                    || incoming
                        .origin
                        .config_epoch
                        .is_some_and(|epoch| epoch != generation.config_epoch)
                    || incoming
                        .origin
                        .session_epoch
                        .is_some_and(|epoch| epoch != generation.session_epoch)
                {
                    continue;
                }
                let registered = runtime
                    .index
                    .point_entries_by_id
                    .get(&incoming.point_id)
                    .is_some_and(|entry| {
                        entry.meta.device_id == device_id
                            && entry.meta.channel_id == self.channel_id
                            && entry.meta.point_key.as_ref() == incoming.point_key.as_ref()
                            && (entry.meta.point_type == DataPointType::Telemetry)
                                == (scope == SnapshotScope::Telemetry)
                    });
                if !registered {
                    continue;
                }
                let Some(entry) = snapshot.entries_mut(scope).get_mut(&incoming.point_id) else {
                    continue;
                };
                let origin = &entry.sample.origin;
                if origin.config_epoch != Some(generation.config_epoch)
                    || origin.session_epoch != Some(generation.session_epoch)
                    || origin.source_id != incoming.origin.source_id
                    || origin.source_epoch != incoming.origin.source_epoch
                {
                    continue;
                }
                known_lost += 1;
                let stale = entry.sample.with_freshness(Freshness::Stale, now);
                changed += usize::from(
                    entry
                        .apply(&stale, snapshot_now_ms())
                        .map_err(map_rejection)?,
                );
            }
        }
        if changed != 0 {
            snapshot.last_update = now;
            snapshot.wake_pending = true;
            self.bus.notify();
        }
        Ok((known_lost, changed))
    }

    /// Rejection has authority only over the established points from the same source.
    fn mark_rejected_patches_stale(
        &self,
        runtime: &SouthwardRuntime,
        generation: IngressGeneration,
        patches: &[PointPatch],
    ) -> Result<(), IngressError> {
        let publication = (patches.len() > 1).then(|| self.snapshot_group_gate.write());
        let now = Utc::now();
        let mut any_changed = false;
        for patch in patches {
            if (patch.value.is_none()
                && patch.source_quality.is_none()
                && patch.source_time.is_none())
                || patch.origin.config_epoch != Some(generation.config_epoch)
                || patch.origin.session_epoch != Some(generation.session_epoch)
                || patch.origin.source_id.is_none()
                || patch.origin.source_epoch.is_none()
            {
                continue;
            }
            let registered = runtime
                .index
                .point_entries_by_id
                .get(&patch.point_id)
                .filter(|entry| {
                    entry.meta.channel_id == self.channel_id
                        && entry.meta.device_id == patch.device_id
                        && entry.meta.point_key.as_ref() == patch.point_key.as_ref()
                })
                .map(|entry| entry.meta.point_type);
            let Some(kind) = registered else { continue };
            let Some(mut snapshot) = runtime.device_snapshots.get_mut(&patch.device_id) else {
                continue;
            };
            let mut changed = false;
            let mut lost = false;
            for scope in [
                SnapshotScope::Telemetry,
                SnapshotScope::ClientAttribute,
                SnapshotScope::SharedAttribute,
                SnapshotScope::ServerAttribute,
            ] {
                if (kind == DataPointType::Telemetry) != (scope == SnapshotScope::Telemetry) {
                    continue;
                }
                let Some(entry) = snapshot.entries_mut(scope).get_mut(&patch.point_id) else {
                    continue;
                };
                if entry.sample.point_key != patch.point_key || entry.sample.origin != patch.origin
                {
                    continue;
                }
                lost = true;
                let stale = entry.sample.with_freshness(Freshness::Stale, now);
                changed |= entry
                    .apply(&stale, snapshot_now_ms())
                    .map_err(map_rejection)?;
            }
            if changed {
                snapshot.last_update = now;
                snapshot.wake_pending = true;
                any_changed = true;
            }
            drop(snapshot);
            if lost {
                self.prom.note_report_drop(patch.device_id);
            }
        }
        drop(publication);
        if any_changed {
            self.bus.notify();
        }
        Ok(())
    }

    /// Lifecycle changes and admissions share the same session guard, so a
    /// detached producer cannot restore Current after the host marks it stale.
    fn accept_inner(
        &self,
        generation: IngressGeneration,
        data: BatchSource<'_>,
        deadline: Option<Instant>,
        work: Option<&mut IngressWork>,
    ) -> Result<TimedIngressReceipt, IngressError> {
        let runtime = self
            .runtime()
            .inspect_err(|_| self.prom.record_report_fail())?;
        let mut session = self.session.lock().map_err(|_| {
            self.prom.record_report_fail();
            IngressError::Unavailable
        })?;
        let result = (|| {
            self.check_session_generation(&session, generation)?;
            if data.is_empty() {
                return Err(IngressError::InvalidSample {
                    point_id: 0,
                    reason: "ingress observation batch is empty",
                });
            }
            let result = self.admit_batches(&runtime, generation, data, deadline, work);
            if matches!(
                &result,
                Err(IngressError::BudgetExceeded { .. }
                    | IngressError::TypeMismatch { .. }
                    | IngressError::AdmissionExpired)
            ) {
                let publication_guard = (data.len() > 1).then(|| self.snapshot_group_gate.write());
                for envelope in data.iter() {
                    let device_id = envelope.device_id;
                    match self.mark_rejected_observations_stale(&runtime, generation, envelope) {
                        Ok((known_lost, changed)) => {
                            if known_lost != 0 {
                                self.prom.note_report_drop(device_id);
                            }
                            if changed != 0 {
                                tracing::warn!(
                                channel_id = self.channel_id,
                                    device_id,
                                stale_points = changed,
                                "Rejected observations invalidated matching current-source freshness"
                            );
                            }
                        }
                        Err(error) => {
                            tracing::error!(channel_id = self.channel_id, %error, "Unable to invalidate rejected observation freshness")
                        }
                    }
                }
                drop(publication_guard);
            }
            if result.is_ok() {
                for envelope in data.iter() {
                    for group in envelope.observations()?.points {
                        for sample in group {
                            session.collections.invalidate(sample.point_id);
                        }
                    }
                }
            }
            result
        })();
        self.prom.record_report_batch(
            data.iter().map(|envelope| envelope.device_id),
            result.is_ok(),
            Utc::now().timestamp_millis().max(0) as u64,
        );
        result
    }

    fn check_session_generation(
        &self,
        session: &SessionFence,
        generation: IngressGeneration,
    ) -> Result<(), IngressError> {
        if session.revoked
            || generation.config_epoch != self.config_epoch
            || generation.session_epoch != session.session_epoch
        {
            return Err(IngressError::ObsoleteGeneration);
        }
        if !session.active {
            return Err(IngressError::Inactive);
        }
        Ok(())
    }

    fn accept_patches_inner(
        &self,
        generation: IngressGeneration,
        patches: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError> {
        let runtime = self
            .runtime()
            .inspect_err(|_| self.prom.record_report_fail())?;
        let mut session = self.session.lock().map_err(|_| {
            self.prom.record_report_fail();
            IngressError::Unavailable
        })?;
        let result = (|| {
            if session.revoked
                || generation.config_epoch != self.config_epoch
                || generation.session_epoch != session.session_epoch
            {
                return Err(IngressError::ObsoleteGeneration);
            }
            if !session.active {
                return Err(IngressError::Inactive);
            }
            if patches.is_empty() {
                return Err(IngressError::InvalidSample {
                    point_id: 0,
                    reason: "partial observation batch is empty",
                });
            }
            let prepared = match PreparedBatches::from_patches(self, &runtime, generation, patches)
            {
                Ok(prepared) => prepared,
                Err(failure) => {
                    if failure.invalidate {
                        self.mark_rejected_patches_stale(&runtime, generation, patches)?;
                    }
                    return Err(failure.cause);
                }
            };
            let result = self
                .commit_batches(&runtime, prepared, PublicationAuthority::Push(None), None)
                .map(|accepted| accepted.receipt);
            if matches!(
                &result,
                Err(IngressError::BudgetExceeded { .. }
                    | IngressError::TypeMismatch { .. }
                    | IngressError::InvalidSample { .. })
            ) {
                self.mark_rejected_patches_stale(&runtime, generation, patches)?;
            }
            if result.is_ok() {
                for patch in patches {
                    session.collections.invalidate(patch.point_id);
                }
            }
            result
        })();
        self.prom.record_report_batch(
            patches.iter().map(|patch| patch.device_id),
            result.is_ok(),
            Utc::now().timestamp_millis().max(0) as u64,
        );
        result
    }

    fn admit_batches(
        &self,
        runtime: &SouthwardRuntime,
        generation: IngressGeneration,
        data: BatchSource<'_>,
        deadline: Option<Instant>,
        work: Option<&mut IngressWork>,
    ) -> Result<TimedIngressReceipt, IngressError> {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(IngressError::AdmissionExpired);
        }
        self.commit_batches(
            runtime,
            PreparedBatches::new(
                self,
                runtime,
                generation,
                BatchInput::Observations(data),
                work,
            )?,
            PublicationAuthority::Push(deadline),
            None,
        )
    }

    fn commit_batches(
        &self,
        runtime: &SouthwardRuntime,
        mut batches: PreparedBatches<'_>,
        authority: PublicationAuthority<'_>,
        mut observation: Option<&mut DirtyBatch>,
    ) -> Result<TimedIngressReceipt, IngressError> {
        let mut old_bytes = 0usize;
        let mut old_channel_bytes = 0usize;
        let mut new_bytes = 0usize;
        let mut accepted_samples = 0usize;
        let mut changed_samples = 0usize;
        for batch in &batches.batches {
            old_bytes = old_bytes
                .checked_add(batch.old_bytes)
                .ok_or(IngressError::RevisionExhausted)?;
            old_channel_bytes = old_channel_bytes
                .checked_add(batch.old_channel_bytes)
                .ok_or(IngressError::RevisionExhausted)?;
            new_bytes = new_bytes
                .checked_add(batch.new_bytes)
                .ok_or(IngressError::RevisionExhausted)?;
            accepted_samples = accepted_samples
                .checked_add(batch.staged.len())
                .ok_or(IngressError::RevisionExhausted)?;
            changed_samples = changed_samples
                .checked_add(batch.changed_samples)
                .ok_or(IngressError::RevisionExhausted)?;
        }
        let reservation = BatchReservation::new(
            &runtime.retained_state_quota,
            Arc::clone(&runtime.ingress_bytes),
            Arc::clone(&self.retained_budget),
            old_bytes,
            old_channel_bytes,
            new_bytes,
        )?;
        batches.compact()?;
        let mut commit_pause = self.commit_pause.get();
        // A single polling device linearizes on its actual shard, including a
        // vacant entry. Multiple devices publish behind the channel's group gate.
        let publication_guard = (batches.batches.len() > 1
            || matches!(authority, PublicationAuthority::Push(Some(_))))
        .then(|| self.snapshot_group_gate.write());
        let mut first_slot = batches
            .batches
            .first()
            .map(|batch| runtime.device_snapshots.entry(batch.device_id));
        let now = Utc::now();
        let admitted_at = Instant::now();
        authority.admit(admitted_at)?;
        for batch in batches.batches.drain(..) {
            let mut snapshot = first_slot
                .take()
                .unwrap_or_else(|| runtime.device_snapshots.entry(batch.device_id))
                .or_insert_with(|| {
                    DeviceDataSnapshot::new(batch.device_id, &batch.device_name, now)
                });
            let snapshot = snapshot.value_mut();
            let has_samples = !batch.staged.is_empty();
            for (scope, mut entry, bytes) in batch.staged {
                let point_id = entry.sample.point_id;
                let mut previous_revision = None;
                let mut reusable_allocation = None;
                for entries in [
                    &mut snapshot.telemetry,
                    &mut snapshot.client_attributes,
                    &mut snapshot.shared_attributes,
                    &mut snapshot.server_attributes,
                ] {
                    if let Some(mut old) = entries.remove(&point_id) {
                        previous_revision = Some(old.revision);
                        if let Some(allocation) = &mut old.allocation {
                            if Arc::ptr_eq(&allocation.global, &runtime.ingress_bytes)
                                && allocation.transfer_to(&self.retained_budget)
                                && allocation.channel_id == self.channel_id
                            {
                                reusable_allocation = old.allocation.take();
                            }
                        }
                    }
                }
                // Only the host that publishes the state owns its change clock.
                // Receipt-only renewals preserve the prior semantic revision and clock.
                if previous_revision != Some(entry.revision) {
                    entry.sample.state_changed_at = now;
                    if let Some(observer) = observation.as_deref_mut() {
                        let value = match entry.sample.value.as_ref() {
                            Some(NGValue::UInt16(value)) => Some(*value),
                            _ => None,
                        };
                        observer.changed(point_id, value);
                    }
                }
                let mut allocation = reusable_allocation.unwrap_or_else(|| SampleAllocation {
                    bytes: 0,
                    channel_id: self.channel_id,
                    global: Arc::clone(&runtime.ingress_bytes),
                    channel: Arc::clone(&self.retained_budget),
                });
                allocation.bytes = bytes;
                entry.allocation = Some(allocation);
                snapshot
                    .point_key_by_id
                    .insert(point_id, Arc::clone(&entry.sample.point_key));
                snapshot.entries_mut(scope).insert(point_id, entry);
            }
            snapshot.last_update = now;
            snapshot.wake_pending |= has_samples;
            if let Some(pause) = commit_pause.take() {
                pause.enter_once();
            }
        }
        reservation.commit();
        drop(publication_guard);
        Ok(TimedIngressReceipt {
            receipt: IngressReceipt {
                accepted_samples,
                changed_samples,
            },
            admitted_no_later_than: admitted_at,
        })
    }

    fn accept_tracked(
        &self,
        generation: IngressGeneration,
        data: BatchSource<'_>,
        deadline: Option<Instant>,
        mut work: Option<&mut IngressWork>,
    ) -> Result<TimedIngressReceipt, IngressError> {
        let before = work.as_ref().map(|owner| owner.reserved_bytes());
        let result = self.accept_inner(generation, data, deadline, work.as_deref_mut());
        if result.is_ok() {
            self.bus.notify();
        } else if let (Some(owner), Some(before)) = (work, before) {
            // All temporaries retired on return from accept_inner.
            owner.rollback_to(before)?;
        }
        result
    }
}

impl NativeSampleSink for ChannelSampleIngress {
    fn check_generation(&self, generation: IngressGeneration) -> Result<(), IngressError> {
        self.runtime()?;
        let session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        self.check_session_generation(&session, generation)
    }

    fn accept_decoded(
        &self,
        generation: IngressGeneration,
        samples: &[ReceivedSampleEnvelope],
        deadline: Option<Instant>,
        work: Option<&mut IngressWork>,
    ) -> Result<TimedIngressReceipt, IngressError> {
        self.accept_tracked(generation, BatchSource::Native(samples), deadline, work)
    }
}

impl SampleIngress for ChannelSampleIngress {
    fn generation(&self) -> Result<IngressGeneration, IngressError> {
        self.runtime()?;
        let session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if session.revoked {
            return Err(IngressError::ObsoleteGeneration);
        }
        if !session.active {
            return Err(IngressError::Inactive);
        }
        Ok(IngressGeneration {
            config_epoch: self.config_epoch,
            session_epoch: session.session_epoch,
        })
    }

    fn retire_generation(&self, generation: IngressGeneration) -> Result<(), IngressError> {
        if generation.config_epoch != self.config_epoch {
            return Err(IngressError::ObsoleteGeneration);
        }
        let runtime = self.runtime.upgrade().ok_or(IngressError::Unavailable)?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if generation.session_epoch == 0 || generation.session_epoch > session.session_epoch {
            return Err(IngressError::ObsoleteGeneration);
        }
        if generation.session_epoch == session.session_epoch {
            session.active = false;
            session.collections.clear();
        }
        let publication = self.snapshot_group_gate.write();
        let changed_at = Utc::now();
        // A replacement topology may have changed its device membership. Scan the
        // resident snapshots rather than relying on the replacement channel index.
        for mut snapshot in runtime.device_snapshots.iter_mut() {
            let snapshot = snapshot.value_mut();
            let mut changed = false;
            for values in [
                &mut snapshot.telemetry,
                &mut snapshot.client_attributes,
                &mut snapshot.shared_attributes,
                &mut snapshot.server_attributes,
            ] {
                for entry in values.values_mut() {
                    let origin = &entry.sample.origin;
                    if entry
                        .allocation
                        .as_ref()
                        .is_some_and(|allocation| allocation.channel_id == self.channel_id)
                        && origin.config_epoch == Some(generation.config_epoch)
                        && origin.session_epoch == Some(generation.session_epoch)
                        && matches!(
                            entry.sample.freshness,
                            Freshness::Current | Freshness::Recovering
                        )
                    {
                        let incoming = entry.sample.with_freshness(Freshness::Stale, changed_at);
                        entry
                            .apply(&incoming, snapshot_now_ms())
                            .map_err(map_rejection)?;
                        changed = true;
                    }
                }
            }
            if changed {
                snapshot.last_update = changed_at;
                snapshot.wake_pending = true;
            }
        }
        drop(publication);
        drop(session);
        self.bus.notify();
        Ok(())
    }

    fn accept(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError> {
        self.accept_tracked(generation, BatchSource::Rust(data), None, None)
            .map(|accepted| accepted.receipt)
    }

    fn accept_before(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Instant,
    ) -> Result<TimedIngressReceipt, IngressError> {
        self.accept_tracked(generation, BatchSource::Rust(data), Some(deadline), None)
    }

    fn accept_with_work(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Option<Instant>,
        work: &mut IngressWork,
    ) -> Result<TimedIngressReceipt, IngressError> {
        self.accept_tracked(generation, BatchSource::Rust(data), deadline, Some(work))
    }

    fn accept_patches(
        &self,
        generation: IngressGeneration,
        patches: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError> {
        let result = self.accept_patches_inner(generation, patches);
        if result.is_ok() {
            self.bus.notify();
        }
        result
    }
}

fn map_rejection(reason: SampleRejection) -> IngressError {
    match reason {
        SampleRejection::RevisionExhausted => IngressError::RevisionExhausted,
        SampleRejection::ObsoleteGeneration => IngressError::ObsoleteGeneration,
        SampleRejection::ConflictingSource | SampleRejection::FreshnessSourceMismatch => {
            IngressError::InvalidSample {
                point_id: 0,
                reason: "conflicting source generation or freshness evidence",
            }
        }
    }
}

fn validate_sample(
    sample: &PointSample,
    meta: &PointMeta,
    channel_id: i32,
    device_id: i32,
    scope: SnapshotScope,
    generation: IngressGeneration,
) -> Result<(), IngressError> {
    sample
        .validate_time()
        .map_err(|reason| IngressError::InvalidSample {
            point_id: sample.point_id,
            reason,
        })?;
    if meta.channel_id != channel_id || meta.device_id != device_id {
        return Err(IngressError::UnregisteredPoint {
            point_id: sample.point_id,
        });
    }
    let category = if scope == SnapshotScope::Telemetry {
        DataPointType::Telemetry
    } else {
        DataPointType::Attribute
    };
    if sample.value.as_ref().is_some_and(|value| {
        !value.validate_datatype(meta.logical_data_type())
            || sample.value_type != Some(value.data_type())
    }) || sample
        .value_type
        .is_some_and(|value_type| value_type != meta.logical_data_type())
    {
        return Err(IngressError::TypeMismatch {
            point_id: sample.point_id,
        });
    }
    let reason = if sample.point_key.as_ref() != meta.point_key.as_ref() {
        Some("point key differs from configuration")
    } else if meta.point_type != category {
        Some("sample envelope has the wrong point category")
    } else if sample
        .origin
        .config_epoch
        .is_some_and(|epoch| epoch != generation.config_epoch)
        || sample
            .origin
            .session_epoch
            .is_some_and(|epoch| epoch != generation.session_epoch)
    {
        Some("sample origin differs from host generation")
    } else if sample
        .source_quality
        .raw
        .as_ref()
        .is_some_and(|raw| usize::from(raw.bit_len) > raw.bytes.len().saturating_mul(8))
    {
        Some("quality bit length exceeds its bytes")
    } else {
        None
    };
    if let Some(reason) = reason {
        return Err(IngressError::InvalidSample {
            point_id: sample.point_id,
            reason,
        });
    }
    Ok(())
}

fn raw_quality_bytes(raw: &RawQuality) -> usize {
    raw.protocol.len().saturating_add(raw.bytes.len())
}

fn sample_bytes(sample: &PointSample) -> usize {
    let value = match &sample.value {
        Some(NGValue::String(value)) => value.len(),
        Some(NGValue::Binary(value)) => value.len(),
        _ => 0,
    };
    size_of::<PointSnapshotEntry>()
        .saturating_add(sample.point_key.len())
        .saturating_add(value)
        .saturating_add(
            sample
                .origin
                .source_id
                .as_ref()
                .map_or(0, |source| source.len()),
        )
        .saturating_add(
            sample
                .source_quality
                .raw
                .as_ref()
                .map_or(0, raw_quality_bytes),
        )
        .saturating_add(
            sample
                .time_quality
                .as_ref()
                .and_then(|quality| quality.raw.as_ref())
                .map_or(0, raw_quality_bytes),
        )
}

#[cfg(test)]
#[path = "../../../tests/unit/southward/ingress/mod.rs"]
pub(crate) mod tests;
