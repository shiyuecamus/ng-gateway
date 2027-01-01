//! Routing, delivery isolation, retry scheduling, and versioned snapshots.

use super::{
    canonical_batch::CanonicalSampleBatch,
    latest_delivery::{CompletionOutcome, DeliveryFailure, LatestDelivery},
    router::{SubscriptionInfo, SubscriptionRouter},
};
use crate::southward::{
    ingress::capacity::{ChannelRetainedBudget, RetainedStateQuotaOwner},
    state::{
        directory::SlotMutation,
        dirty::DirtyQueue,
        slots::{ChannelActivationInput, DeviceActivationInput, SlotDirectory},
        snapshot::VersionedDeviceState,
        ChannelStateStore, StagedSlotUpdate,
    },
};
use chrono::Utc;
use ng_gateway_domain::{
    ports::observation::{DeviceObservation, ObservationCursor, ObservationSlots},
    settings::SouthwardRetainedStateLimits,
};
use ng_gateway_models::{
    generation::{RouteGeneration, SessionGeneration},
    key::SnapshotScope,
    sample::PointSample,
    value::{data_type::DataType, range::NumericBound, NGValue},
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    delivery::{DeliveryConfirmation, DeliveryError, DeliveryReceipt},
    northward::model::QueuePolicy,
    southward::{
        types::{AccessMode, DataPointType, ReportType, Status},
        RuntimeDevice, RuntimePoint,
    },
    transform::Transform,
};
use std::{
    collections::{HashMap, HashSet},
    error::Error,
    num::NonZeroU64,
    sync::{
        atomic::AtomicUsize,
        mpsc::{sync_channel, TryRecvError},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Debug)]
struct TestDevice {
    id: i32,
    channel_id: i32,
    name: String,
}

impl RuntimeDevice for TestDevice {
    fn id(&self) -> i32 {
        self.id
    }

    fn device_name(&self) -> &str {
        &self.name
    }

    fn device_type(&self) -> &str {
        "delivery-test"
    }

    fn channel_id(&self) -> i32 {
        self.channel_id
    }

    fn status(&self) -> Status {
        Status::Enabled
    }
}

#[derive(Debug)]
struct TestPoint {
    id: i32,
    device_id: i32,
    key: String,
    data_type: DataType,
    transform: Transform,
}

impl RuntimePoint for TestPoint {
    fn id(&self) -> i32 {
        self.id
    }

    fn device_id(&self) -> i32 {
        self.device_id
    }

    fn name(&self) -> &str {
        &self.key
    }

    fn key(&self) -> &str {
        &self.key
    }

    fn r#type(&self) -> DataPointType {
        DataPointType::Telemetry
    }

    fn data_type(&self) -> DataType {
        self.data_type
    }

    fn access_mode(&self) -> AccessMode {
        AccessMode::Read
    }

    fn unit(&self) -> Option<&str> {
        None
    }

    fn min_value(&self) -> Option<NumericBound> {
        None
    }

    fn max_value(&self) -> Option<NumericBound> {
        None
    }

    fn transform(&self) -> &Transform {
        &self.transform
    }
}

fn test_budget(extra_bytes: usize) -> Result<ByteBudget, Box<dyn Error>> {
    let root = ByteBudget::control_bytes()?;
    let total = root
        .checked_add(extra_bytes)
        .ok_or("test byte budget overflow")?;
    Ok(ByteBudget::try_new(total)?)
}

fn acknowledged_receipt(delivery_id: Uuid) -> Result<DeliveryReceipt, DeliveryFailure> {
    Ok(DeliveryReceipt {
        delivery_id,
        confirmation: DeliveryConfirmation::BrokerAcknowledged,
    })
}

