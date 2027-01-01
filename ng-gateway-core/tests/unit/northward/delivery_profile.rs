//! Release performance profiler for delivery compiled routing, shared canonical batches,
//! per-sink latest-state isolation, fair scheduling, bounded retry timers, and versioned observation.
//!
//! Invoked by `cargo xtask verify performance --suite components` against the compiled Release
//! test binary so every measurement reflects real workspace optimization flags and
//! exact `ByteBudget` physical memory accounting.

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
use serde_json::{json, Value as JsonValue};
use std::{
    collections::HashMap,
    env,
    error::Error,
    num::NonZeroU64,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Debug)]
struct ProfileDevice {
    id: i32,
    channel_id: i32,
    name: String,
}

impl RuntimeDevice for ProfileDevice {
    fn id(&self) -> i32 {
        self.id
    }

    fn device_name(&self) -> &str {
        &self.name
    }

    fn device_type(&self) -> &str {
        "delivery-profile"
    }

    fn channel_id(&self) -> i32 {
        self.channel_id
    }

    fn status(&self) -> Status {
        Status::Enabled
    }
}

#[derive(Debug)]
struct ProfilePoint {
    id: i32,
    device_id: i32,
    key: String,
    data_type: DataType,
    transform: Transform,
}

impl RuntimePoint for ProfilePoint {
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

struct LatencySummary {
    p50_ns: u64,
    p95_ns: u64,
    p99_ns: u64,
    ops_per_sec: f64,
}

fn summarize_latencies(
    mut samples_ns: Vec<u64>,
    total_elapsed_ns: u64,
    total_ops: usize,
) -> LatencySummary {
    samples_ns.sort_unstable();
    let pick = |pct: usize| -> u64 {
        if samples_ns.is_empty() {
            return 0;
        }
        let rank = (samples_ns.len() * pct).div_ceil(100).max(1);
        samples_ns[rank.min(samples_ns.len()) - 1]
    };
    let ops_per_sec = if total_elapsed_ns == 0 {
        0.0
    } else {
        (total_ops as f64) * 1_000_000_000.0 / (total_elapsed_ns as f64)
    };
    LatencySummary {
        p50_ns: pick(50),
        p95_ns: pick(95),
        p99_ns: pick(99),
        ops_per_sec,
    }
}

fn emit_record(record: JsonValue) {
    println!("DELIVERY_NORTHWARD_JSON:{record}");
}

fn new_profile_budget(extra_bytes: usize) -> Result<ByteBudget, Box<dyn Error>> {
    let root = ByteBudget::control_bytes()?;
    let total = root
        .checked_add(extra_bytes)
        .ok_or("profile byte budget overflow")?;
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
        devices.push(ProfileDevice {
            id: dev_id,
            channel_id,
            name: format!("dev-{dev_id}"),
        });
        let mut pts: Vec<Arc<dyn RuntimePoint>> = Vec::with_capacity(points_per_device);
        for p in 0..points_per_device {
            next_point_id += 1;
            pts.push(Arc::new(ProfilePoint {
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
        channel_name: "delivery-profile",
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
            #[cfg(ng_measurement)]
            point_id: meta.point_id,
            old_logical_bytes,
            new_logical_bytes: logical_bytes,
            semantic_changed,
        });
    }
    store.commit_updates(
        quota_owner,
        updates,
        || Ok(()),
        #[cfg(ng_measurement)]
        false,
    )?;
    Ok(())
}

fn profile_sink_fanout(run_id: usize, sink_count: usize) -> Result<(), Box<dyn Error>> {
    let memory = new_profile_budget(64 * 1024 * 1024)?;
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
    let mut route_lat = Vec::with_capacity(updates);
    let mut batch_lat = Vec::with_capacity(updates);
    let mut fanout_lat = Vec::with_capacity(updates);
    let mut batches_built = 0usize;
    let mut total_deliveries = 0usize;
    let mut shared_ptr_verified = sink_count <= 1;
    let mut peak_retained = 0usize;

    let wall_start = Instant::now();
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

        let t_route = Instant::now();
        let table = router.load_table();
        let targets = table.targets_for_device(dev_id);
        assert_eq!(targets.len(), sink_count);
        route_lat.push(u64::try_from(t_route.elapsed().as_nanos())?);

        let t_batch = Instant::now();
        let version = store.load_full();
        let dirty_offsets = [u32::try_from(pt_idx)?];
        let canonical = CanonicalSampleBatch::from_state_version(
            &version,
            dev_id,
            ReportType::Change,
            Some(&dirty_offsets),
        )
        .ok_or("canonical batch must build for changed slot")?;
        batches_built += 1;
        batch_lat.push(u64::try_from(t_batch.elapsed().as_nanos())?);

        let t_fanout = Instant::now();
        let now = Instant::now();
        for target in targets {
            let slot_idx = usize::try_from(target.app_id - 1)?;
            let ledger = &mut ledgers[slot_idx].1;
            assert!(ledger.admit(&canonical, now)?);
        }
        if sink_count > 1 && !shared_ptr_verified {
            let mut all_shared = true;
            for idx in 1..sink_count {
                if !ledgers[0]
                    .1
                    .shares_point_entry_with(&ledgers[idx].1, canonical.entries[0].point_key)
                {
                    all_shared = false;
                    break;
                }
            }
            assert!(
                all_shared,
                "all sinks must share exact CanonicalPointEntry Arc"
            );
            shared_ptr_verified = true;
        }
        for (_, ledger) in &mut ledgers {
            if let Some(req) = ledger.next_attempt(now) {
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
        fanout_lat.push(u64::try_from(t_fanout.elapsed().as_nanos())?);
        peak_retained = peak_retained.max(memory.used_bytes().saturating_sub(baseline));
    }
    let wall_ns = u64::try_from(wall_start.elapsed().as_nanos())?;
    assert_eq!(
        batches_built, updates,
        "CanonicalSampleBatch must build ONCE per device update"
    );
    assert_eq!(total_deliveries, updates * sink_count);

    // Full resource reclamation verification.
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

    let route_summary = summarize_latencies(route_lat, wall_ns, updates);
    let batch_summary = summarize_latencies(batch_lat, wall_ns, batches_built);
    let fanout_summary = summarize_latencies(fanout_lat, wall_ns, total_deliveries);

    emit_record(json!({
        "run": run_id,
        "workload": format!("sink_fanout_{sink_count}"),
        "sinks": sink_count,
        "updates": updates,
        "batches_built": batches_built,
        "total_deliveries": total_deliveries,
        "shared_arc_ptr_verified": shared_ptr_verified,
        "route_lookup_p50_ns": route_summary.p50_ns,
        "route_lookup_p99_ns": route_summary.p99_ns,
        "batch_build_p50_ns": batch_summary.p50_ns,
        "batch_build_p99_ns": batch_summary.p99_ns,
        "fanout_p50_ns": fanout_summary.p50_ns,
        "fanout_p95_ns": fanout_summary.p95_ns,
        "fanout_p99_ns": fanout_summary.p99_ns,
        "ops_per_sec": (fanout_summary.ops_per_sec * 100.0).round() / 100.0,
        "peak_retained_bytes": peak_retained,
        "post_drop_leak_bytes": post_drop_leak
    }));
    Ok(())
}

fn profile_slow_sink_isolation(run_id: usize, sink_count: usize) -> Result<(), Box<dyn Error>> {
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
    let mut healthy_lat = Vec::with_capacity(updates);
    let mut degraded_retry_max = 0usize;
    let base_time = Instant::now();
    let wall_start = Instant::now();

    for iter in 0..updates {
        let now = base_time + Duration::from_millis(u64::try_from(iter)?);
        let dev_id = i32::try_from((iter % 32) + 1)?;
        let pt_id = i32::try_from((iter % 8) + 1)?;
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
        }
        if iter % 50 == 25 {
            degraded.mark_repair_device(dev_id);
        }
        degraded_retry_max = degraded_retry_max.max(degraded.retry_timer_count());

        // Healthy sinks remain completely unblocked and deliver 100% of updates immediately.
        let t_healthy = Instant::now();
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
        healthy_lat.push(u64::try_from(t_healthy.elapsed().as_nanos())?);
    }
    let wall_ns = u64::try_from(wall_start.elapsed().as_nanos())?;
    let healthy_expected = updates * healthy_count;
    assert_eq!(
        healthy_blocked, 0,
        "slow sink must never block healthy sinks"
    );
    assert_eq!(healthy_deliveries, healthy_expected);
    assert!(
        degraded_retry_max <= 32 * 8,
        "retry timers must stay bounded <= unique points"
    );
    assert!(degraded.has_repair_devices());
    assert!(healthy.iter().all(|l| !l.has_repair_devices()));

    let healthy_summary = summarize_latencies(healthy_lat, wall_ns, healthy_deliveries);

    emit_record(json!({
        "run": run_id,
        "workload": format!("slow_sink_isolation_{sink_count}"),
        "sinks": sink_count,
        "healthy_sinks": healthy_count,
        "healthy_deliveries": healthy_deliveries,
        "healthy_expected": healthy_expected,
        "healthy_blocked_events": healthy_blocked,
        "healthy_p50_ns": healthy_summary.p50_ns,
        "healthy_p99_ns": healthy_summary.p99_ns,
        "ops_per_sec": (healthy_summary.ops_per_sec * 100.0).round() / 100.0,
        "degraded_retry_timers_max": degraded_retry_max,
        "degraded_retry_timers_bound": 32 * 8,
    }));
    Ok(())
}

fn profile_group_fair_and_retry_index(run_id: usize) -> Result<(), Box<dyn Error>> {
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

    // Measure 200 due probes popping only the 1 earliest due entry and re-failing it (O(log D)).
    let mut probe_lat = Vec::with_capacity(200);
    let wall_start = Instant::now();
    for probe in 0..200u64 {
        let due_at = retry_ledger
            .next_retry_deadline()
            .ok_or("expected scheduled retry deadline")?;
        let t_p = Instant::now();
        let req = retry_ledger
            .next_attempt(due_at)
            .ok_or("earliest due entry must pop")?;
        retry_ledger.complete(
            req.delivery_id,
            req.fencing,
            &Err(DeliveryError::TimedOut.into()),
            due_at + Duration::from_millis(probe % 3 + 1),
        );
        probe_lat.push(u64::try_from(t_p.elapsed().as_nanos())?);
    }
    let wall_ns = u64::try_from(wall_start.elapsed().as_nanos())?;
    let retry_len = retry_ledger.retry_timer_count();
    assert_eq!(
        retry_len, 512,
        "re-arming must replace existing timer with 0 duplicates"
    );
    let probe_summary = summarize_latencies(probe_lat, wall_ns, 200);

    emit_record(json!({
        "run": run_id,
        "workload": "group_fair_and_retry_index",
        "small_devices_before_large_finishes": small_before_large_done,
        "retry_timers_active": retry_len,
        "retry_due_probe_p50_ns": probe_summary.p50_ns,
        "retry_due_probe_p99_ns": probe_summary.p99_ns,
        "ops_per_sec": (probe_summary.ops_per_sec * 100.0).round() / 100.0,
    }));
    Ok(())
}

fn profile_route_churn_and_fencing(run_id: usize) -> Result<(), Box<dyn Error>> {
    let memory = new_profile_budget(16 * 1024 * 1024)?;
    let baseline = memory.used_bytes();
    let router = Arc::new(SubscriptionRouter::new(memory.clone()));
    let stop = Arc::new(AtomicBool::new(false));
    let torn = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));

