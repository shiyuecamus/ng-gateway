//! Complete latest observations and semantic change detection.
//!
//! Each device update holds a single entry guard while comparing and replacing its
//! point states. Transport timestamps refresh without manufacturing value changes.

use super::{
    ingress::ChannelSampleIngress, DeviceDataSnapshot, NGSouthwardManager, PointSnapshotEntry,
};
use crate::dirty_observation;
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    error::{NGError, NGResult},
    ports::monitor::{
        MonitorPointVisitor, MonitorPoints, MonitorSnapshot, MonitorSnapshotVisitor,
        MonitorSnapshots,
    },
};
use ng_gateway_models::sample::{Freshness, PointSample, SampleOrigin, SampleUpdateKind};
use ng_gateway_runtime::{
    admission::{ByteBudget, DataLease},
    allocation::Buffer,
};
use ng_gateway_sdk::{
    northward::{
        model::{AttributeData, TelemetryData},
        NorthwardData,
    },
    southward::types::{DeviceState, ReportType},
};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::Arc,
};

struct BorrowedMonitorPoints<'a> {
    keys: &'a HashMap<i32, Arc<str>>,
    entries: &'a HashMap<i32, PointSnapshotEntry>,
}

impl MonitorPoints for BorrowedMonitorPoints<'_> {
    fn entry_count(&self) -> usize {
        self.entries.len()
    }

    fn visit(&self, point: &mut MonitorPointVisitor<'_>) {
        for (id, entry) in self.entries {
            if point(self.keys.get(id), &entry.sample).is_break() {
                break;
            }
        }
    }
}

impl MonitorSnapshots for NGSouthwardManager {
    fn device_channel_id(&self, device_id: i32) -> Option<i32> {
        self.get_device_channel_id(device_id)
    }

    fn inspect(&self, device_id: i32, visit: &mut MonitorSnapshotVisitor<'_>) {
        self.inspect_device_snapshot(device_id, |snapshot| {
            let Some(snapshot) = snapshot else {
                visit(None);
                return;
            };
            let keys = &snapshot.point_key_by_id;
            let telemetry = BorrowedMonitorPoints {
                keys,
                entries: &snapshot.telemetry,
            };
            let client = BorrowedMonitorPoints {
                keys,
                entries: &snapshot.client_attributes,
            };
            let shared = BorrowedMonitorPoints {
                keys,
                entries: &snapshot.shared_attributes,
            };
            let server = BorrowedMonitorPoints {
                keys,
                entries: &snapshot.server_attributes,
            };
            visit(Some(MonitorSnapshot {
                device_name: &snapshot.device_name,
                telemetry: &telemetry,
                client_attributes: &client,
                shared_attributes: &shared,
                server_attributes: &server,
                last_update: snapshot.last_update,
            }));
        });
    }
}

/// Namespace of a point in a northward snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum SnapshotScope {
    Telemetry,
    ClientAttribute,
    SharedAttribute,
    ServerAttribute,
}

/// Revision captured under the same guard as its corresponding sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SnapshotRevision {
    pub scope: SnapshotScope,
    pub point_id: i32,
    pub revision: u64,
    /// Zero for Change policy; observation cadence for Always policy.
    pub observation_revision: u64,
}

/// Immutable dispatch evidence, including the exact revisions of its samples.
#[derive(Clone, Debug)]
pub(crate) struct SnapshotDispatch {
    pub data: Arc<NorthwardData>,
    pub revisions: Vec<SnapshotRevision>,
}

impl Clone for PointSnapshotEntry {
    fn clone(&self) -> Self {
        Self {
            last_observed_ms: self.last_observed_ms,
            revision: self.revision,
            observation_revision: self.observation_revision,
            sample: self.sample.clone(),
            allocation: None,
        }
    }
}