fn build_channel_store(
    directory: &SlotDirectory,
    dirty_queue: &Arc<DirtyQueue>,
    memory: &ByteBudget,
    channel_id: i32,
    device_count: usize,
    points_per_device: usize,
) -> Result<(Arc<ChannelStateStore>, RetainedStateQuotaOwner), Box<dyn Error>> {
    let mut devices = Vec::with_capacity(device_count);
    let mut points_by_dev: Vec<Vec<Arc<dyn RuntimePoint>>> = Vec::with_capacity(device_count);
    let mut next_point_id = channel_id.saturating_mul(10_000_000);
    for d in 0..device_count {
        let dev_id = channel_id.saturating_mul(1_000_000) + i32::try_from(d + 1)?;
        devices.push(TestDevice {
            id: dev_id,
            channel_id,
            name: format!("dev-{dev_id}"),
        });
        let mut pts: Vec<Arc<dyn RuntimePoint>> = Vec::with_capacity(points_per_device);
        for p in 0..points_per_device {
            next_point_id += 1;
            pts.push(Arc::new(TestPoint {
                id: next_point_id,
                device_id: dev_id,
                key: format!("p-{p}"),
                data_type: DataType::Float64,
                transform: Transform::default(),
            }));
        }
        points_by_dev.push(pts);
    }

    let inputs: Vec<DeviceActivationInput<'_>> = devices
        .iter()
        .zip(points_by_dev.iter())
        .map(|(dev, pts)| DeviceActivationInput {
            device: dev,
            points: pts.as_slice(),
        })
        .collect();

    let outcome = directory.activate_channel(ChannelActivationInput {
        channel_id,
        channel_name: "delivery-test",
        report_type: ReportType::Change,
        devices: inputs,
    })?;
    dirty_queue.activate_channel(
        &outcome.topology,
        &outcome.retired_devices,
        outcome.device_slot_capacity,
    );
    let owner = RetainedStateQuotaOwner::new(SouthwardRetainedStateLimits {
        max_sample_bytes: 16 * 1024 * 1024,
        max_channel_bytes: 256 * 1024 * 1024,
        max_state_bytes: 256 * 1024 * 1024,
    })?;
    let global_logical = Arc::new(AtomicUsize::new(0));
    let channel_budget = Arc::new(ChannelRetainedBudget::new_logical());
    let store = Arc::new(ChannelStateStore::try_new(
        outcome.topology,
        memory.clone(),
        Arc::clone(dirty_queue),
        global_logical,
        channel_budget,
    )?);
    Ok((store, owner))
}

fn commit_slot_range(
    store: &ChannelStateStore,
    quota_owner: &RetainedStateQuotaOwner,
    start_slot: u32,
    count: u32,
    tick: u64,
    value_fn: impl Fn(u32, u64) -> NGValue,
) -> Result<(), Box<dyn Error>> {
    let version = store.load_full();
    let now = Utc::now();
    let mut updates = Vec::with_capacity(usize::try_from(count)?);
    for offset in 0..count {
        let local_slot = start_slot + offset;
        let meta = version
            .topology
            .point(local_slot)
            .ok_or("missing local slot metadata")?;
        let value = value_fn(local_slot, tick);
        let logical_bytes = 128usize;
        let sample = PointSample::observed(meta.point_id, Arc::clone(&meta.point_key), value, now);
        let (next_state, old_logical_bytes, semantic_changed) = store.project_against_version(
            &version,
            local_slot,
            meta.fixed_scope(),
            &sample,
            logical_bytes,
            tick,
        )?;
        updates.push(StagedSlotUpdate {
            mutation: SlotMutation {
                local_slot,
                state: next_state,
            },
            old_logical_bytes,
            new_logical_bytes: logical_bytes,
            semantic_changed,
        });
    }
    store.commit_updates(quota_owner, updates, || Ok(()))?;
    Ok(())
}

