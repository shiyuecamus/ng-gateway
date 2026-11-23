//! Prune snapshots only when their configured point identity no longer exists.
//!
//! A steady value is still the latest state. Elapsed time must never evict it;
//! protocol owners express freshness explicitly instead of deleting observations.

use super::{DeviceDataSnapshot, SnapshotGcRuntime};
use crate::southward::index::RuntimeIndex;
use dashmap::DashMap;
use std::{
    collections::HashMap,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tokio::sync::mpsc;
use tracing::Instrument;

const SNAPSHOT_GC_MAX_WORKERS: usize = 16;

fn retain_registered(snapshot: &mut DeviceDataSnapshot, registered: &HashMap<i32, Arc<str>>) {
    let retain = |point_id: &i32, entry: &mut super::PointSnapshotEntry| {
        registered
            .get(point_id)
            .is_some_and(|key| key == &entry.sample.point_key)
    };
    snapshot.telemetry.retain(retain);
    snapshot.client_attributes.retain(retain);
    snapshot.shared_attributes.retain(retain);
    snapshot.server_attributes.retain(retain);
    snapshot
        .point_key_by_id
        .retain(|point_id, key| registered.get(point_id) == Some(key));
}

fn prune_device(
    snapshots: &DashMap<i32, DeviceDataSnapshot>,
    index: &RuntimeIndex,
    device_id: i32,
) {
    // Never hold runtime-index guards while acquiring a snapshot guard.
    let registered = index
        .device_points_slice(device_id)
        .map(|points| {
            points
                .iter()
                .map(|point| (point.id(), Arc::<str>::from(point.key())))
                .collect::<HashMap<_, _>>()
        })
        .unwrap_or_default();
    if let Some(mut snapshot) = snapshots.get_mut(&device_id) {
        retain_registered(&mut snapshot, &registered);
    }
    snapshots.remove_if(&device_id, |_, snapshot| {
        snapshot.telemetry.is_empty()
            && snapshot.client_attributes.is_empty()
            && snapshot.shared_attributes.is_empty()
            && snapshot.server_attributes.is_empty()
    });
}

impl SnapshotGcRuntime {
    /// Start bounded maintenance of obsolete topology entries.
    pub(crate) fn start(
        &self,
        snapshots: Arc<DashMap<i32, DeviceDataSnapshot>>,
        index: Arc<RuntimeIndex>,
    ) {
        if self
            .started
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let mut senders = Vec::with_capacity(SNAPSHOT_GC_MAX_WORKERS);
        for _ in 0..SNAPSHOT_GC_MAX_WORKERS {
            let (sender, mut receiver) = mpsc::channel(1024);
            senders.push(sender);
            let snapshots = Arc::clone(&snapshots);
            let index = Arc::clone(&index);
            let shutdown = self.shutdown.child_token();
            tokio::spawn(
                async move {
                    loop {
                        tokio::select! {
                            _ = shutdown.cancelled() => break,
                            device_id = receiver.recv() => {
                                let Some(device_id) = device_id else { break; };
                                prune_device(&snapshots, &index, device_id);
                            }
                        }
                    }
                }
                .in_current_span(),
            );
        }
        let shutdown = self.shutdown.child_token();
        let cfg = Arc::clone(&self.cfg);
        tokio::spawn(async move {
            // Resume after the last visited id rather than starving devices after the first batch.
            let mut cursor = None;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(cfg.snapshot_gc_interval_ms().max(200))) => {
                        let workers = cfg.snapshot_gc_workers().clamp(1, SNAPSHOT_GC_MAX_WORKERS);
                        let limit = cfg.max_devices_per_snapshot_tick().max(1);
                        let mut ids: Vec<i32> = snapshots.iter().map(|entry| *entry.key()).collect();
                        ids.sort_unstable();
                        let offset = cursor.map_or(0, |last| ids.partition_point(|id| *id <= last));
                        let offset = if offset == ids.len() { 0 } else { offset };
                        for device_id in ids.into_iter().skip(offset).take(limit) {
                            let worker = (device_id as u32 as usize) % workers;
                            if senders[worker].try_send(device_id).is_ok() {
                                cursor = Some(device_id);
                            } else {
                                break;
                            }
                        }
                    }
                }
            }
        }.in_current_span());
    }
}

#[cfg(test)]
mod tests {
    use super::retain_registered;
    use crate::southward::{DeviceDataSnapshot, PointSnapshotEntry};
    use chrono::Utc;
    use ng_gateway_sdk::{sample::PointSample, value::NGValue};
    use std::{collections::HashMap, sync::Arc};

    #[test]
    fn steady_registered_values_survive_and_removed_points_are_pruned() {
        let sample =
            PointSample::observed(1, Arc::from("position"), NGValue::Boolean(true), Utc::now());
        let mut snapshot = DeviceDataSnapshot {
            device_id: 1,
            device_name: Arc::from("ied"),
            telemetry: HashMap::from([(1, PointSnapshotEntry::new(sample, 0))]),
            client_attributes: HashMap::new(),
            shared_attributes: HashMap::new(),
            server_attributes: HashMap::new(),
            point_key_by_id: HashMap::from([(1, Arc::from("position"))]),
            last_update: Utc::now(),
            wake_pending: false,
        };
        retain_registered(&mut snapshot, &HashMap::from([(1, Arc::from("position"))]));
        assert_eq!(snapshot.telemetry.len(), 1);
        retain_registered(&mut snapshot, &HashMap::new());
        assert!(snapshot.telemetry.is_empty());
        assert!(snapshot.point_key_by_id.is_empty());
    }
}
