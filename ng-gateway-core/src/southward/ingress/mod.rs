//! Authoritative, generation-fenced admission of southward point state.
//!
//! All admitted observations, partial patches, and freshness transitions publish
//! atomically into the channel's [`ChannelStateStore`] via a single `ArcSwap::store`
//! and notify [`DirtyQueue`] in O(dirty) without holding any reader-blocking lock.

pub(crate) mod capacity;
pub(crate) mod collection;
mod collection_fences;
mod preparation;

use self::{
    capacity::ChannelRetainedBudget,
    collection_fences::CollectionFences,
    preparation::{BatchInput, PreparedBatches},
};
use super::{
    bus::SouthwardDataBus,
    state::{
        pages::SlotState, slots::PointStaticMeta, snapshot::DefaultStateVersion, ChannelStateStore,
    },
    SouthwardRuntime,
};
#[cfg(ng_measurement)]
use crate::dirty_observation::DirtyBatch;
use arc_swap::ArcSwapOption;
use chrono::Utc;
use ng_gateway_common::metrics::{southward::SouthwardChannelMetricHandles, NGMetricsHub};
use ng_gateway_domain::{
    domain::resource_quota::southward_retained_state::ChannelRetainedStateQuotaSnapshot,
    error::{NGError, NGResult},
};
use ng_gateway_models::{
    key::SnapshotScope,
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
    northward::NorthwardData,
    southward::types::{DataPointType, DeviceState, Status},
    supervision::state::{ConnectionState, FailureKind, FailurePhase, FailureReport, Phase},
};
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    mem::size_of,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Barrier, Mutex, OnceLock, Weak,
    },
    time::Instant,
};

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

/// Publication authority belongs to the ingress caller or the original polling attempt.
enum PublicationAuthority<'a> {
    Push(Option<Instant>),
    Poll(&'a CollectionContext),
}

impl PublicationAuthority<'_> {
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
    state_store: ArcSwapOption<ChannelStateStore>,
    pub(crate) retained_budget: Arc<ChannelRetainedBudget>,
    pub(crate) commit_pause: OnceLock<Arc<CommitPause>>,
}

/// Deterministic test synchronization hook fired immediately before atomic publication.
pub(crate) struct CommitPause {
    /// Signals that the writer has staged its version and paused prior to `ArcSwap::store`.
    pub entered: Barrier,
    /// Releases the writer to complete `ArcSwap::store`.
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