fn check_sink_fanout(sink_count: usize) -> Result<(), Box<dyn Error>> {
    let memory = test_budget(64 * 1024 * 1024)?;
    let baseline = memory.used_bytes();
    let router = SubscriptionRouter::new(memory.clone());
    let directory = SlotDirectory::new();
    let dirty_queue = Arc::new(DirtyQueue::new());
    let device_count = 64usize;
    let points_per_device = 16usize;
    let (store, owner) = build_channel_store(
        &directory,
        &dirty_queue,
        &memory,
        1,
        device_count,
        points_per_device,
    )?;

    let policy = QueuePolicy {
        delivery_max_in_flight: 16,
        latest_capacity: 4096,
        latest_max_bytes: 64 * 1024 * 1024,
        delivery_max_payload_bytes: 256 * 1024,
        ..QueuePolicy::default()
    };
    let mut ledgers = Vec::with_capacity(sink_count);
    for idx in 0..sink_count {
        let app_id = i32::try_from(idx + 1)?;
        let sub = SubscriptionInfo::new(
            &memory,
            app_id,
            true,
            None,
            i16::try_from(sink_count - idx)?,
        )?;
        router.update(sub)?;
        let route_gen = router.app_route_generation(app_id);
        let instance = NonZeroU64::new(u64::try_from(idx + 1)?).ok_or("nonzero app instance")?;
        let mut ledger = LatestDelivery::new(policy, instance, route_gen);
        ledger.set_session(Some(SessionGeneration::initial()), Instant::now());
        ledgers.push((app_id, ledger));
    }

    let updates = 500usize;
    let mut total_deliveries = 0usize;

    for iter in 0..updates {
        let dev_idx = iter % device_count;
        let pt_idx = iter % points_per_device;
        let dev_id = 1_000_000 + i32::try_from(dev_idx + 1)?;
        let local_slot = u32::try_from(dev_idx * points_per_device + pt_idx)?;

        commit_slot_range(
            &store,
            &owner,
            local_slot,
            1,
            u64::try_from(iter + 1)?,
            |_, tick| NGValue::Float64(100.0 + (tick as f64) * 0.25),
        )?;

        let table = router.load_table();
        let targets = table.targets_for_device(dev_id);
        assert_eq!(targets.len(), sink_count);

        let version = store.load_full();
        let dirty_offsets = [u32::try_from(pt_idx)?];
        let canonical = CanonicalSampleBatch::from_state_version(
            &version,
            dev_id,
            ReportType::Change,
            Some(&dirty_offsets),
        )
        .ok_or("canonical batch must build for changed slot")?;
        assert_eq!(canonical.entries.len(), 1);
        assert_eq!(canonical.entries[0].device_id, dev_id);

        let now = Instant::now();
        for target in targets {
            let slot_idx = usize::try_from(target.app_id - 1)?;
            let ledger = &mut ledgers[slot_idx].1;
            assert!(ledger.admit(&canonical, now)?);
        }
        for (_, other) in ledgers.iter().skip(1) {
            assert!(
                ledgers[0]
                    .1
                    .shares_point_entry_with(other, canonical.entries[0].point_key),
                "all sinks must share the same canonical point entry"
            );
        }
        for (_, ledger) in &mut ledgers {
            let req = ledger.next_attempt(now).ok_or("missing fanout delivery")?;
            let outcome = ledger.complete(
                req.delivery_id,
                req.fencing,
                &acknowledged_receipt(req.delivery_id),
                now,
            );
            assert_eq!(outcome, CompletionOutcome::Confirmed);
            total_deliveries += 1;
        }
    }
    assert_eq!(total_deliveries, updates * sink_count);

    router.clear();
    drop(ledgers);
    drop(store);
    drop(dirty_queue);
    drop(router);
    let post_drop_leak = memory.used_bytes().saturating_sub(baseline);
    assert_eq!(
        post_drop_leak, 0,
        "northward fanout must return 100% ByteBudget on drop"
    );
    Ok(())
}

