//! Observe a running prune at the exact point the registered key is borrowed.

use super::{
    prune_pending_devices, DeviceDataSnapshot, ProcessFailure, SnapshotGcRuntime, TaskSet,
    SNAPSHOT_GC_MAX_WORKERS,
};
use crate::southward::{
    index::RuntimeIndex,
    snapshot_gc::{
        queue::{Mailbox, Sender as QueueSender},
        Buffer,
    },
    NGSouthwardManager, PointSnapshotEntry,
};
use chrono::Utc;
use dashmap::DashMap;
use mpsc::{Receiver, Sender as MpscSender};
use ng_gateway_common::metrics::NGMetricsHub;
use ng_gateway_domain::{
    domain::system_settings::PatchSouthwardSettingsRequest,
    error::{lifecycle::StartupInterrupted, NGError},
    lifecycle::StartupContext,
    settings::Southward,
};
use ng_gateway_models::{
    sample::PointSample,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_runtime::{
    admission::ByteBudget, cancellation::Cancellation, execution::RuntimeOwner,
};
use ng_gateway_sdk::{
    engineering, revocation,
    southward::{
        types::{AccessMode, DataPointType},
        RuntimePoint,
    },
    transform::Transform,
};
use oneshot::{Receiver as OneshotReceiver, Sender};
use std::{
    collections::HashMap,
    error::Error,
    future::{poll_fn, Future},
    io::ErrorKind as StdErrorKind,
    mem::size_of_val,
    pin::pin,
    sync::{mpsc, Arc, Mutex},
    task::Poll,
    time::{Duration, Instant as TimeInstant},
};
use tokio::{
    runtime::{Builder, Handle, Id},
    sync::oneshot,
    task,
    time::{timeout, Instant},
};

use tokio_util::sync::CancellationToken;
use tracing::Instrument;

type TestResult = Result<(), Box<dyn Error>>;

#[derive(Debug)]
struct ObservedPoint {
    first_lookup: Mutex<Option<(Sender<Id>, Receiver<()>)>>,
    transform: Transform,
}

impl RuntimePoint for ObservedPoint {
    fn id(&self) -> i32 {
        10
    }

    fn device_id(&self) -> i32 {
        1
    }

    fn name(&self) -> &str {
        "position"
    }

    fn key(&self) -> &str {
        let lookup = self
            .first_lookup
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some((entered, release)) = lookup {
            let _ = entered.send(Handle::current().id());
            // Dropping the test's sender also unblocks this real synchronous call.
            let _ = release.recv();
        }
        "position"
    }

    fn r#type(&self) -> DataPointType {
        DataPointType::Telemetry
    }

    fn data_type(&self) -> DataType {
        DataType::Boolean
    }

    fn access_mode(&self) -> AccessMode {
        AccessMode::Read
    }

    fn unit(&self) -> Option<&str> {
        None
    }

    fn min_value(&self) -> Option<f64> {
        None
    }

    fn max_value(&self) -> Option<f64> {
        None
    }

    fn transform(&self) -> &Transform {
        &self.transform
    }
}

struct PruningFixture {
    manager: NGSouthwardManager,
    entered: OneshotReceiver<Id>,
    release: MpscSender<()>,
}