/// Why a candidate observation cannot replace the current state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SampleRejection {
    /// The candidate belongs to an obsolete configuration, association or source.
    #[error("obsolete sample generation")]
    ObsoleteGeneration,
    /// A different producer attempted to use the current source generation.
    #[error("conflicting sample source")]
    ConflictingSource,
    /// A freshness notification cannot introduce a new source observation.
    #[error("freshness update does not match the observed source")]
    FreshnessSourceMismatch,
    /// Revisions must never wrap and make an older delivery appear current.
    #[error("point revision exhausted")]
    RevisionExhausted,
}

impl PointSnapshotEntry {
    /// Store the first known state without synthesizing source evidence.
    pub fn new(sample: PointSample, now_ms: u64) -> Self {
        let observation = matches!(sample.update_kind, SampleUpdateKind::Observation);
        Self {
            last_observed_ms: if observation { now_ms } else { 0 },
            revision: 1,
            observation_revision: u64::from(observation),
            sample,
            allocation: None,
        }
    }

    /// Merge one observation atomically; receipt refreshes do not change revision.
    pub fn apply(&mut self, incoming: &PointSample, now_ms: u64) -> Result<bool, SampleRejection> {
        let (next, changed) = self.project(Cow::Borrowed(incoming), now_ms)?;
        self.observation_revision = next.observation_revision;
        self.last_observed_ms = next.last_observed_ms;
        self.sample = next.sample;
        self.revision = next.revision;
        Ok(changed)
    }

    /// Stage a new sample without taking the authoritative entry's retained charge.
    pub(super) fn project(
        &self,
        incoming: Cow<'_, PointSample>,
        now_ms: u64,
    ) -> Result<(Self, bool), SampleRejection> {
        validate_origin(&self.sample.origin, &incoming.origin)?;
        let observation = matches!(incoming.update_kind, SampleUpdateKind::Observation);
        let mut candidate = match incoming.update_kind {
            SampleUpdateKind::Observation => incoming.into_owned(),
            SampleUpdateKind::Freshness => {
                let same_observation_origin = incoming.origin == self.sample.origin;
                // Ingress has already verified the marker's current connection generation.
                // A new connection may supervise the previous observation of the same source,
                // but it cannot promote that old observation to Current without a fresh baseline.
                let same_source_in_new_session = incoming.freshness != Freshness::Current
                    && incoming.origin.config_epoch == self.sample.origin.config_epoch
                    && incoming.origin.source_id == self.sample.origin.source_id
                    && incoming.origin.source_epoch == self.sample.origin.source_epoch
                    && incoming.origin.session_epoch > self.sample.origin.session_epoch;
                if !same_observation_origin && !same_source_in_new_session {
                    return Err(SampleRejection::FreshnessSourceMismatch);
                }
                self.sample
                    .with_freshness(incoming.freshness, incoming.state_changed_at)
            }
        };
        let changed = !self.sample.has_same_state(&candidate);
        let revision = if changed {
            self.revision
                .checked_add(1)
                .ok_or(SampleRejection::RevisionExhausted)?
        } else {
            candidate.state_changed_at = self.sample.state_changed_at;
            self.revision
        };
        let (observation_revision, last_observed_ms) = if observation {
            (
                self.observation_revision
                    .checked_add(1)
                    .ok_or(SampleRejection::RevisionExhausted)?,
                now_ms,
            )
        } else {
            (self.observation_revision, self.last_observed_ms)
        };
        Ok((
            Self {
                last_observed_ms,
                revision,
                observation_revision,
                allocation: None,
                sample: candidate,
            },
            changed,
        ))
    }
}

fn validate_origin(current: &SampleOrigin, incoming: &SampleOrigin) -> Result<(), SampleRejection> {
    let current_epoch = (
        current.config_epoch,
        current.session_epoch,
        current.source_epoch,
    );
    let incoming_epoch = (
        incoming.config_epoch,
        incoming.session_epoch,
        incoming.source_epoch,
    );
    if incoming_epoch < current_epoch {
        return Err(SampleRejection::ObsoleteGeneration);
    }
    if incoming_epoch == current_epoch && incoming.source_id != current.source_id {
        return Err(SampleRejection::ConflictingSource);
    }
    Ok(())
}