fn check_slow_sink_isolation(
    sink_count: usize,
    point_index: impl Fn(usize) -> usize,
    expected_points: usize,
) -> Result<(), Box<dyn Error>> {
    assert!(sink_count >= 2);
    let healthy_count = sink_count - 1;
    let route_gen = RouteGeneration::initial();
    let policy = QueuePolicy {
        delivery_max_in_flight: 4,
        delivery_retry_ms: 250,
        latest_capacity: 2048,
        latest_max_bytes: 32 * 1024 * 1024,
        delivery_max_payload_bytes: 256 * 1024,
        ..QueuePolicy::default()
    };

    let mut healthy = Vec::with_capacity(healthy_count);
    for idx in 0..healthy_count {
        let instance = NonZeroU64::new(u64::try_from(idx + 1)?).ok_or("nonzero instance")?;
        let mut ledger = LatestDelivery::new(policy, instance, route_gen);
        ledger.set_session(Some(SessionGeneration::initial()), Instant::now());
        healthy.push(ledger);
    }
    let degraded_instance =
        NonZeroU64::new(u64::try_from(sink_count)?).ok_or("nonzero instance")?;
    let mut degraded = LatestDelivery::new(policy, degraded_instance, route_gen);
    degraded.set_session(Some(SessionGeneration::initial()), Instant::now());

    let updates = 300usize;
    let mut healthy_deliveries = 0usize;
    let mut healthy_blocked = 0usize;
    let mut offered = HashSet::new();
    let mut timed_out = 0;
    let mut degraded_retry_max = 0usize;
    let base_time = Instant::now();

    for iter in 0..updates {
        let now = base_time + Duration::from_millis(u64::try_from(iter)?);
        let dev_id = i32::try_from((iter % 32) + 1)?;
        let pt_id = i32::try_from(point_index(iter) + 1)?;
        let now_utc = Utc::now();
        let sample = PointSample::observed(
            pt_id,
            Arc::from(format!("p-{pt_id}")),
            NGValue::Int64(i64::try_from(iter + 1)?),
            now_utc,
        );
        let batch = CanonicalSampleBatch::from_test_parts(
            dev_id,
            &format!("dev-{dev_id}"),
            now_utc,
            SnapshotScope::Telemetry,
            HashMap::new(),
            vec![(sample, u64::try_from(iter + 1)?, 0)],
        )?;

        // Degraded sink experiences timeouts and repair deferrals independently.
        offered.insert(batch.entries[0].point_key);
        let admitted_degraded = degraded.admit(&batch, now)?;
        if !admitted_degraded {
            degraded.mark_repair_device(dev_id);
        }
        if let Some(req) = degraded.next_attempt(now) {
            let outcome = degraded.complete(
                req.delivery_id,
                req.fencing,
                &Err(DeliveryError::TimedOut.into()),
                now,
            );
            assert_eq!(outcome, CompletionOutcome::Retry);
            timed_out += 1;
        }
        if iter == 0 {
            assert_eq!(
                degraded.next_retry_deadline(),
                Some(now + Duration::from_millis(policy.delivery_retry_ms))
            );
            assert!(degraded.next_attempt(now).is_none());
        }
        if iter % 50 == 25 {
            degraded.mark_repair_device(dev_id);
        }
        let timers = degraded.retry_timer_count();
        assert!(
            timers <= offered.len(),
            "more retry timers than distinct points"
        );
        degraded_retry_max = degraded_retry_max.max(timers);

        // Healthy sinks remain completely unblocked and deliver 100% of updates immediately.
        for ledger in &mut healthy {
            assert!(!ledger.has_repair_devices());
            if !ledger.admit(&batch, now)? {
                healthy_blocked += 1;
                continue;
            }
            let Some(req) = ledger.next_attempt(now) else {
                healthy_blocked += 1;
                continue;
            };
            let outcome = ledger.complete(
                req.delivery_id,
                req.fencing,
                &acknowledged_receipt(req.delivery_id),
                now,
            );
            assert_eq!(outcome, CompletionOutcome::Confirmed);
            healthy_deliveries += 1;
        }
    }
    let healthy_expected = updates * healthy_count;
    assert_eq!(
        healthy_blocked, 0,
        "slow sink must never block healthy sinks"
    );
    assert_eq!(healthy_deliveries, healthy_expected);
    assert_eq!(offered.len(), expected_points);
    assert!(timed_out > 0, "the degraded sink must attempt delivery");
    assert!(
        degraded_retry_max > 0,
        "the degraded sink must schedule retries"
    );
    assert!(degraded.has_repair_devices());
    assert!(healthy.iter().all(|l| !l.has_repair_devices()));
    Ok(())
}