    let sub_init = SubscriptionInfo::new(&memory, 1, false, Some(&[10, 20]), 10)?;
    router.update(sub_init)?;

    let r_reader = Arc::clone(&router);
    let stop_reader = Arc::clone(&stop);
    let torn_reader = Arc::clone(&torn);
    let reads_reader = Arc::clone(&reads);
    let handle = thread::spawn(move || {
        let mut last_gen = 0u64;
        while !stop_reader.load(Ordering::Acquire) {
            let table = r_reader.load_table();
            let current_gen = table.route_generation.get();
            if current_gen < last_gen {
                torn_reader.fetch_add(1, Ordering::Relaxed);
            }
            last_gen = current_gen;
            let t10 = table.targets_for_device(10);
            let t20 = table.targets_for_device(20);
            // Under alternating [10,20] vs [10], device 10 is ALWAYS permitted while route exists.
            if t10.is_empty() && !t20.is_empty() {
                torn_reader.fetch_add(1, Ordering::Relaxed);
            }
            reads_reader.fetch_add(1, Ordering::Relaxed);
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
    let wall_start = Instant::now();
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
        ledger.set_route_generation(router.app_route_generation(1), now);
    }
    let wall_ns = u64::try_from(wall_start.elapsed().as_nanos())?;
    stop.store(true, Ordering::Release);
    handle.join().map_err(|_| "route reader thread panicked")?;

    let torn_reads = torn.load(Ordering::Relaxed);
    let total_reads = reads.load(Ordering::Relaxed);
    assert_eq!(torn_reads, 0, "compiled route snapshots must never tear");
    assert_eq!(obsolete_acks, churn_ops);

    router.clear();
    drop(ledger);
    drop(router);
    let post_drop_leak = memory.used_bytes().saturating_sub(baseline);
    assert_eq!(post_drop_leak, 0);

    emit_record(json!({
        "run": run_id,
        "workload": "route_churn_and_fencing",
        "churn_ops": churn_ops,
        "concurrent_reads": total_reads,
        "torn_reads": torn_reads,
        "obsolete_acks_rejected": obsolete_acks,
        "ops_per_sec": ((churn_ops as f64) * 1_000_000_000.0 / (wall_ns.max(1) as f64) * 100.0).round() / 100.0,
        "post_drop_leak_bytes": post_drop_leak
    }));
    Ok(())
}

fn profile_observation_multi_version_delta(run_id: usize) -> Result<(), Box<dyn Error>> {
    let memory = new_profile_budget(32 * 1024 * 1024)?;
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

    // Measure O(1) Unchanged check latency.
    let mut unchanged_lat = Vec::with_capacity(200);
    for _ in 0..200 {
        let t0 = Instant::now();
        let obs = VersionedDeviceState::observe(
            Arc::clone(&v_base),
            dev_id,
            ObservationSlots::All,
            Some(base_cursor),
        );
        assert!(matches!(obs, Some(DeviceObservation::Unchanged)));
        unchanged_lat.push(u64::try_from(t0.elapsed().as_nanos())?);
    }

    // Mutate A in v+1 and B in v+2, then observe from base_cursor -> exact 2-point Delta!
    let mut delta_lat = Vec::with_capacity(200);
    let mut delta_emitted_points = 0usize;
    let wall_start = Instant::now();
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

        // Step 1: update point A (slot 0).
        commit_slot_range(&store, &owner, 0, 1, iter * 2 + 2, |_, tick| {
            NGValue::Float64(1000.0 + (tick as f64))
        })?;

        // Step 2: update point B (slot 1).
        commit_slot_range(&store, &owner, 1, 1, iter * 2 + 3, |_, tick| {
            NGValue::Float64(2000.0 + (tick as f64))
        })?;

        let snap_after = store.load_full();
        let t0 = Instant::now();
        let obs =
            VersionedDeviceState::observe(snap_after, dev_id, ObservationSlots::All, Some(cursor));
        delta_lat.push(u64::try_from(t0.elapsed().as_nanos())?);
        match obs {
            Some(DeviceObservation::Delta {
                base_version,
                state,
            }) => {
                assert_eq!(base_version, cursor.version);
                delta_emitted_points = state.scope_count(SnapshotScope::Telemetry);
                assert_eq!(delta_emitted_points, 2);
            }
            _ => return Err("multi-version A+B update must produce exact 2-point Delta".into()),
        }
    }
    let wall_ns = u64::try_from(wall_start.elapsed().as_nanos())?;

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

    let unchanged_summary = summarize_latencies(unchanged_lat, wall_ns, 200);
    let delta_summary = summarize_latencies(delta_lat, wall_ns, 200);

    emit_record(json!({
        "run": run_id,
        "workload": "observation_multi_version_delta",
        "unchanged_p50_ns": unchanged_summary.p50_ns,
        "unchanged_p99_ns": unchanged_summary.p99_ns,
        "delta_2pt_p50_ns": delta_summary.p50_ns,
        "delta_2pt_p99_ns": delta_summary.p99_ns,
        "delta_emitted_points": delta_emitted_points,
        "snapshot_fallback_triggered": fallback_triggered,
        "post_drop_leak_bytes": post_drop_leak
    }));
    Ok(())
}

#[test]
#[ignore = "Release delivery northward performance profiler invoked by xtask verify performance --suite components"]
fn delivery_northward_fanout_and_isolation_matrix() -> Result<(), Box<dyn Error>> {
    let run_id = env::var("NG_DELIVERY_PERF_RUN")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1);

    for sinks in [1usize, 4, 16] {
        profile_sink_fanout(run_id, sinks)?;
    }
    for sinks in [4usize, 16] {
        profile_slow_sink_isolation(run_id, sinks)?;
    }
    profile_group_fair_and_retry_index(run_id)?;
    profile_route_churn_and_fencing(run_id)?;
    profile_observation_multi_version_delta(run_id)?;
    Ok(())
}
