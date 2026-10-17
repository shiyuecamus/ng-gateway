//! Authoritative, generation-fenced admission of southward point state.

pub(crate) mod collection;

use super::{
    bus::SouthwardDataBus,
    internal::snapshot_now_ms,
    snapshot_cache::{SampleRejection, SnapshotScope},
    DeviceDataSnapshot, PointSnapshotEntry, SouthwardRuntime,
};
use bytes::Bytes;
use chrono::Utc;
use ng_gateway_common::metrics::southward::SouthwardChannelMetricHandles;
use ng_gateway_sdk::ingress::SourceTimeUpdate;
use ng_gateway_sdk::sample::time::SourceTimeStatus;
use ng_gateway_sdk::{
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    northward::{
        model::{AttributeData, PointMeta, TelemetryData},
        NorthwardData,
    },
    sample::{Freshness, PointSample, RawQuality, SampleUpdateKind},
    southward::types::{DataPointType, DeviceState},
    supervision::state::{ConnectionState, Phase},
    value::NGValue,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    mem::size_of,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, Weak,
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
    channel: Arc<AtomicUsize>,
}

impl SampleAllocation {
    fn transfer_to(&mut self, channel: &Arc<AtomicUsize>) {
        if !Arc::ptr_eq(&self.channel, channel) {
            self.channel.fetch_sub(self.bytes, Ordering::AcqRel);
        }
        self.bytes = 0;
    }
}

impl Drop for SampleAllocation {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.global.fetch_sub(self.bytes, Ordering::AcqRel);
            self.channel.fetch_sub(self.bytes, Ordering::AcqRel);
        }
    }
}

struct BatchReservation {
    global: Arc<AtomicUsize>,
    channel: Arc<AtomicUsize>,
    global_increase: usize,
    global_decrease: usize,
    channel_increase: usize,
    channel_decrease: usize,
}

impl BatchReservation {
    fn new(
        global: Arc<AtomicUsize>,
        channel: Arc<AtomicUsize>,
        old_global: usize,
        old_channel: usize,
        new: usize,
        global_limit: usize,
        channel_limit: usize,
    ) -> Result<Self, IngressError> {
        let global_increase = new.saturating_sub(old_global);
        let channel_increase = new.saturating_sub(old_channel);
        reserve_bytes(&global, global_increase, global_limit, "gateway")?;
        if let Err(error) = reserve_bytes(&channel, channel_increase, channel_limit, "channel") {
            global.fetch_sub(global_increase, Ordering::AcqRel);
            return Err(error);
        }
        Ok(Self {
            global,
            channel,
            global_increase,
            global_decrease: old_global.saturating_sub(new),
            channel_increase,
            channel_decrease: old_channel.saturating_sub(new),
        })
    }

    fn commit(mut self) {
        if self.global_decrease != 0 {
            self.global
                .fetch_sub(self.global_decrease, Ordering::AcqRel);
        }
        if self.channel_decrease != 0 {
            self.channel
                .fetch_sub(self.channel_decrease, Ordering::AcqRel);
        }
        self.global_increase = 0;
        self.channel_increase = 0;
    }
}

impl Drop for BatchReservation {
    fn drop(&mut self) {
        if self.global_increase != 0 {
            self.global
                .fetch_sub(self.global_increase, Ordering::AcqRel);
        }
        if self.channel_increase != 0 {
            self.channel
                .fetch_sub(self.channel_increase, Ordering::AcqRel);
        }
    }
}

fn reserve_bytes(
    counter: &AtomicUsize,
    bytes: usize,
    limit: usize,
    scope: &'static str,
) -> Result<(), IngressError> {
    if bytes == 0 {
        return Ok(());
    }
    counter
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            current.checked_add(bytes).filter(|next| *next <= limit)
        })
        .map(|_| ())
        .map_err(|_| IngressError::BudgetExceeded { scope, limit })
}

#[derive(Debug)]
struct SessionFence {
    session_epoch: u64,
    active: bool,
    revoked: bool,
    shutdown_confirmed: bool,
    phase: Phase,
    next_collection: u64,
    collections: HashMap<i32, u64>,
}