#[test]
fn large_batches_allow_other_devices_to_progress_and_retries_replace_timers(
) -> Result<(), Box<dyn Error>> {
    let route_gen = RouteGeneration::initial();
    let policy = QueuePolicy {
        delivery_max_in_flight: 16,
        delivery_retry_ms: 500,
        latest_capacity: 4096,
        latest_max_bytes: 64 * 1024 * 1024,
        delivery_max_payload_bytes: 512 * 1024,
        ..QueuePolicy::default()
    };
    let mut ledger = LatestDelivery::new(policy, NonZeroU64::MIN, route_gen);
    let t0 = Instant::now();
    ledger.set_session(Some(SessionGeneration::initial()), t0);

    // 1 large 1,024-point device admitted BEFORE 64 small 1-point devices.
    let now_utc = Utc::now();
    let large_samples: Vec<(PointSample, u64, u64)> = (1..=1024i32)
        .map(|id| {
            (
                PointSample::observed(
                    id,
                    Arc::from(format!("lp-{id}")),
                    NGValue::Int64(i64::from(id)),
                    now_utc,
                ),
                1,
                0,
            )
        })
        .collect();
    let large_batch = CanonicalSampleBatch::from_test_parts(
        10_000,
        "large-device",
        now_utc,
        SnapshotScope::Telemetry,
        HashMap::new(),
        large_samples,
    )?;
    assert!(ledger.admit(&large_batch, t0)?);

    for small_dev in 1..=64i32 {
        let small = CanonicalSampleBatch::from_test_parts(
            small_dev,
            &format!("small-{small_dev}"),
            now_utc,
            SnapshotScope::Telemetry,
            HashMap::new(),
            vec![(
                PointSample::observed(1, Arc::from("sp-1"), NGValue::Int64(42), now_utc),
                1,
                0,
            )],
        )?;
        assert!(ledger.admit(&small, t0)?);
    }

    let mut large_quanta = 0usize;
    let mut small_before_large_done = 0usize;
    while let Some(req) = ledger.next_attempt(t0) {
        if req.data.view().device_id() == 10_000 {
            large_quanta += 1;
        } else if large_quanta < 4 {
            small_before_large_done += 1;
        }
        let outcome = ledger.complete(
            req.delivery_id,
            req.fencing,
            &acknowledged_receipt(req.delivery_id),
            t0,
        );
        assert_eq!(outcome, CompletionOutcome::Confirmed);
    }
    assert_eq!(large_quanta, 4);
    assert_eq!(
        small_before_large_done, 64,
        "all 64 small devices must dispatch before large device monopolizes all 4 quanta"
    );

    // RetryTimerIndex scale: schedule 512 points with staggered retry deadlines; only 1 due at t0+500ms.
    let mut retry_ledger = LatestDelivery::new(
        QueuePolicy {
            delivery_max_in_flight: 16,
            delivery_retry_ms: 500,
            latest_capacity: 4096,
            latest_max_bytes: 64 * 1024 * 1024,
            delivery_max_payload_bytes: 256 * 1024,
            ..QueuePolicy::default()
        },
        NonZeroU64::MIN,
        route_gen,
    );
    retry_ledger.set_session(Some(SessionGeneration::initial()), t0);

    for idx in 0..512i32 {
        let dev = idx + 1;
        let b = CanonicalSampleBatch::from_test_parts(
            dev,
            &format!("rdev-{dev}"),
            now_utc,
            SnapshotScope::Telemetry,
            HashMap::new(),
            vec![(
                PointSample::observed(1, Arc::from("p1"), NGValue::Int64(i64::from(dev)), now_utc),
                1,
                0,
            )],
        )?;
        assert!(retry_ledger.admit(&b, t0)?);
        let req = retry_ledger
            .next_attempt(t0)
            .ok_or("initial retry attempt")?;
        let fail_at = t0 + Duration::from_millis(u64::try_from(idx * 2)?);
        retry_ledger.complete(
            req.delivery_id,
            req.fencing,
            &Err(DeliveryError::TimedOut.into()),
            fail_at,
        );
    }
    assert_eq!(retry_ledger.retry_timer_count(), 512);

    for probe in 0..200u64 {
        let due_at = retry_ledger
            .next_retry_deadline()
            .ok_or("expected scheduled retry deadline")?;
        let req = retry_ledger
            .next_attempt(due_at)
            .ok_or("earliest due entry must pop")?;
        retry_ledger.complete(
            req.delivery_id,
            req.fencing,
            &Err(DeliveryError::TimedOut.into()),
            due_at + Duration::from_millis(probe % 3 + 1),
        );
    }
    let retry_len = retry_ledger.retry_timer_count();
    assert_eq!(
        retry_len, 512,
        "re-arming must replace existing timer with 0 duplicates"
    );
    Ok(())
}