impl DeviceDataSnapshot {
    /// Receive only the selected complete sample, preserving namespace priority.
    /// The caller retains its original receipt beyond this publication borrow.
    pub(crate) fn receive_point(
        &self,
        point_id: i32,
        receiving: &DataLease,
    ) -> NGResult<Option<PointSample>> {
        let Some(sample) = self.entry(point_id).map(|entry| &entry.sample) else {
            return Ok(None);
        };
        let retained = sample.retained_heap_bytes().ok_or(NGError::DataAdmission)?;
        receiving
            .grow(retained)
            .map_err(|_| NGError::DataAdmission)?;
        Ok(Some(sample.clone()))
    }

    pub(crate) fn new(device_id: i32, device_name: &str, now: DateTime<Utc>) -> Self {
        Self {
            wake_pending: false,
            device_id,
            device_name: Arc::from(device_name),
            telemetry: HashMap::new(),
            client_attributes: HashMap::new(),
            shared_attributes: HashMap::new(),
            server_attributes: HashMap::new(),
            point_key_by_id: HashMap::new(),
            last_update: now,
        }
    }
}

impl NGSouthwardManager {
    fn snapshot_ingress(&self, device_id: i32) -> Option<Arc<ChannelSampleIngress>> {
        let channel_id = self.get_device_channel_id(device_id)?;
        self.get_channel(channel_id)
            .map(|channel| Arc::clone(&channel.ingress))
    }

    /// Read registration keys without cloning point payloads for pruning.
    pub(crate) fn snapshot_keys(&self, device_id: i32) -> HashSet<(SnapshotScope, i32)> {
        let Some(ingress) = self.snapshot_ingress(device_id) else {
            return HashSet::new();
        };
        let publication_guard = ingress.snapshot_group_gate.read();
        let Some(snapshot) = self.runtime.device_snapshots.get(&device_id) else {
            drop(publication_guard);
            return HashSet::new();
        };
        let keys = [
            (SnapshotScope::Telemetry, &snapshot.telemetry),
            (SnapshotScope::ClientAttribute, &snapshot.client_attributes),
            (SnapshotScope::SharedAttribute, &snapshot.shared_attributes),
            (SnapshotScope::ServerAttribute, &snapshot.server_attributes),
        ]
        .into_iter()
        .flat_map(|(scope, entries)| entries.keys().map(move |point_id| (scope, *point_id)))
        .collect();
        drop(snapshot);
        drop(publication_guard);
        keys
    }
    /// Capture sorted, original-budget point keys without retaining snapshot guards.
    pub(crate) fn admitted_snapshot_keys(
        &self,
        device_id: i32,
        budget: &ByteBudget,
    ) -> std::io::Result<Buffer<(SnapshotScope, i32)>> {
        let mut keys = {
            let Some(ingress) = self.snapshot_ingress(device_id) else {
                return Buffer::try_with_capacity(budget, 0);
            };
            let _publication = ingress.snapshot_group_gate.read();
            let Some(snapshot) = self.runtime.device_snapshots.get(&device_id) else {
                return Buffer::try_with_capacity(budget, 0);
            };
            let scopes = [
                (SnapshotScope::Telemetry, &snapshot.telemetry),
                (SnapshotScope::ClientAttribute, &snapshot.client_attributes),
                (SnapshotScope::SharedAttribute, &snapshot.shared_attributes),
                (SnapshotScope::ServerAttribute, &snapshot.server_attributes),
            ];
            let count = scopes
                .iter()
                .try_fold(0usize, |count, (_, entries)| {
                    count.checked_add(entries.len())
                })
                .ok_or(std::io::ErrorKind::OutOfMemory)?;
            let mut keys = Buffer::try_with_capacity(budget, count)?;
            for (scope, entries) in scopes {
                for point_id in entries.keys() {
                    keys.try_push_with(|| (scope, *point_id))?;
                }
            }
            keys
        };
        keys.sort_unstable();
        Ok(keys)
    }