struct PreparedBatch {
    device_id: i32,
    device_name: String,
    staged: Vec<(SnapshotScope, super::PointSnapshotEntry, usize)>,
    old_bytes: usize,
    old_channel_bytes: usize,
    new_bytes: usize,
    changed_samples: usize,
}

/// Host capability bound to exactly one channel configuration instance.
pub(crate) struct ChannelSampleIngress {
    runtime: Weak<SouthwardRuntime>,
    bus: Arc<SouthwardDataBus>,
    prom: Arc<SouthwardChannelMetricHandles>,
    channel_id: i32,
    config_epoch: u64,
    session: Mutex<SessionFence>,
    pub(crate) snapshot_group_gate: parking_lot::RwLock<()>,
    retained_bytes: Arc<AtomicUsize>,
    #[cfg(test)]
    pub(crate) commit_pause: Mutex<Option<Arc<CommitPause>>>,
}

#[cfg(test)]
pub(crate) struct CommitPause {
    pub entered: std::sync::Barrier,
    pub release: std::sync::Barrier,
}

impl fmt::Debug for ChannelSampleIngress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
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
        let retained_bytes = runtime
            .index
            .channels
            .get(&channel_id)
            .map(|channel| Arc::clone(&channel.ingress.retained_bytes))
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
            .unwrap_or_else(|| Arc::new(AtomicUsize::new(0)));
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
                collections: HashMap::new(),
            }),
            snapshot_group_gate: parking_lot::RwLock::new(()),
            retained_bytes,
            #[cfg(test)]
            commit_pause: Mutex::new(None),
        }))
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
    pub(crate) fn on_state(&self, state: &ConnectionState) -> Result<(), IngressError> {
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
        for device_id in runtime.index.channel_device_ids(self.channel_id) {
            if let Some(mut device) = runtime.index.devices.get_mut(&device_id) {
                device.state = if phase == Phase::Connected
                    && device.status == ng_gateway_sdk::southward::types::Status::Enabled
                {
                    DeviceState::Active
                } else {
                    DeviceState::Inactive
                };
            }
        }
        Ok(())
    }

    /// Permanently revoke a configuration binding before replacing its topology.
    /// Returning true means its authoritative phase was Connected before revoke.
    pub(crate) fn revoke(&self) -> Result<bool, IngressError> {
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
            let connected = channel.is_connected();
            channel.state = ConnectionState::arc_now(Phase::Reconnecting, 0);
            connected
        };
        self.mark_freshness(&runtime, Freshness::Recovering)?;
        for device_id in runtime.index.channel_device_ids(self.channel_id) {
            if let Some(mut device) = runtime.index.devices.get_mut(&device_id) {
                device.state = DeviceState::Inactive;
            }
        }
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

    pub(crate) fn mark_stale(&self) -> Result<(), IngressError> {
        let runtime = self.runtime()?;
        let session_guard = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        let result = self.mark_freshness(&runtime, Freshness::Stale);
        drop(session_guard);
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
        data: &NorthwardData,
    ) -> Result<(usize, usize), IngressError> {
        let device_id = data.device_id();
        let Some(mut snapshot) = runtime.device_snapshots.get_mut(&device_id) else {
            return Ok((0, 0));
        };
        let groups: [(SnapshotScope, &[PointSample]); 4] = match data {
            NorthwardData::Telemetry(data) => [
                (SnapshotScope::Telemetry, &data.values),
                (SnapshotScope::ClientAttribute, &[]),
                (SnapshotScope::SharedAttribute, &[]),
                (SnapshotScope::ServerAttribute, &[]),
            ],
            NorthwardData::Attributes(data) => [
                (SnapshotScope::Telemetry, &[]),
                (SnapshotScope::ClientAttribute, &data.client_attributes),
                (SnapshotScope::SharedAttribute, &data.shared_attributes),
                (SnapshotScope::ServerAttribute, &data.server_attributes),
            ],
            _ => return Ok((0, 0)),
        };
        let now = Utc::now();
        let mut changed = 0;
        let mut known_lost = 0;
        for (scope, incoming) in groups {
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
                            && entry.meta.point_key == incoming.point_key
                            && (entry.meta.point_type == DataPointType::Telemetry)
                                == (scope == SnapshotScope::Telemetry)
                    });
                if !registered {
                    continue;
                }
                let Some(entry) = entries_for(&mut snapshot, scope).get_mut(&incoming.point_id)
                else {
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

    /// Lifecycle changes and admissions share the same session guard, so a
    /// detached producer cannot restore Current after the host marks it stale.
    fn accept_inner(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Option<Instant>,
    ) -> Result<TimedIngressReceipt, IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
        if session.revoked
            || generation.config_epoch != self.config_epoch
            || generation.session_epoch != session.session_epoch
        {
            return Err(IngressError::ObsoleteGeneration);
        }
        if !session.active {
            return Err(IngressError::Inactive);
        }
        if data.is_empty() {
            return Err(IngressError::InvalidSample {
                point_id: 0,
                reason: "ingress observation batch is empty",
            });
        }
        let result = self.admit_batches(&runtime, generation, data, deadline);
        if matches!(
            &result,
            Err(IngressError::BudgetExceeded { .. }
                | IngressError::TypeMismatch { .. }
                | IngressError::AdmissionExpired)
        ) {
            let publication_guard = (data.len() > 1).then(|| self.snapshot_group_gate.write());
            for envelope in data {
                match self.mark_rejected_observations_stale(&runtime, generation, envelope) {
                    Ok((known_lost, changed)) => {
                        if known_lost != 0 {
                            self.prom.record_device_report_dropped(
                                envelope.device_id(),
                                Utc::now().timestamp_millis().max(0) as u64,
                            );
                        }
                        if changed != 0 {
                            tracing::warn!(
                                channel_id = self.channel_id,
                                device_id = envelope.device_id(),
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
            for envelope in data {
                for group in sample_groups(envelope)? {
                    for sample in group {
                        session.collections.remove(&sample.point_id);
                    }
                }
            }
        }
        result
    }

    fn accept_patches_inner(
        &self,
        generation: IngressGeneration,
        patches: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError> {
        let runtime = self.runtime()?;
        let mut session = self.session.lock().map_err(|_| IngressError::Unavailable)?;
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
        if patches.len() > runtime.index.point_entries_by_id.len() {
            self.mark_freshness(&runtime, Freshness::Stale)?;
            self.bus.notify();
            return Err(IngressError::BudgetExceeded {
                scope: "partial observation batch",
                limit: runtime.pending_ingress_budget.limit(),
            });
        }
        let Some(patch_bytes) = patches.len().checked_mul(size_of::<PointPatch>()) else {
            self.mark_freshness(&runtime, Freshness::Stale)?;
            self.bus.notify();
            return Err(IngressError::BudgetExceeded {
                scope: "pending ingress bytes",
                limit: runtime.pending_ingress_budget.limit(),
            });
        };
        let Some(mut staging) = runtime.pending_ingress_budget.reserve(patch_bytes) else {
            self.mark_freshness(&runtime, Freshness::Stale)?;
            self.bus.notify();
            return Err(IngressError::BudgetExceeded {
                scope: "pending ingress bytes",
                limit: runtime.pending_ingress_budget.limit(),
            });
        };
        let mut unique = HashSet::new();
        if unique.try_reserve(patches.len()).is_err() {
            self.mark_freshness(&runtime, Freshness::Stale)?;
            self.bus.notify();
            return Err(IngressError::Unavailable);
        }
        let mut groups = BTreeMap::<i32, (Vec<PointSample>, Vec<PointSample>)>::new();
        for patch in patches {
            if !unique.insert(patch.point_id) {
                return Err(IngressError::InvalidSample {
                    point_id: patch.point_id,
                    reason: "duplicate point in partial observation batch",
                });
            }
            if patch.value.is_none()
                && patch.source_quality.is_none()
                && patch.source_time.is_none()
            {
                return Err(IngressError::InvalidSample {
                    point_id: patch.point_id,
                    reason: "partial observation carries no source field",
                });
            }
            let meta = runtime
                .index
                .point_entries_by_id
                .get(&patch.point_id)
                .map(|entry| Arc::clone(&entry.meta))
                .ok_or(IngressError::UnregisteredPoint {
                    point_id: patch.point_id,
                })?;
            if meta.channel_id != self.channel_id
                || meta.device_id != patch.device_id
                || meta.point_key != patch.point_key
            {
                return Err(IngressError::InvalidSample {
                    point_id: patch.point_id,
                    reason: "partial observation differs from registered point",
                });
            }
            if patch.origin.config_epoch != Some(generation.config_epoch)
                || patch.origin.session_epoch != Some(generation.session_epoch)
                || patch.origin.source_id.is_none()
                || patch.origin.source_epoch.is_none()
            {
                return Err(IngressError::ObsoleteGeneration);
            }
            let snapshot = runtime.device_snapshots.get(&patch.device_id);
            let current = snapshot
                .as_ref()
                .and_then(|snapshot| find_entry(snapshot.value(), patch.point_id))
                .ok_or(IngressError::MissingBaseline {
                    point_id: patch.point_id,
                })?;
            if current.sample.freshness != Freshness::Current
                || current.sample.value.is_none()
                || current.sample.origin != patch.origin
            {
                return Err(IngressError::MissingBaseline {
                    point_id: patch.point_id,
                });
            }
            let mut sample = current.sample.clone();
            drop(snapshot);
            if patch
                .value
                .as_ref()
                .is_some_and(|value| !sample.has_same_value(Some(value)))
                && patch.source_time.is_none()
            {
                sample.source_time = None;
                sample.time_quality = None;
                sample.source_time_status = SourceTimeStatus::NotProvided;
            }
            if let Some(value) = &patch.value {
                sample.value_type = Some(value.data_type());
                sample.value = Some(value.clone());
            }
            if let Some(quality) = &patch.source_quality {
                sample.source_quality = quality.clone();
            }
            if let Some(update) = &patch.source_time {
                match update {
                    SourceTimeUpdate::Provided(source) => {
                        sample.source_time = Some(source.time);
                        sample.source_time_status = SourceTimeStatus::Provided;
                        sample.time_quality = source.quality.clone();
                    }
                    SourceTimeUpdate::Unavailable(status) => {
                        sample.source_time = None;
                        sample.source_time_status = *status;
                        sample.time_quality = None;
                    }
                }
            }
            sample.protocol_time = patch.protocol_time;
            sample.received_time = Some(patch.received_time);
            sample.state_changed_at = patch.received_time;
            sample.update_kind = SampleUpdateKind::Observation;
            let bytes = sample_bytes(&sample);
            if bytes > runtime.snapshot_gc.cfg.ingress_max_sample_bytes() {
                self.mark_freshness(&runtime, Freshness::Stale)?;
                self.bus.notify();
                return Err(IngressError::BudgetExceeded {
                    scope: "sample",
                    limit: runtime.snapshot_gc.cfg.ingress_max_sample_bytes(),
                });
            }
            if !staging.grow(bytes) {
                self.mark_freshness(&runtime, Freshness::Stale)?;
                self.bus.notify();
                return Err(IngressError::BudgetExceeded {
                    scope: "pending ingress bytes",
                    limit: runtime.pending_ingress_budget.limit(),
                });
            }
            let scope = if meta.point_type == DataPointType::Telemetry {
                SnapshotScope::Telemetry
            } else {
                SnapshotScope::ClientAttribute
            };
            let group = groups.entry(patch.device_id).or_default();
            if scope == SnapshotScope::Telemetry {
                group.0.push(sample);
            } else {
                group.1.push(sample);
            }
        }
        let mut envelopes = Vec::with_capacity(groups.len().saturating_mul(2));
        for (device_id, (telemetry, attributes)) in groups {
            if !telemetry.is_empty() {
                let timestamp = telemetry
                    .iter()
                    .filter_map(|sample| sample.received_time)
                    .max()
                    .ok_or(IngressError::InvalidSample {
                        point_id: 0,
                        reason: "partial telemetry lacks receipt time",
                    })?;
                envelopes.push(NorthwardData::Telemetry(TelemetryData::new_with_ts(
                    device_id,
                    String::new(),
                    timestamp,
                    telemetry,
                )));
            }
            if !attributes.is_empty() {
                let timestamp = attributes
                    .iter()
                    .filter_map(|sample| sample.received_time)
                    .max()
                    .ok_or(IngressError::InvalidSample {
                        point_id: 0,
                        reason: "partial attributes lack receipt time",
                    })?;
                envelopes.push(NorthwardData::Attributes(AttributeData {
                    device_id,
                    device_name: String::new(),
                    timestamp,
                    client_attributes: attributes,
                    shared_attributes: Vec::new(),
                    server_attributes: Vec::new(),
                }));
            }
        }
        let result = self
            .admit_batches(&runtime, generation, &envelopes, None)
            .map(|accepted| accepted.receipt);
        if matches!(
            &result,
            Err(IngressError::BudgetExceeded { .. }
                | IngressError::TypeMismatch { .. }
                | IngressError::InvalidSample { .. })
        ) {
            let publication_guard = (envelopes.len() > 1).then(|| self.snapshot_group_gate.write());
            for envelope in &envelopes {
                if let Err(error) =
                    self.mark_rejected_observations_stale(&runtime, generation, envelope)
                {
                    tracing::error!(channel_id = self.channel_id, %error, "Unable to invalidate rejected partial observations");
                }
            }
            drop(publication_guard);
        }
        if result.is_ok() {
            for patch in patches {
                session.collections.remove(&patch.point_id);
            }
        }
        result
    }

    fn prepare_batch(
        &self,
        runtime: &SouthwardRuntime,
        generation: IngressGeneration,
        data: &NorthwardData,
    ) -> Result<PreparedBatch, IngressError> {
        let device_id = data.device_id();
        let device_name = runtime
            .index
            .devices
            .get(&device_id)
            .filter(|device| {
                device.config.channel_id() == self.channel_id
                    && device.status == ng_gateway_sdk::southward::types::Status::Enabled
            })
            .map(|device| device.config.device_name().to_string())
            .ok_or(IngressError::UnregisteredDevice { device_id })?;
        let sample_count = match data {
            NorthwardData::Telemetry(data) => data.values.len(),
            NorthwardData::Attributes(data) => data
                .client_attributes
                .len()
                .checked_add(data.shared_attributes.len())
                .and_then(|count| count.checked_add(data.server_attributes.len()))
                .ok_or(IngressError::RevisionExhausted)?,
            _ => return Err(IngressError::UnsupportedEnvelope),
        };
        let configured = runtime
            .index
            .device_points_slice(device_id)
            .map(|points| points.len())
            .unwrap_or(0);
        if sample_count > configured {
            return Err(IngressError::InvalidSample {
                point_id: 0,
                reason: "batch exceeds configured point count",
            });
        }
        let mut input = Vec::with_capacity(sample_count);
        match data {
            NorthwardData::Telemetry(data) => input.extend(
                data.values
                    .iter()
                    .map(|sample| (SnapshotScope::Telemetry, sample)),
            ),
            NorthwardData::Attributes(data) => {
                input.extend(
                    data.client_attributes
                        .iter()
                        .map(|sample| (SnapshotScope::ClientAttribute, sample)),
                );
                input.extend(
                    data.shared_attributes
                        .iter()
                        .map(|sample| (SnapshotScope::SharedAttribute, sample)),
                );
                input.extend(
                    data.server_attributes
                        .iter()
                        .map(|sample| (SnapshotScope::ServerAttribute, sample)),
                );
            }
            _ => return Err(IngressError::UnsupportedEnvelope),
        }
        let mut unique = HashSet::with_capacity(input.len());
        let mut prepared = Vec::with_capacity(input.len());
        for (scope, sample) in input {
            if !unique.insert(sample.point_id) {
                return Err(IngressError::InvalidSample {
                    point_id: sample.point_id,
                    reason: "duplicate point in batch",
                });
            }
            let meta = runtime
                .index
                .point_entries_by_id
                .get(&sample.point_id)
                .map(|entry| Arc::clone(&entry.meta))
                .ok_or(IngressError::UnregisteredPoint {
                    point_id: sample.point_id,
                })?;
            validate_sample(sample, &meta, self.channel_id, device_id, scope, generation)?;
            let bytes = sample_bytes(sample);
            let max_sample = runtime.snapshot_gc.cfg.ingress_max_sample_bytes();
            if bytes > max_sample {
                return Err(IngressError::BudgetExceeded {
                    scope: "sample",
                    limit: max_sample,
                });
            }
            prepared.push((scope, sample, meta, bytes));
        }
        let snapshot = runtime.device_snapshots.get(&device_id);
        // Revalidate topology under the snapshot guard. A concurrent removal
        // subsequently prunes this same guard, so it cannot resurrect a point.
        for (_, sample, meta, _) in &prepared {
            let current = runtime
                .index
                .point_entries_by_id
                .get(&sample.point_id)
                .is_some_and(|entry| Arc::ptr_eq(&entry.meta, meta));
            if !current {
                return Err(IngressError::UnregisteredPoint {
                    point_id: sample.point_id,
                });
            }
        }
        let mut staged = Vec::with_capacity(prepared.len());
        let mut old_bytes = 0usize;
        let mut old_channel_bytes = 0usize;
        let mut new_bytes = 0usize;
        let mut changed_samples = 0;
        for (scope, sample, meta, _) in prepared {
            let mut sample = sample.clone();
            sample.point_key = Arc::clone(&meta.point_key);
            sample.origin.config_epoch = Some(generation.config_epoch);
            sample.origin.session_epoch = Some(generation.session_epoch);
            let current = snapshot
                .as_ref()
                .and_then(|snapshot| find_entry(snapshot.value(), sample.point_id));
            if let Some(entry) = current {
                if let Some(allocation) = &entry.allocation {
                    if Arc::ptr_eq(&allocation.channel, &self.retained_bytes) {
                        old_channel_bytes = old_channel_bytes
                            .checked_add(allocation.bytes)
                            .ok_or(IngressError::RevisionExhausted)?;
                    }
                }
                old_bytes = old_bytes
                    .checked_add(
                        entry
                            .allocation
                            .as_ref()
                            .map_or(0, |allocation| allocation.bytes),
                    )
                    .ok_or(IngressError::RevisionExhausted)?;
            }
            let mut next = current
                .cloned()
                .unwrap_or_else(|| PointSnapshotEntry::new(sample.clone(), snapshot_now_ms()));
            let changed = if current.is_some() {
                next.apply(&sample, snapshot_now_ms())
                    .map_err(map_rejection)?
            } else {
                true
            };
            changed_samples += usize::from(changed);
            // Freshness updates retain the current value and source evidence;
            // charge what will actually be retained, not the incoming envelope.
            let bytes = sample_bytes(&next.sample);
            new_bytes = new_bytes
                .checked_add(bytes)
                .ok_or(IngressError::RevisionExhausted)?;
            if new_bytes > runtime.snapshot_gc.cfg.ingress_max_channel_bytes() {
                return Err(IngressError::BudgetExceeded {
                    scope: "channel",
                    limit: runtime.snapshot_gc.cfg.ingress_max_channel_bytes(),
                });
            }
            staged.push((scope, next, bytes));
        }
        Ok(PreparedBatch {
            device_id,
            device_name,
            staged,
            old_bytes,
            old_channel_bytes,
            new_bytes,
            changed_samples,
        })
    }

    /// Validate and reserve the entire bounded group before committing any values.
    /// The caller holds the channel session guard across preparation and commit.
    fn prepare_batches(
        &self,
        runtime: &SouthwardRuntime,
        generation: IngressGeneration,
        data: &[NorthwardData],
    ) -> Result<Vec<PreparedBatch>, IngressError> {
        let mut batches = Vec::with_capacity(data.len());
        let mut unique = HashSet::new();
        for data in data {
            let batch = self.prepare_batch(runtime, generation, data)?;
            for (_, entry, _) in &batch.staged {
                if !unique.insert(entry.sample.point_id) {
                    return Err(IngressError::InvalidSample {
                        point_id: entry.sample.point_id,
                        reason: "duplicate point across collection envelopes",
                    });
                }
            }
            batches.push(batch);
        }
        Ok(batches)
    }

    fn admit_batches(
        &self,
        runtime: &SouthwardRuntime,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Option<Instant>,
    ) -> Result<TimedIngressReceipt, IngressError> {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(IngressError::AdmissionExpired);
        }
        self.commit_batches(
            runtime,
            self.prepare_batches(runtime, generation, data)?,
            deadline,
        )
    }

    fn commit_batches(
        &self,
        runtime: &SouthwardRuntime,
        batches: Vec<PreparedBatch>,
        deadline: Option<Instant>,
    ) -> Result<TimedIngressReceipt, IngressError> {
        let publication_guard =
            (deadline.is_some() || batches.len() > 1).then(|| self.snapshot_group_gate.write());
        let mut old_bytes = 0usize;
        let mut old_channel_bytes = 0usize;
        let mut new_bytes = 0usize;
        let mut accepted_samples = 0usize;
        let mut changed_samples = 0usize;
        for batch in &batches {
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
            Arc::clone(&runtime.ingress_bytes),
            Arc::clone(&self.retained_bytes),
            old_bytes,
            old_channel_bytes,
            new_bytes,
            runtime.snapshot_gc.cfg.ingress_max_state_bytes(),
            runtime.snapshot_gc.cfg.ingress_max_channel_bytes(),
        )?;
        let now = Utc::now();
        #[cfg(test)]
        let mut first_batch = true;
        #[cfg(test)]
        let commit_pause = self
            .commit_pause
            .lock()
            .map_err(|_| IngressError::Unavailable)?
            .clone();
        // No fallible operation follows this instant while the publication
        // gate is held. Readers therefore see either the old state or the
        // entire accepted state, even if the caller resumes after the deadline.
        let admitted_at = Instant::now();
        if deadline.is_some_and(|deadline| admitted_at >= deadline) {
            return Err(IngressError::AdmissionExpired);
        }
        for batch in batches {
            let mut snapshot = runtime
                .device_snapshots
                .entry(batch.device_id)
                .or_insert_with(|| {
                    DeviceDataSnapshot::new(batch.device_id, &batch.device_name, now)
                });
            let snapshot = snapshot.value_mut();
            let has_samples = !batch.staged.is_empty();
            for (scope, mut entry, bytes) in batch.staged {
                if entry.sample.update_kind == SampleUpdateKind::Observation {
                    if let Some(NGValue::Binary(value)) = &mut entry.sample.value {
                        *value = Bytes::copy_from_slice(value);
                    }
                }
                let point_id = entry.sample.point_id;
                let mut previous_revision = None;
                for entries in [
                    &mut snapshot.telemetry,
                    &mut snapshot.client_attributes,
                    &mut snapshot.shared_attributes,
                    &mut snapshot.server_attributes,
                ] {
                    if let Some(mut old) = entries.remove(&point_id) {
                        previous_revision = Some(old.revision);
                        if let Some(allocation) = &mut old.allocation {
                            allocation.transfer_to(&self.retained_bytes);
                        }
                    }
                }
                // Only the host that publishes the state owns its change clock.
                // Receipt-only renewals preserve the prior semantic revision and clock.
                if previous_revision != Some(entry.revision) {
                    entry.sample.state_changed_at = now;
                }
                entry.allocation = Some(SampleAllocation {
                    bytes,
                    channel_id: self.channel_id,
                    global: Arc::clone(&runtime.ingress_bytes),
                    channel: Arc::clone(&self.retained_bytes),
                });
                snapshot
                    .point_key_by_id
                    .insert(point_id, Arc::clone(&entry.sample.point_key));
                entries_for(snapshot, scope).insert(point_id, entry);
            }
            snapshot.last_update = now;
            snapshot.wake_pending |= has_samples;
            #[cfg(test)]
            if first_batch {
                first_batch = false;
                if let Some(pause) = &commit_pause {
                    pause.entered.wait();
                    pause.release.wait();
                }
            }
        }
        reservation.commit();
        drop(publication_guard);
        Ok(TimedIngressReceipt {
            receipt: IngressReceipt {
                accepted_samples,
                changed_samples,
            },
            admitted_at,
        })
    }

    fn accept_tracked(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Option<Instant>,
    ) -> Result<TimedIngressReceipt, IngressError> {
        let result = self.accept_inner(generation, data, deadline);
        let now_ms = Utc::now().timestamp_millis().max(0) as u64;
        let devices = data
            .iter()
            .map(NorthwardData::device_id)
            .collect::<HashSet<_>>();
        for device_id in devices {
            if result.is_ok() {
                self.prom.record_device_report_success(device_id, now_ms);
            } else {
                self.prom.record_device_report_fail(device_id, now_ms);
            }
        }
        if result.is_ok() {
            self.bus.notify();
        }
        result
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
        self.accept_tracked(generation, data, None)
            .map(|accepted| accepted.receipt)
    }

    fn accept_before(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Instant,
    ) -> Result<TimedIngressReceipt, IngressError> {
        self.accept_tracked(generation, data, Some(deadline))
    }

    fn accept_patches(
        &self,
        generation: IngressGeneration,
        patches: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError> {
        let result = self.accept_patches_inner(generation, patches);
        let now_ms = Utc::now().timestamp_millis().max(0) as u64;
        let devices = patches
            .iter()
            .map(|patch| patch.device_id)
            .collect::<HashSet<_>>();
        for device_id in devices {
            if result.is_ok() {
                self.prom.record_device_report_success(device_id, now_ms);
            } else {
                self.prom.record_device_report_fail(device_id, now_ms);
            }
        }
        if result.is_ok() {
            self.bus.notify();
        }
        result
    }
}

fn find_entry(snapshot: &DeviceDataSnapshot, point_id: i32) -> Option<&PointSnapshotEntry> {
    snapshot
        .telemetry
        .get(&point_id)
        .or_else(|| snapshot.client_attributes.get(&point_id))
        .or_else(|| snapshot.shared_attributes.get(&point_id))
        .or_else(|| snapshot.server_attributes.get(&point_id))
}

fn entries_for(
    snapshot: &mut DeviceDataSnapshot,
    scope: SnapshotScope,
) -> &mut HashMap<i32, PointSnapshotEntry> {
    match scope {
        SnapshotScope::Telemetry => &mut snapshot.telemetry,
        SnapshotScope::ClientAttribute => &mut snapshot.client_attributes,
        SnapshotScope::SharedAttribute => &mut snapshot.shared_attributes,
        SnapshotScope::ServerAttribute => &mut snapshot.server_attributes,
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
    let reason = if sample.point_key != meta.point_key {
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
#[path = "ingress_tests.rs"]
pub(crate) mod tests;

/// Sample slices share the same identity namespace across telemetry and attributes.
fn sample_groups(data: &NorthwardData) -> Result<[&[PointSample]; 3], IngressError> {
    match data {
        NorthwardData::Telemetry(data) => Ok([&data.values, &[], &[]]),
        NorthwardData::Attributes(data) => Ok([
            &data.client_attributes,
            &data.shared_attributes,
            &data.server_attributes,
        ]),
        _ => Err(IngressError::UnsupportedEnvelope),
    }
}