#[test]
fn route_churn_preserves_snapshots_and_rejects_obsolete_acks() -> Result<(), Box<dyn Error>> {
    let memory = test_budget(16 * 1024 * 1024)?;
    let baseline = memory.used_bytes();
    let router = SubscriptionRouter::new(memory.clone());
    let sub_init = SubscriptionInfo::new(&memory, 1, false, Some(&[10, 20]), 10)?;
    router.update(sub_init)?;

    thread::scope(|scope| -> Result<(), Box<dyn Error>> {
        let (stop, stopping) = sync_channel::<()>(0);
        let (report, observed) = sync_channel(0);
        let r_reader = &router;
        let mut previous = router.route_generation();
        scope.spawn(move || {
            while matches!(stopping.try_recv(), Err(TryRecvError::Empty)) {
                let table = r_reader.load_table();
                let generation = table.route_generation;
                assert!(generation >= previous, "route generation moved backwards");
                let t10 = table.targets_for_device(10);
                let t20 = table.targets_for_device(20);
                assert_eq!(t10.len(), 1);
                assert_eq!(t10[0].app_id, 1);
                assert_eq!(t10[0].route_generation, generation);
                assert!(table.permits(1, 10));
                if table.permits(1, 20) {
                    assert_eq!(t20, t10);
                } else {
                    assert!(t20.is_empty());
                }
                if generation != previous {
                    if report.send((generation, !t20.is_empty())).is_err() {
                        return;
                    }
                    previous = generation;
                }
            }
        });

        let mut ledger = LatestDelivery::new(
            QueuePolicy::default(),
            NonZeroU64::MIN,
            router.app_route_generation(1),
        );
        let now = Instant::now();
        ledger.set_session(Some(SessionGeneration::initial()), now);

        let churn_ops = 100usize;
        let mut obsolete_acks = 0usize;
        for step in 0..churn_ops {
            let now_utc = Utc::now();
            let batch = CanonicalSampleBatch::from_test_parts(
                20,
                "dev-20",
                now_utc,
                SnapshotScope::Telemetry,
                HashMap::new(),
                vec![(
                    PointSample::observed(
                        1,
                        Arc::from("p1"),
                        NGValue::Int64(i64::try_from(step + 1)?),
                        now_utc,
                    ),
                    u64::try_from(step + 1)?,
                    0,
                )],
            )?;
            assert!(ledger.admit(&batch, now)?);
            let in_flight = ledger
                .next_attempt(now)
                .ok_or("expected in-flight attempt")?;

            // Rotate route removing device 20, then re-adding [10, 20].
            let sub_narrow = SubscriptionInfo::new(&memory, 1, false, Some(&[10]), 10)?;
            router.update(sub_narrow)?;
            let narrow_gen = router.app_route_generation(1);
            assert_eq!(
                observed.recv_timeout(Duration::from_secs(5))?,
                (narrow_gen, false)
            );
            ledger.revoke_scope(narrow_gen, |d| d == 10, now);

            let late = ledger.complete(
                in_flight.delivery_id,
                in_flight.fencing,
                &acknowledged_receipt(in_flight.delivery_id),
                now,
            );
            if late == CompletionOutcome::Obsolete {
                obsolete_acks += 1;
            }

            let sub_wide = SubscriptionInfo::new(&memory, 1, false, Some(&[10, 20]), 10)?;
            router.update(sub_wide)?;
            let wide_gen = router.app_route_generation(1);
            assert_eq!(
                observed.recv_timeout(Duration::from_secs(5))?,
                (wide_gen, true)
            );
            ledger.set_route_generation(wide_gen, now);
        }
        assert_eq!(obsolete_acks, churn_ops);
        drop(stop);
        Ok(())
    })?;

    router.clear();
    drop(router);
    let post_drop_leak = memory.used_bytes().saturating_sub(baseline);
    assert_eq!(post_drop_leak, 0);
    Ok(())
}