    /// Consume wake flags while capturing samples and revisions under one guard.
    pub(crate) fn take_pending_snapshot_dispatches(&self) -> Vec<SnapshotDispatch> {
        let mut dispatches = Vec::new();
        for channel in self.runtime.index.channels.iter() {
            let channel_id = *channel.key();
            let report_type = channel.config.report_type();
            let ingress = Arc::clone(&channel.ingress);
            drop(channel);
            let device_ids = self.runtime.index.channel_device_ids(channel_id);
            let publication_guard = ingress.snapshot_group_gate.read();
            for device_id in device_ids {
                if let Some(mut snapshot) = self.runtime.device_snapshots.get_mut(&device_id) {
                    if snapshot.wake_pending {
                        dispatches.extend(snapshot.dispatches(report_type));
                        snapshot.wake_pending = false;
                    }
                }
            }
            drop(publication_guard);
        }
        dispatches
    }

    /// Retry rejected destination admission without requiring a new observation.
    pub(crate) fn retry_snapshot_dispatch(&self, device_id: i32) {
        if let Some(mut snapshot) = self.runtime.device_snapshots.get_mut(&device_id) {
            snapshot.wake_pending = true;
        }
    }

    /// Capture exact current samples/revisions for a newly connected subscriber.
    pub(crate) fn snapshot_dispatches(&self, device_id: i32) -> Vec<SnapshotDispatch> {
        let Some(channel_id) = self.get_device_channel_id(device_id) else {
            return Vec::new();
        };
        let Some((report_type, ingress)) = self
            .get_channel(channel_id)
            .map(|channel| (channel.config.report_type(), Arc::clone(&channel.ingress)))
        else {
            return Vec::new();
        };
        let publication_guard = ingress.snapshot_group_gate.read();
        let dispatches = self
            .runtime
            .device_snapshots
            .get(&device_id)
            .map(|snapshot| snapshot.dispatches(report_type))
            .unwrap_or_default();
        drop(publication_guard);
        dispatches
    }

    /// Read the complete latest state, including source quality and freshness.
    pub fn get_device_snapshot(&self, device_id: i32) -> Option<DeviceDataSnapshot> {
        let ingress = self.snapshot_ingress(device_id)?;
        let publication_guard = ingress.snapshot_group_gate.read();
        let snapshot = self
            .runtime
            .device_snapshots
            .get(&device_id)
            .map(|entry| entry.value().clone());
        drop(publication_guard);
        snapshot
    }

    /// Inspect one authoritative snapshot synchronously without cloning retained sample values.
    /// The callback must not block or perform I/O while holding the snapshot guard.
    pub(crate) fn inspect_device_snapshot<R>(
        &self,
        device_id: i32,
        inspect: impl FnOnce(Option<&DeviceDataSnapshot>) -> R,
    ) -> R {
        let Some(ingress) = self.snapshot_ingress(device_id) else {
            return inspect(None);
        };
        let publication_guard = ingress.snapshot_group_gate.read();
        let entry = self.runtime.device_snapshots.get(&device_id);
        let result = inspect(entry.as_deref());
        drop(entry);
        drop(publication_guard);
        result
    }

    /// Return the configured device's current lifecycle state.
    pub fn get_device_state(&self, device_id: i32) -> Option<DeviceState> {
        self.runtime
            .index
            .devices
            .get(&device_id)
            .map(|entry| entry.state)
    }
}

