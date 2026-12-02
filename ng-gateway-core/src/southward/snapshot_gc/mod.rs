//! Prune snapshots only when their configured point identity no longer exists.
//!
//! A steady value is still the latest state. Elapsed time must never evict it;
//! protocol owners express freshness explicitly instead of deleting observations.

mod queue;

use self::queue::{Mailbox, Receiver, Sender};
use super::{index::RuntimeIndex, DeviceDataSnapshot};
use dashmap::DashMap;
use ng_gateway_domain::{
    error::{
        lifecycle::{ProcessFailure, StartupInterrupted},
        NGError, NGResult,
    },
    lifecycle::StartupContext,
    settings::Southward,
};
use ng_gateway_runtime::{
    admission::{task::TaskSet, ByteBudget},
    allocation::Buffer,
};
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    runtime::Handle,
    sync::Mutex,
    time::{timeout_at, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

const SNAPSHOT_GC_MAX_WORKERS: usize = 16;

pub(crate) struct SnapshotGcRuntime {
    pub(crate) cfg: Arc<Southward>,
    shutdown: CancellationToken,
    tasks: Mutex<SnapshotGcState>,
    deadline: OnceLock<Instant>,
}

#[derive(Default)]
struct SnapshotGcState {
    active: Option<SnapshotGcTasks>,
    failure: Option<ProcessFailure>,
    retired_at: Option<Instant>,
}

struct SnapshotGcTasks {
    tasks: TaskSet<()>,
    failure: ProcessFailure,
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
        snapshot.retain_registered(&registered);
    }
    snapshots.remove_if(&device_id, |_, snapshot| {
        snapshot.telemetry.is_empty()
            && snapshot.client_attributes.is_empty()
            && snapshot.shared_attributes.is_empty()
            && snapshot.server_attributes.is_empty()
    });
}

impl SnapshotGcRuntime {
    pub(super) fn new(cfg: Arc<Southward>) -> Self {
        Self {
            cfg,
            shutdown: CancellationToken::new(),
            tasks: Mutex::new(SnapshotGcState::default()),
            deadline: OnceLock::new(),
        }
    }

    /// Register every real worker and scheduler before exposing successful activation.
    pub(super) async fn start(
        &self,
        host: &Handle,
        original: &ByteBudget,
        snapshots: Arc<DashMap<i32, DeviceDataSnapshot>>,
        index: Arc<RuntimeIndex>,
        startup: &StartupContext,
    ) -> NGResult<()> {
        let mut state = self.tasks.lock().await;
        let check = || -> NGResult<()> {
            startup.check()?;
            if self.shutdown.is_cancelled() {
                return Err(StartupInterrupted::Cancelled.into());
            }
            Ok(())
        };
        check()?;
        if state.active.is_some() {
            return Ok(());
        }
        let active = state.active.insert(SnapshotGcTasks {
            tasks: TaskSet::new(original, SNAPSHOT_GC_MAX_WORKERS + 1)?,
            failure: ProcessFailure::new(original)?,
        });
        let result = (|| -> NGResult<()> {
            let mut senders = Buffer::try_with_capacity(original, SNAPSHOT_GC_MAX_WORKERS)?;
            for _ in 0..SNAPSHOT_GC_MAX_WORKERS {
                check()?;
                let (sender, receiver) = Mailbox::open(original)?;
                senders.try_push_with(|| sender)?;
                active.tasks.try_spawn_on(host, || {
                    prune_pending_devices(
                        Arc::clone(&snapshots),
                        Arc::clone(&index),
                        self.shutdown.child_token(),
                        receiver,
                    )
                    .in_current_span()
                })?;
            }
            check()?;
            active.tasks.try_spawn_on(host, || {
                schedule_pruning(
                    snapshots,
                    Arc::clone(&self.cfg),
                    self.shutdown.child_token(),
                    senders,
                )
                .in_current_span()
            })?;
            check()
        })();
        if result.is_err() {
            // Gateway rollback still owns every successfully registered handle.
            self.shutdown.cancel();
        }
        result
    }