    /// Construct an inactive channel ingress binding prior to topology installation.
    pub(crate) fn new(
        runtime: &Arc<SouthwardRuntime>,
        bus: Arc<SouthwardDataBus>,
        prom: Arc<SouthwardChannelMetricHandles>,
        channel_id: i32,
    ) -> Result<Arc<Self>, IngressError> {
        let config_epoch = bus.next_configuration_epoch()?;
        let retained_budget = runtime
            .index
            .channels
            .get(&channel_id)
            .map(|channel| Arc::clone(&channel.ingress.retained_budget))
            .unwrap_or_else(|| Arc::new(ChannelRetainedBudget::new_logical()));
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
            state_store: ArcSwapOption::empty(),
            retained_budget,
            commit_pause: OnceLock::new(),
        }))
    }

    /// Return the logical retained-state budget handle shared by this channel.
    pub(crate) fn retained_budget(&self) -> &Arc<ChannelRetainedBudget> {
        &self.retained_budget
    }

    /// Bind the authoritative [`ChannelStateStore`] when this activation is installed.
    pub(crate) fn bind_state_store(&self, store: Arc<ChannelStateStore>) {
        let session = self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if session.active && !session.revoked && session.phase.is_connected() {
            store
                .connected_source
                .store(Some(Arc::new(IngressGeneration {
                    config_epoch: self.config_epoch,
                    session_epoch: session.session_epoch,
                })));
        }
        self.state_store.store(Some(store));
    }

    /// Preserve the physical connection epoch and fence all ingress while the installed
    /// slot directory advances to a new activation generation.
    pub(super) fn publish_read_extension(
        &self,
        expected: IngressGeneration,
        publish: impl FnOnce(&Arc<ChannelStateStore>) -> NGResult<Arc<ChannelStateStore>>,
    ) -> NGResult<()> {
        let session = self
            .session
            .lock()
            .map_err(|_| NGError::ServiceUnavailable)?;
        self.check_session_generation(&session, expected)
            .map_err(|_| NGError::ConfigurationConflict("input association has changed".into()))?;
        if !session.phase.is_connected() {
            return Err(NGError::ServiceUnavailable);
        }
        let old = self
            .require_state_store()
            .map_err(|_| NGError::ServiceUnavailable)?;
        let next = publish(&old)?;
        self.state_store.store(Some(next));
        old.connected_source.store(None);
        drop(session);
        self.bus.notify_lifecycle();
        self.notify();
        Ok(())
    }

    /// Drop the bound [`ChannelStateStore`] immediately upon channel removal or replacement.
    pub(crate) fn retire_state_store(&self) {
        if let Some(store) = self.state_store.swap(None) {
            store.connected_source.store(None);
        }
    }

    /// Load the latest committed immutable state version without locking.
    pub(crate) fn load_state_full(&self) -> Option<Arc<DefaultStateVersion>> {
        self.state_store
            .load()
            .as_ref()
            .map(|store| store.load_full())
    }

    /// Borrow the active [`ChannelStateStore`] handle if this channel is installed.
    pub(crate) fn require_state_store(&self) -> Result<Arc<ChannelStateStore>, IngressError> {
        self.state_store.load_full().ok_or(IngressError::Inactive)
    }

    /// Read the active channel retained-state quota without waiting behind writers.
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

    /// Update the session fence and authoritative lifecycle as one serialized transition.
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
        if changed {
            if let Some(store) = self.state_store.load().as_ref() {
                store
                    .connected_source
                    .store((phase.is_connected() && session.active).then(|| {
                        Arc::new(IngressGeneration {
                            config_epoch: self.config_epoch,
                            session_epoch: session.session_epoch,
                        })
                    }));
            }
        }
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
                self.mark_freshness(freshness)?;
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
        metrics.record_southward_device_activity(activated, deactivated);
        Ok(())
    }

    /// Permanently revoke a configuration binding before replacing its topology.
    pub(crate) fn revoke(&self, metrics: &NGMetricsHub) -> Result<bool, IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        session.revoked = true;
        session.active = false;
        if let Some(store) = self.state_store.load().as_ref() {
            store.connected_source.store(None);
        }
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
        self.mark_freshness(Freshness::Recovering)?;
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

    /// Check whether this channel ingress generation has been permanently revoked.
    pub(crate) fn is_revoked(&self) -> Result<bool, IngressError> {
        self.session
            .lock()
            .map(|session| session.revoked)
            .map_err(|_| IngressError::Unavailable)
    }

    /// Record confirmed driver stop-and-join completion.
    pub(crate) fn confirm_shutdown(&self) -> Result<(), IngressError> {
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if !session.revoked {
            return Err(IngressError::Inactive);
        }
        session.shutdown_confirmed = true;
        Ok(())
    }

    /// Return whether revocation and driver shutdown have both completed.
    pub(crate) fn shutdown_confirmed(&self) -> Result<bool, IngressError> {
        self.session
            .lock()
            .map(|session| session.revoked && session.shutdown_confirmed)
            .map_err(|_| IngressError::Unavailable)
    }

    /// Record terminal activation failure for a revoked generation.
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
        let result = self.mark_freshness(Freshness::Stale);
        drop(session);
        self.notify();
        result
    }

    fn mark_freshness(&self, freshness: Freshness) -> Result<(), IngressError> {
        let Some(store) = self.state_store.load_full() else {
            return Ok(());
        };
        let _ = store.apply_freshness_where(freshness, Utc::now(), |_| true)?;
        Ok(())
    }

    fn mark_rejected_observations_stale(
        &self,
        store: &ChannelStateStore,
        generation: IngressGeneration,
        data: SampleEnvelope<'_>,
    ) -> Result<(usize, usize), IngressError> {
        let Some(observations) = data.observations else {
            return Ok((0, 0));
        };
        let current = store.load_full();
        let mut target_slots = Vec::new();
        let mut known_lost = 0usize;

        for (scope, incoming_slice) in observations.scoped() {
            for incoming in incoming_slice {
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
                let Some(meta) = current.topology.point_by_id(incoming.point_id) else {
                    continue;
                };
                if meta.device_id != data.device_id
                    || meta.channel_id != self.channel_id
                    || meta.point_key.as_ref() != incoming.point_key.as_ref()
                    || (meta.point_type == DataPointType::Telemetry)
                        != (scope == SnapshotScope::Telemetry)
                {
                    continue;
                }
                let Some(slot) = current.tree.get(meta.local_slot) else {
                    continue;
                };
                if slot.flags.scope() != scope
                    || slot.origin_epochs.config_option() != Some(generation.config_epoch)
                    || slot.origin_epochs.session_option() != Some(generation.session_epoch)
                    || slot.origin_epochs.source_option() != incoming.origin.source_epoch
                    || slot.source_id() != incoming.origin.source_id.as_deref()
                {
                    continue;
                }
                known_lost += 1;
                target_slots.push(meta.local_slot);
            }
        }
        let changed = store.mark_slots_stale(&target_slots, Utc::now(), |_| true)?;
        if changed != 0 {
            self.bus.notify();
        }
        Ok((known_lost, changed))
    }

    fn mark_rejected_patches_stale(
        &self,
        store: &ChannelStateStore,
        generation: IngressGeneration,
        patches: &[PointPatch],
    ) -> Result<(), IngressError> {
        let current = store.load_full();
        let mut target_slots = Vec::new();
        let mut lost_devices = Vec::new();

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
            let Some(meta) = current.topology.point_by_id(patch.point_id) else {
                continue;
            };
            if meta.channel_id != self.channel_id
                || meta.device_id != patch.device_id
                || meta.point_key.as_ref() != patch.point_key.as_ref()
            {
                continue;
            }
            let Some(slot) = current.tree.get(meta.local_slot) else {
                continue;
            };
            if slot.origin_epochs.config_option() != patch.origin.config_epoch
                || slot.origin_epochs.session_option() != patch.origin.session_epoch
                || slot.origin_epochs.source_option() != patch.origin.source_epoch
                || slot.source_id() != patch.origin.source_id.as_deref()
            {
                continue;
            }
            target_slots.push(meta.local_slot);
            lost_devices.push(patch.device_id);
        }
        let changed = store.mark_slots_stale(&target_slots, Utc::now(), |_| true)?;
        for device_id in lost_devices {
            self.prom.note_report_drop(device_id);
        }
        if changed != 0 {
            self.bus.notify();
        }
        Ok(())
    }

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
        let store = self
            .require_state_store()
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
            let result = self.admit_batches(&runtime, &store, generation, data, deadline, work);
            if matches!(
                &result,
                Err(IngressError::BudgetExceeded { .. }
                    | IngressError::TypeMismatch { .. }
                    | IngressError::AdmissionExpired)
            ) {
                for envelope in data.iter() {
                    let device_id = envelope.device_id;
                    match self.mark_rejected_observations_stale(&store, generation, envelope) {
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
                            tracing::error!(
                                channel_id = self.channel_id,
                                %error,
                                "Unable to invalidate rejected observation freshness"
                            );
                        }
                    }
                }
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
        let store = self
            .require_state_store()
            .inspect_err(|_| self.prom.record_report_fail())?;
        let mut session = self.session.lock().map_err(|_| {
            self.prom.record_report_fail();
            IngressError::Unavailable
        })?;
        let result = (|| {
            self.check_session_generation(&session, generation)?;
            if patches.is_empty() {
                return Err(IngressError::InvalidSample {
                    point_id: 0,
                    reason: "partial observation batch is empty",
                });
            }
            let prepared =
                match PreparedBatches::from_patches(self, &runtime, &store, generation, patches) {
                    Ok(prepared) => prepared,
                    Err(failure) => {
                        if failure.invalidate {
                            self.mark_rejected_patches_stale(&store, generation, patches)?;
                        }
                        return Err(failure.cause);
                    }
                };
            let result = self
                .commit_batches(
                    &runtime,
                    &store,
                    prepared,
                    PublicationAuthority::Push(None),
                    #[cfg(ng_measurement)]
                    None,
                )
                .map(|accepted| accepted.receipt);
            if matches!(
                &result,
                Err(IngressError::BudgetExceeded { .. }
                    | IngressError::TypeMismatch { .. }
                    | IngressError::InvalidSample { .. })
            ) {
                self.mark_rejected_patches_stale(&store, generation, patches)?;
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
        store: &ChannelStateStore,
        generation: IngressGeneration,
        data: BatchSource<'_>,
        deadline: Option<Instant>,
        work: Option<&mut IngressWork>,
    ) -> Result<TimedIngressReceipt, IngressError> {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(IngressError::AdmissionExpired);
        }
        let prepared = PreparedBatches::new(
            self,
            runtime,
            store,
            generation,
            BatchInput::Observations(data),
            work,
        )?;
        self.commit_batches(
            runtime,
            store,
            prepared,
            PublicationAuthority::Push(deadline),
            #[cfg(ng_measurement)]
            None,
        )
    }

    fn commit_batches(
        &self,
        runtime: &SouthwardRuntime,
        store: &ChannelStateStore,
        batches: PreparedBatches<'_>,
        authority: PublicationAuthority<'_>,
        #[cfg(ng_measurement)] observation: Option<&mut DirtyBatch>,
    ) -> Result<TimedIngressReceipt, IngressError> {
        let mut admitted_at = Instant::now();
        let pause = self.commit_pause.get();
        #[cfg(ng_measurement)]
        let record_changes = observation.is_some();
        let updates = batches.updates;
        let commit_receipt = store.commit_updates(
            &runtime.retained_state_quota,
            updates,
            || {
                admitted_at = Instant::now();
                authority.admit(admitted_at)?;
                if let Some(pause) = pause {
                    pause.enter_once();
                }
                Ok(())
            },
            #[cfg(ng_measurement)]
            record_changes,
        )?;
        #[cfg(ng_measurement)]
        if let Some(observer) = observation {
            for change in commit_receipt.changes {
                observer.changed(change.point_id, change.uint16_value);
            }
        }
        Ok(TimedIngressReceipt {
            receipt: IngressReceipt {
                accepted_samples: commit_receipt.accepted_samples,
                changed_samples: commit_receipt.changed_samples,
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
        let _runtime = self.runtime.upgrade().ok_or(IngressError::Unavailable)?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if generation.session_epoch == 0 || generation.session_epoch > session.session_epoch {
            return Err(IngressError::ObsoleteGeneration);
        }
        if generation.session_epoch == session.session_epoch {
            session.active = false;
            if let Some(store) = self.state_store.load().as_ref() {
                store.connected_source.store(None);
            }
            session.collections.clear();
        }
        if let Some(store) = self.state_store.load_full() {
            let _ = store.apply_freshness_where(Freshness::Stale, Utc::now(), |view| {
                view.slot.origin_epochs.config_option() == Some(generation.config_epoch)
                    && view.slot.origin_epochs.session_option() == Some(generation.session_epoch)
                    && matches!(
                        view.slot.flags.freshness(),
                        Freshness::Current | Freshness::Recovering
                    )
            })?;
        }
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

fn validate_sample(
    sample: &PointSample,
    meta: &PointStaticMeta,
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
        !value.validate_datatype(meta.logical_data_type)
            || sample.value_type != Some(value.data_type())
    }) || sample
        .value_type
        .is_some_and(|value_type| value_type != meta.logical_data_type)
    {
        return Err(IngressError::TypeMismatch {
            point_id: sample.point_id,
        });
    }
    let reason = if sample.point_key.as_ref() != meta.point_key.as_ref() {
        Some("point key differs from configuration")
    } else if meta.point_type != category {
        Some("sample envelope has the wrong point category")
    } else if scope != meta.fixed_scope {
        Some("sample envelope has the wrong attribute scope")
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

pub(crate) fn sample_bytes(sample: &PointSample) -> usize {
    let value = match &sample.value {
        Some(NGValue::String(value)) => value.len(),
        Some(NGValue::Binary(value)) => value.len(),
        _ => 0,
    };
    size_of::<SlotState>()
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