impl DeviceDataSnapshot {
    /// Build a complete device snapshot and its exact state revision evidence.
    pub(crate) fn dispatches(&self, report_type: ReportType) -> Vec<SnapshotDispatch> {
        let mut output = Vec::new();
        if !self.telemetry.is_empty() {
            let (values, revisions) =
                snapshot_values(&self.telemetry, SnapshotScope::Telemetry, report_type);
            output.push(SnapshotDispatch {
                data: Arc::new(NorthwardData::Telemetry(TelemetryData {
                    device_id: self.device_id,
                    device_name: self.device_name.to_string(),
                    timestamp: self.last_update,
                    values,
                    metadata: HashMap::new(),
                })),
                revisions,
            });
        }
        if !(self.client_attributes.is_empty()
            && self.shared_attributes.is_empty()
            && self.server_attributes.is_empty())
        {
            let (client_attributes, mut revisions) = snapshot_values(
                &self.client_attributes,
                SnapshotScope::ClientAttribute,
                report_type,
            );
            let (shared_attributes, shared_revisions) = snapshot_values(
                &self.shared_attributes,
                SnapshotScope::SharedAttribute,
                report_type,
            );
            let (server_attributes, server_revisions) = snapshot_values(
                &self.server_attributes,
                SnapshotScope::ServerAttribute,
                report_type,
            );
            revisions.extend(shared_revisions);
            revisions.extend(server_revisions);
            output.push(SnapshotDispatch {
                data: Arc::new(NorthwardData::Attributes(AttributeData {
                    device_id: self.device_id,
                    device_name: self.device_name.to_string(),
                    timestamp: self.last_update,
                    client_attributes,
                    shared_attributes,
                    server_attributes,
                })),
                revisions,
            });
        }
        dirty_observation::built(
            self.device_id,
            || output.iter().map(|dispatch| dispatch.revisions.len()).sum(),
            output.len(),
        );
        output
    }
}

fn snapshot_values(
    entries: &HashMap<i32, PointSnapshotEntry>,
    scope: SnapshotScope,
    report_type: ReportType,
) -> (Vec<PointSample>, Vec<SnapshotRevision>) {
    let mut values = Vec::with_capacity(entries.len());
    let mut revisions = Vec::with_capacity(entries.len());
    for (point_id, entry) in entries {
        values.push(entry.sample.clone());
        revisions.push(SnapshotRevision {
            scope,
            point_id: *point_id,
            revision: entry.revision,
            observation_revision: if matches!(report_type, ReportType::Always) {
                entry.observation_revision
            } else {
                0
            },
        });
    }
    (values, revisions)
}

#[cfg(test)]
mod tests {
    use super::{
        BorrowedMonitorPoints, DeviceDataSnapshot, MonitorPoints, PointSnapshotEntry,
        SampleRejection,
    };
    use chrono::{Duration, Utc};
    use ng_gateway_models::{
        sample::{time::SourceTimeStatus, Freshness, PointSample, QualityValidity},
        value::NGValue,
    };
    use ng_gateway_sdk::southward::types::ReportType;
    use std::{ops::ControlFlow, ptr, sync::Arc};

    fn sample() -> PointSample {
        let mut sample =
            PointSample::observed(7, Arc::from("position"), NGValue::Boolean(true), Utc::now());
        sample.source_quality.validity = QualityValidity::Good;
        sample.origin.config_epoch = Some(1);
        sample.origin.session_epoch = Some(2);
        sample.origin.source_epoch = Some(3);
        sample.origin.source_id = Some(Arc::from("rcb-a"));
        sample
    }