impl PruningFixture {
    fn new(original: ByteBudget, host: Handle) -> Result<Self, Box<dyn Error>> {
        let cfg = Arc::new(Southward::default());
        cfg.apply_runtime_patch(&PatchSouthwardSettingsRequest {
            start_timeout_ms: None,
            snapshot_gc_interval_ms: Some(200),
            snapshot_gc_workers: Some(2),
            max_devices_per_snapshot_tick: None,
        });
        let manager = NGSouthwardManager::new(
            Arc::new(DashMap::new()),
            Arc::new(NGMetricsHub::new()?),
            cfg,
            Arc::new(revocation::Unavailable),
            Arc::new(engineering::Unavailable),
            original.into(),
            host,
        )?;
        let (entered, first_lookup) = oneshot::channel();
        let (release, resume) = mpsc::channel();
        manager.runtime.index.set_device_points(
            1,
            vec![Arc::new(ObservedPoint {
                first_lookup: Mutex::new(Some((entered, resume))),
                transform: Transform::default(),
            })],
        );
        let now = Utc::now();
        let point = |id, key: &'static str| {
            let sample = PointSample::observed(id, Arc::from(key), NGValue::Boolean(true), now);
            PointSnapshotEntry::new(sample, 0)
        };
        manager.runtime.device_snapshots.insert(
            1,
            DeviceDataSnapshot {
                device_id: 1,
                device_name: Arc::from("observed-device"),
                telemetry: HashMap::from([(10, point(10, "position")), (11, point(11, "retired"))]),
                client_attributes: HashMap::new(),
                shared_attributes: HashMap::new(),
                server_attributes: HashMap::new(),
                point_key_by_id: HashMap::from([
                    (10, Arc::from("position")),
                    (11, Arc::from("retired")),
                ]),
                last_update: now,
                wake_pending: false,
            },
        );
        Ok(Self {
            manager,
            entered: first_lookup,
            release,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_waits_for_prune() -> TestResult {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let host = Handle::current();
    let PruningFixture {
        manager,
        entered,
        release,
    } = PruningFixture::new(original.clone(), host.clone())?;
    let startup = startup(&original)?;
    let baseline = original.used_bytes();
    manager.start_snapshot_gc(&startup).await?;
    assert_eq!(
        manager
            .runtime
            .snapshot_gc
            .tasks
            .lock()
            .await
            .active
            .as_ref()
            .map(|state| state.tasks.len()),
        Some(17)
    );
    assert_eq!(timeout(Duration::from_secs(5), entered).await??, host.id());
    let deadline = Instant::now() + Duration::from_secs(5);
    {
        let mut pending = pin!(manager.shutdown(deadline));
        poll_fn(|cx| {
            assert!(
                pending.as_mut().poll(cx).is_pending(),
                "southward stop returned before the running snapshot prune retired"
            );
            Poll::Ready(())
        })
        .await;
    }
    assert!(original.used_bytes() > baseline);
    release.send(())?;
    manager.shutdown(deadline).await?;
    assert_eq!(manager.runtime.snapshot_gc.deadline.get(), Some(&deadline));
    manager.shutdown(deadline + Duration::from_secs(1)).await?;
    let snapshot = manager
        .runtime
        .device_snapshots
        .get(&1)
        .ok_or("snapshot removed")?;
    assert_eq!(snapshot.telemetry.len(), 1);
    assert!(snapshot.telemetry.contains_key(&10));
    assert!(!snapshot.point_key_by_id.contains_key(&11));
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

fn startup(original: &ByteBudget) -> Result<StartupContext, Box<dyn Error>> {
    Ok(StartupContext {
        cancellation: Cancellation::scope(None, original.clone())?,
        deadline: TimeInstant::now() + Duration::from_secs(10),
    })
}

#[test]
fn gc_uses_host_executor() -> TestResult {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let host = RuntimeOwner::build(
        Builder::new_multi_thread().worker_threads(2).enable_all(),
        original.clone(),
    )?;
    let caller = Builder::new_current_thread().enable_all().build()?;
    let host_handle = host.context().handle().clone();
    assert_ne!(host_handle.id(), caller.handle().id());
    let PruningFixture {
        manager,
        entered,
        release,
    } = PruningFixture::new(original.clone(), host_handle.clone())?;
    caller.block_on(async {
        let startup = startup(&original)?;
        let before = original.used_bytes();
        manager.start_snapshot_gc(&startup).await?;
        assert_eq!(
            timeout(Duration::from_secs(5), entered).await??,
            host_handle.id()
        );
        release.send(())?;
        manager
            .shutdown(Instant::now() + Duration::from_secs(5))
            .await?;
        assert_eq!(original.used_bytes(), before);
        Ok(())
    })
}

#[tokio::test]
async fn partial_admission_retains_worker() -> TestResult {
    let sizing = ByteBudget::try_new(1024 * 1024)?;
    let _sizing_startup = startup(&sizing)?;
    let _sizing_failure = ProcessFailure::new(&sizing)?;
    let _senders = Buffer::<QueueSender>::try_with_capacity(&sizing, SNAPSHOT_GC_MAX_WORKERS)?;
    let (_sender, receiver) = Mailbox::open(&sizing)?;
    let first_mailbox_only = sizing.used_bytes();
    let _second_mailbox = Mailbox::open(&sizing)?;
    let future = prune_pending_devices(
        Arc::new(DashMap::new()),
        Arc::new(RuntimeIndex::default()),
        CancellationToken::new(),
        receiver,
    )
    .in_current_span();
    let registered_tasks = TaskSet::<()>::storage_bytes(SNAPSHOT_GC_MAX_WORKERS + 1)?;
    // Refuse first at the second FIFO and then after that FIFO when admitting its task.
    for queue_bytes in [first_mailbox_only, sizing.used_bytes()] {
        let room_for_first = queue_bytes + registered_tasks + size_of_val(&future);
        let original = ByteBudget::try_new(room_for_first)?;
        let startup = startup(&original)?;
        let baseline = original.used_bytes();
        let owner = SnapshotGcRuntime::new(Arc::new(Southward::default()));
        let snapshots = Arc::new(DashMap::new());
        let index = Arc::new(RuntimeIndex::default());
        let result = owner
            .start(
                &Handle::current(),
                &original,
                Arc::clone(&snapshots),
                Arc::clone(&index),
                &startup,
            )
            .await;
        assert!(
            matches!(result, Err(NGError::IoError(error)) if error.kind() == StdErrorKind::OutOfMemory)
        );
        assert!(owner.shutdown.is_cancelled());
        assert_eq!(
            owner
                .tasks
                .lock()
                .await
                .active
                .as_ref()
                .map(|active| active.tasks.len()),
            Some(1)
        );
        assert!(original.used_bytes() > baseline);

        let deadline = Instant::now() + Duration::from_secs(5);
        owner.request_stop(deadline);
        owner.join(deadline).await?;
        assert_eq!(original.used_bytes(), baseline);
        assert!(owner.tasks.lock().await.active.is_none());
        assert!(matches!(
            owner
                .start(&Handle::current(), &original, snapshots, index, &startup)
                .await,
            Err(NGError::StartupInterrupted(StartupInterrupted::Cancelled))
        ));
    }
    Ok(())
}

#[tokio::test]
async fn cancelled_activation_skips_workers() -> TestResult {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let startup = startup(&original)?;
    startup.cancellation.cancel();
    let baseline = original.used_bytes();
    let owner = SnapshotGcRuntime::new(Arc::new(Southward::default()));
    let result = owner
        .start(
            &Handle::current(),
            &original,
            Arc::new(DashMap::new()),
            Arc::new(RuntimeIndex::default()),
            &startup,
        )
        .await;
    assert!(matches!(
        result,
        Err(NGError::StartupInterrupted(StartupInterrupted::Cancelled))
    ));
    let elapsed = Instant::now();
    owner.request_stop(elapsed);
    owner.join(elapsed).await?;
    assert!(owner.tasks.lock().await.active.is_none());
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_stop_retains_prune() -> TestResult {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let host = Handle::current();
    let PruningFixture {
        manager,
        entered,
        release,
    } = PruningFixture::new(original.clone(), host.clone())?;
    let startup = startup(&original)?;
    let before = original.used_bytes();
    manager.start_snapshot_gc(&startup).await?;
    assert_eq!(timeout(Duration::from_secs(5), entered).await??, host.id());

    let deadline = Instant::now() - Duration::from_millis(1);
    assert!(matches!(
        manager.shutdown(deadline).await,
        Err(NGError::ShutdownError(error)) if error.contains("Snapshot maintenance")
    ));
    let owner = &manager.runtime.snapshot_gc;
    assert_eq!(owner.deadline.get(), Some(&deadline));
    assert!(owner.tasks.lock().await.active.is_some());
    assert!(original.used_bytes() > before);

    release.send(())?;
    let later = Instant::now() + Duration::from_secs(5);
    timeout(Duration::from_secs(5), async {
        loop {
            assert!(matches!(
                manager.shutdown(later).await,
                Err(NGError::ShutdownError(error)) if error.contains("Snapshot maintenance")
            ));
            if owner.tasks.lock().await.retired_at.is_some() {
                break;
            }
            task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(owner.deadline.get(), Some(&deadline));
    assert_eq!(original.used_bytes(), before);
    Ok(())
}