    /// Seal new maintenance work before waiting for any southward resource.
    pub(super) fn request_stop(&self, deadline: Instant) {
        self.deadline.get_or_init(|| deadline);
        self.shutdown.cancel();
    }

    /// Join real tasks without aborting a prune that already started.
    pub(super) async fn join(&self, requested: Instant) -> NGResult<()> {
        let deadline = *self.deadline.get_or_init(|| requested);
        let retirement = async {
            let mut state = self.tasks.lock().await;
            let SnapshotGcState {
                active,
                failure,
                retired_at,
            } = &mut *state;
            if let Some(registered) = active {
                while let Some(outcome) = registered.tasks.join_next().await {
                    if let Err(error) = outcome {
                        *failure = Some(registered.failure.record_retirement(error.into()));
                    }
                }
                registered.tasks.close()?;
                *active = None;
                *retired_at = Some(Instant::now());
            }
            if let Some(failure) = failure {
                return Err(failure.clone().into());
            }
            Ok(*retired_at)
        };
        match timeout_at(deadline, retirement).await {
            Ok(Err(error)) => Err(error),
            Ok(Ok(None)) => Ok(()),
            Ok(Ok(Some(retired_at))) if retired_at < deadline => Ok(()),
            Ok(Ok(Some(_))) | Err(_) => Err(NGError::ShutdownError(
                "Snapshot maintenance did not retire before the original process shutdown deadline"
                    .into(),
            )),
        }
    }
}

async fn schedule_pruning(
    snapshots: Arc<DashMap<i32, DeviceDataSnapshot>>,
    cfg: Arc<Southward>,
    shutdown: CancellationToken,
    mut senders: Buffer<Sender>,
) {
    // Resume after the last visited id rather than starving devices after the first batch.
    let mut cursor = None;
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_millis(cfg.snapshot_gc_interval_ms().max(200))) => {
                let workers = cfg.snapshot_gc_workers().clamp(1, SNAPSHOT_GC_MAX_WORKERS);
                let limit = cfg.max_devices_per_snapshot_tick().max(1);
                let mut ids: Vec<i32> = snapshots.iter().map(|entry| *entry.key()).collect();
                ids.sort_unstable();
                let offset = cursor.map_or(0, |last| ids.partition_point(|id| *id <= last));
                let offset = if offset == ids.len() { 0 } else { offset };
                for device_id in ids.into_iter().skip(offset).take(limit) {
                    if shutdown.is_cancelled() {
                        break;
                    }
                    let worker = (device_id as u32 as usize) % workers;
                    match senders[worker].try_send(device_id) {
                        Ok(()) => cursor = Some(device_id),
                        Err(error) => {
                            tracing::debug!(worker, device_id, %error, "Snapshot maintenance submission deferred");
                            break;
                        }
                    }
                }
            }
        }
    }
}

async fn prune_pending_devices(
    snapshots: Arc<DashMap<i32, DeviceDataSnapshot>>,
    index: Arc<RuntimeIndex>,
    shutdown: CancellationToken,
    mut receiver: Receiver,
) {
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            device_id = receiver.recv() => {
                let Some(device_id) = device_id else { break; };
                prune_device(&snapshots, &index, device_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::southward::{DeviceDataSnapshot, PointSnapshotEntry};
    use chrono::Utc;
    use ng_gateway_models::{sample::PointSample, value::NGValue};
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
        snapshot.retain_registered(&HashMap::from([(1, Arc::from("position"))]));
        assert_eq!(snapshot.telemetry.len(), 1);
        snapshot.retain_registered(&HashMap::new());
        assert!(snapshot.telemetry.is_empty());
        assert!(snapshot.point_key_by_id.is_empty());
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/southward/snapshot_gc_lifecycle.rs"]
mod lifecycle_tests;