    #[test]
    fn monitor_borrows_sample() {
        let mut snapshot = DeviceDataSnapshot::new(1, "device", Utc::now());
        snapshot
            .telemetry
            .insert(7, PointSnapshotEntry::new(sample(), 10));
        let original = &snapshot.telemetry[&7].sample;
        for expected_key in [None, Some("retained-identity")] {
            if let Some(key) = expected_key {
                snapshot.point_key_by_id.insert(7, Arc::from(key));
            }
            let points = BorrowedMonitorPoints {
                keys: &snapshot.point_key_by_id,
                entries: &snapshot.telemetry,
            };
            assert_eq!(points.entry_count(), 1);
            let mut observed = 0;
            points.visit(&mut |key, sample| {
                assert_eq!(key.map(Arc::as_ref), expected_key);
                assert!(ptr::eq(sample, original));
                observed += 1;
                ControlFlow::Break(())
            });
            assert_eq!(observed, 1);
        }
    }

    #[test]
    fn steady_value_refreshes_receipt_without_creating_change() -> Result<(), SampleRejection> {
        let first = sample();
        let mut entry = PointSnapshotEntry::new(first.clone(), 10);
        let mut next = first;
        next.received_time = next.received_time.map(|time| time + Duration::seconds(1));
        assert!(!entry.apply(&next, 1010)?);
        assert_eq!(entry.last_observed_ms, 1010);
        assert_eq!(entry.revision, 1);
        assert_eq!(entry.sample.received_time, next.received_time);
        Ok(())
    }

    #[test]
    fn invalid_quality_and_freshness_are_visible_without_changing_value(
    ) -> Result<(), SampleRejection> {
        let mut first = sample();
        first.source_time = Some(Utc::now() - Duration::seconds(1));
        first.source_time_status = SourceTimeStatus::Provided;
        let mut entry = PointSnapshotEntry::new(first.clone(), 10);
        let mut invalid = first.clone();
        invalid.source_quality.validity = QualityValidity::Invalid;
        assert!(entry.apply(&invalid, 20)?);
        let stale = invalid.with_freshness(Freshness::Stale, Utc::now());
        assert!(entry.apply(&stale, 30)?);
        assert_eq!(entry.revision, 3);
        assert_eq!(entry.last_observed_ms, 20);
        assert_eq!(entry.sample.value, first.value);
        assert_eq!(entry.sample.source_time, first.source_time);
        assert_eq!(
            entry.sample.source_quality.validity,
            QualityValidity::Invalid
        );
        Ok(())
    }

    #[test]
    fn old_sessions_and_competing_sources_do_not_replace_state() {
        let first = sample();
        let mut entry = PointSnapshotEntry::new(first.clone(), 10);
        let mut old = first.clone();
        old.origin.session_epoch = Some(1);
        assert_eq!(
            entry.apply(&old, 20),
            Err(SampleRejection::ObsoleteGeneration)
        );
        old = first.clone();
        old.origin.source_id = Some(Arc::from("rcb-b"));
        assert_eq!(
            entry.apply(&old, 20),
            Err(SampleRejection::ConflictingSource)
        );
        assert_eq!(entry.sample, first);
    }

    #[test]
    fn snapshot_revision_is_captured_with_its_value() -> Result<(), SampleRejection> {
        let first = sample();
        let mut snapshot = DeviceDataSnapshot::new(1, "device", Utc::now());
        snapshot
            .telemetry
            .insert(7, PointSnapshotEntry::new(first.clone(), 1));
        let dispatched = snapshot.dispatches(ReportType::Change);
        assert_eq!(dispatched[0].revisions[0].revision, 1);
        assert_eq!(dispatched[0].revisions[0].observation_revision, 0);
        let mut invalid = first;
        invalid.source_quality.validity = QualityValidity::Invalid;
        let entry = snapshot
            .telemetry
            .get_mut(&7)
            .ok_or(SampleRejection::RevisionExhausted)?;
        assert!(entry.apply(&invalid, 2)?);
        assert_eq!(dispatched[0].revisions[0].revision, 1);
        let next = snapshot.dispatches(ReportType::Always);
        assert_eq!(next[0].revisions[0].revision, 2);
        assert_eq!(next[0].revisions[0].observation_revision, 2);
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/southward/snapshot_cache/history_receiving.rs"]
mod history_receiving_tests;