#[test]
fn observation_returns_multi_version_deltas_and_promotes_bulk_updates() -> Result<(), Box<dyn Error>>
{
    let memory = test_budget(32 * 1024 * 1024)?;
    let baseline = memory.used_bytes();
    let directory = SlotDirectory::new();
    let dirty_queue = Arc::new(DirtyQueue::new());
    let (store, owner) = build_channel_store(&directory, &dirty_queue, &memory, 1, 1, 100)?;
    let dev_id = 1_000_001;

    // Populate all 100 points at baseline version.
    commit_slot_range(&store, &owner, 0, 100, 1, |slot, _| {
        NGValue::Float64(f64::from(slot))
    })?;

    let v_base = store.load_full();
    let initial_obs =
        VersionedDeviceState::observe(Arc::clone(&v_base), dev_id, ObservationSlots::All, None)
            .ok_or("expected initial snapshot")?;
    let base_cursor = match initial_obs {
        DeviceObservation::Snapshot(state) => {
            assert_eq!(state.scope_count(SnapshotScope::Telemetry), 100);
            ObservationCursor {
                activation_generation: state.activation_generation(),
                version: state.version(),
            }
        }
        _ => return Err("initial observation must be Snapshot".into()),
    };

    for _ in 0..200 {
        let obs = VersionedDeviceState::observe(
            Arc::clone(&v_base),
            dev_id,
            ObservationSlots::All,
            Some(base_cursor),
        );
        assert!(matches!(obs, Some(DeviceObservation::Unchanged)));
    }

    // The cursor predates both updates, so the delta must include both points.
    for iter in 0..200u64 {
        let snap_before = store.load_full();
        let cursor =
            match VersionedDeviceState::observe(snap_before, dev_id, ObservationSlots::All, None) {
                Some(DeviceObservation::Snapshot(s)) => ObservationCursor {
                    activation_generation: s.activation_generation(),
                    version: s.version(),
                },
                _ => return Err("missing cursor".into()),
            };

        commit_slot_range(&store, &owner, 0, 1, iter * 2 + 2, |_, tick| {
            NGValue::Float64(1000.0 + (tick as f64))
        })?;

        commit_slot_range(&store, &owner, 1, 1, iter * 2 + 3, |_, tick| {
            NGValue::Float64(2000.0 + (tick as f64))
        })?;

        let snap_after = store.load_full();
        let obs =
            VersionedDeviceState::observe(snap_after, dev_id, ObservationSlots::All, Some(cursor));
        match obs {
            Some(DeviceObservation::Delta {
                base_version,
                state,
            }) => {
                assert_eq!(base_version, cursor.version);
                assert_eq!(state.scope_count(SnapshotScope::Telemetry), 2);
            }
            _ => return Err("multi-version A+B update must produce exact 2-point Delta".into()),
        }
    }

    // Mutate 40/100 points (>30%) and verify automatic full Snapshot promotion.
    let pre_bulk = store.load_full();
    let pre_cursor =
        match VersionedDeviceState::observe(pre_bulk, dev_id, ObservationSlots::All, None) {
            Some(DeviceObservation::Snapshot(s)) => ObservationCursor {
                activation_generation: s.activation_generation(),
                version: s.version(),
            },
            _ => return Err("missing pre-bulk cursor".into()),
        };
    commit_slot_range(&store, &owner, 0, 40, 10_000, |slot, _| {
        NGValue::Float64(9999.0 + f64::from(slot))
    })?;
    let post_bulk = store.load_full();
    let fallback_triggered = matches!(
        VersionedDeviceState::observe(post_bulk, dev_id, ObservationSlots::All, Some(pre_cursor)),
        Some(DeviceObservation::Snapshot(_))
    );
    assert!(fallback_triggered, ">30% change must promote to Snapshot");

    drop(v_base);
    drop(store);
    drop(dirty_queue);
    let post_drop_leak = memory.used_bytes().saturating_sub(baseline);
    assert_eq!(post_drop_leak, 0);
    Ok(())
}

#[test]
fn delivery_northward_fanout_and_isolation_matrix() -> Result<(), Box<dyn Error>> {
    for sinks in [1usize, 4, 16] {
        check_sink_fanout(sinks)?;
    }
    for sinks in [4usize, 16] {
        // Repeat the same points during backoff, then exercise all eight points per device.
        check_slow_sink_isolation(sinks, |i| i % 8, 32)?;
        check_slow_sink_isolation(sinks, |i| (i / 32) % 8, 32 * 8)?;
    }
    Ok(())
}
