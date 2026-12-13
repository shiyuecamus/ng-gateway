//! Release performance profiler for collection dense state, CoW snapshots, and dirty queue.
//!
//! Invoked by `cargo xtask verify performance --suite components` against the compiled Release
//! test binary so every measurement reflects real workspace optimization flags,
//! physical `ByteBudget` leases, and hierarchical dirty-bitmap scan counts.

use super::{
    dirty::DirtyQueue,
    slots::{ChannelActivationInput, DeviceActivationInput, SlotDirectory},
    ChannelStateStore, StagedSlotUpdate,
};
use crate::southward::ingress::capacity::{ChannelRetainedBudget, RetainedStateQuotaOwner};
use arc_swap::ArcSwap;
use chrono::Utc;
use ng_gateway_domain::settings::SouthwardRetainedStateLimits;
use ng_gateway_models::{
    sample::PointSample,
    value::{binary::BinaryValue, data_type::DataType, NGValue},
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    southward::{
        types::{AccessMode, DataPointType, ReportType, Status},
        RuntimeDevice, RuntimePoint,
    },
    transform::Transform,
};
use serde_json::{json, Value as JsonValue};
use std::{
    env,
    error::Error,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::Instant,
};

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
        "collection-profile"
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

struct LatencySummary {
    p50_ns: u64,
    p95_ns: u64,
    p99_ns: u64,
    max_ns: u64,
    ops_per_sec: f64,
}

fn summarize_latencies(mut samples_ns: Vec<u64>, total_elapsed_ns: u64) -> LatencySummary {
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
        (samples_ns.len() as f64) * 1_000_000_000.0 / (total_elapsed_ns as f64)
    };
    LatencySummary {
        p50_ns: pick(50),
        p95_ns: pick(95),
        p99_ns: pick(99),
        max_ns: samples_ns.last().copied().unwrap_or(0),
        ops_per_sec,
    }
}

fn new_profile_budget(extra_bytes: usize) -> Result<ByteBudget, Box<dyn Error>> {
    let root = ByteBudget::control_bytes()?;
    let total = root
        .checked_add(extra_bytes)
        .ok_or("profile byte budget overflow")?;
    Ok(ByteBudget::try_new(total)?)
}

fn build_channel_store(
    directory: &SlotDirectory,
    dirty_queue: &Arc<DirtyQueue>,
    memory: &ByteBudget,
    channel_id: i32,
    device_count: usize,
    points_per_device: usize,
    data_type: DataType,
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
                data_type,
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
            points: pts,
        })
        .collect();
    let outcome = directory.activate_channel(ChannelActivationInput {
        channel_id,
        channel_name: "collection-profile",
        report_type: ReportType::Change,
        devices: inputs,
    })?;
    dirty_queue.activate_channel(
        &outcome.topology,
        &outcome.retired_devices,
        outcome.device_slot_capacity,
    );
    let quota_owner = RetainedStateQuotaOwner::new(SouthwardRetainedStateLimits {
        max_sample_bytes: 16 * 1024 * 1024,
        max_channel_bytes: 512 * 1024 * 1024,
        max_state_bytes: 512 * 1024 * 1024,
    })?;
    let global_logical = Arc::new(AtomicUsize::new(0));
    let channel_budget = Arc::new(ChannelRetainedBudget::new_logical());
    let store = ChannelStateStore::try_new(
        outcome.topology,
        memory.clone(),
        Arc::clone(dirty_queue),
        global_logical,
        channel_budget,
    )?;
    Ok((Arc::new(store), quota_owner))
}

fn commit_slot_range(
    store: &ChannelStateStore,
    quota_owner: &RetainedStateQuotaOwner,
    start_slot: u32,
    count: u32,
    tick: u64,
    value_fn: impl Fn(u32, u64) -> NGValue,
) -> Result<usize, Box<dyn Error>> {
    let version = store.load_full();
    let now = Utc::now();
    let mut updates = Vec::with_capacity(count as usize);
    let mut logical_sum = 0usize;
    for offset in 0..count {
        let local_slot = start_slot + offset;
        let meta = version
            .topology
            .point(local_slot)
            .ok_or("missing local slot metadata")?;
        let value = value_fn(local_slot, tick);
        let payload_bytes = match &value {
            NGValue::String(text) => text.len(),
            NGValue::Binary(bin) => bin.len(),
            _ => 0,
        };
        let logical_bytes = 128 + payload_bytes;
        logical_sum += logical_bytes;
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
            local_slot,
            local_device_idx: meta.local_device_idx,
            #[cfg(ng_measurement)]
            point_id: meta.point_id,
            next_state,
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
    Ok(logical_sum)
}

fn emit_record(record: JsonValue) {
    println!("COLLECTION_PERF_JSON:{record}");
}

fn run_fixed_dirty_scale_devices(run_idx: usize) -> Result<(), Box<dyn Error>> {
    let iterations = 64u64;
    for device_count in [100usize, 1_000, 10_000, 50_000, 100_000] {
        let memory = new_profile_budget(256 * 1024 * 1024)?;
        let baseline = memory.used_bytes();
        let dir = SlotDirectory::new();
        let queue = Arc::new(DirtyQueue::new());
        let (store, quota) =
            build_channel_store(&dir, &queue, &memory, 1, device_count, 64, DataType::UInt32)?;
        let target_slot = u32::try_from((device_count - 1) * 64 + 31)?;

        // Warmup 1 write + drain so initial page allocation is separated from steady-state CoW cost.
        commit_slot_range(&store, &quota, target_slot, 1, 1, |_, t| {
            NGValue::UInt32(t as u32)
        })?;
        let _ = queue.dequeue_batch(256);

        let mut latencies = Vec::with_capacity(iterations as usize);
        let mut words_max = 0u64;
        let mut cow_delta_max = 0usize;
        let mut peak_retained = memory.used_bytes();
        let started = Instant::now();
        for tick in 2..(2 + iterations) {
            let held_prev = store.load_full();
            let before_bytes = memory.used_bytes();
            let before_words = queue.bitmap_words_scanned();
            let t0 = Instant::now();
            commit_slot_range(&store, &quota, target_slot, 1, tick, |_, t| {
                NGValue::UInt32(t as u32)
            })?;
            let drained = queue.dequeue_batch(256);
            let elapsed = t0.elapsed().as_nanos() as u64;
            let after_bytes = memory.used_bytes();
            let words = queue.bitmap_words_scanned().saturating_sub(before_words);
            if drained.len() != 1 || drained[0].dirty_offsets != vec![31] {
                return Err("fixed-dirty scale-devices lost exact dirty offset".into());
            }
            words_max = words_max.max(words);
            let delta = after_bytes.saturating_sub(before_bytes);
            cow_delta_max = cow_delta_max.max(delta);
            peak_retained = peak_retained.max(after_bytes);
            latencies.push(elapsed);
            drop(held_prev);
        }
        let total_ns = started.elapsed().as_nanos() as u64;
        let summary = summarize_latencies(latencies, total_ns);
        let retained_before_drop = memory.used_bytes();
        drop(store);
        let post_drop_bytes = memory.used_bytes();

        emit_record(json!({
            "workload": "fixed_1_dirty_scale_devices",
            "run": run_idx,
            "devices": device_count,
            "points_per_device": 64,
            "dirty_points": 1,
            "iterations": iterations,
            "words_scanned_per_drain": words_max,
            "cow_copied_bytes_max": cow_delta_max,
            "retained_bytes_peak": peak_retained.saturating_sub(baseline),
            "retained_bytes_steady": retained_before_drop.saturating_sub(baseline),
            "post_drop_leak_bytes": post_drop_bytes.saturating_sub(baseline),
            "p50_ns": summary.p50_ns,
            "p95_ns": summary.p95_ns,
            "p99_ns": summary.p99_ns,
            "max_ns": summary.max_ns,
            "ops_per_sec": summary.ops_per_sec,
        }));
    }
    Ok(())
}

fn run_fixed_dirty_scale_points(run_idx: usize) -> Result<(), Box<dyn Error>> {
    let iterations = 64u64;
    for points_per_device in [64usize, 1_024, 16_384, 100_000] {
        let memory = new_profile_budget(256 * 1024 * 1024)?;
        let baseline = memory.used_bytes();
        let dir = SlotDirectory::new();
        let queue = Arc::new(DirtyQueue::new());
        let (store, quota) = build_channel_store(
            &dir,
            &queue,
            &memory,
            2,
            1,
            points_per_device,
            DataType::UInt32,
        )?;
        let target_slot = u32::try_from(points_per_device - 1)?;

        commit_slot_range(&store, &quota, target_slot, 1, 1, |_, t| {
            NGValue::UInt32(t as u32)
        })?;
        let _ = queue.dequeue_batch(64);

        let mut latencies = Vec::with_capacity(iterations as usize);
        let mut words_max = 0u64;
        let mut cow_delta_max = 0usize;
        let mut peak_retained = memory.used_bytes();
        let started = Instant::now();
        for tick in 2..(2 + iterations) {
            let held_prev = store.load_full();
            let before_bytes = memory.used_bytes();
            let before_words = queue.bitmap_words_scanned();
            let t0 = Instant::now();
            commit_slot_range(&store, &quota, target_slot, 1, tick, |_, t| {
                NGValue::UInt32(t as u32)
            })?;
            let drained = queue.dequeue_batch(64);
            let elapsed = t0.elapsed().as_nanos() as u64;
            let after_bytes = memory.used_bytes();
            let words = queue.bitmap_words_scanned().saturating_sub(before_words);
            if drained.len() != 1 || drained[0].dirty_offsets != vec![target_slot] {
                return Err("fixed-dirty scale-points lost exact dirty offset".into());
            }
            words_max = words_max.max(words);
            cow_delta_max = cow_delta_max.max(after_bytes.saturating_sub(before_bytes));
            peak_retained = peak_retained.max(after_bytes);
            latencies.push(elapsed);
            drop(held_prev);
        }
        let total_ns = started.elapsed().as_nanos() as u64;
        let summary = summarize_latencies(latencies, total_ns);
        let retained_steady = memory.used_bytes();
        drop(store);
        let post_drop_bytes = memory.used_bytes();

        emit_record(json!({
            "workload": "fixed_1_dirty_scale_points",
            "run": run_idx,
            "devices": 1,
            "points_per_device": points_per_device,
            "dirty_points": 1,
            "iterations": iterations,
            "words_scanned_per_drain": words_max,
            "cow_copied_bytes_max": cow_delta_max,
            "retained_bytes_peak": peak_retained.saturating_sub(baseline),
            "retained_bytes_steady": retained_steady.saturating_sub(baseline),
            "post_drop_leak_bytes": post_drop_bytes.saturating_sub(baseline),
            "p50_ns": summary.p50_ns,
            "p95_ns": summary.p95_ns,
            "p99_ns": summary.p99_ns,
            "max_ns": summary.max_ns,
            "ops_per_sec": summary.ops_per_sec,
        }));
    }
    Ok(())
}

fn run_batch_shapes(run_idx: usize) -> Result<(), Box<dyn Error>> {
    for (name, count, iterations) in [
        ("sparse_update", 1u32, 128u64),
        ("full_page_update", 64u32, 128u64),
        ("full_channel_update", 1_000u32, 64u64),
    ] {
        let memory = new_profile_budget(256 * 1024 * 1024)?;
        let baseline = memory.used_bytes();
        let dir = SlotDirectory::new();
        let queue = Arc::new(DirtyQueue::new());
        let (store, quota) =
            build_channel_store(&dir, &queue, &memory, 3, 1, 1_000, DataType::UInt32)?;
        // Populate all 1,000 slots initially.
        commit_slot_range(&store, &quota, 0, 1_000, 1, |slot, t| {
            NGValue::UInt32(slot + t as u32)
        })?;
        let _ = queue.dequeue_batch(64);

        let mut latencies = Vec::with_capacity(iterations as usize);
        let mut cow_delta_max = 0usize;
        let mut words_max = 0u64;
        let mut peak_retained = memory.used_bytes();
        let started = Instant::now();
        for tick in 2..(2 + iterations) {
            let held_prev = store.load_full();
            let before_bytes = memory.used_bytes();
            let before_words = queue.bitmap_words_scanned();
            let t0 = Instant::now();
            commit_slot_range(&store, &quota, 0, count, tick, |slot, t| {
                NGValue::UInt32(slot.wrapping_add(t as u32))
            })?;
            let drained = queue.dequeue_batch(64);
            let elapsed = t0.elapsed().as_nanos() as u64;
            let after_bytes = memory.used_bytes();
            if drained.len() != 1 || drained[0].dirty_offsets.len() != count as usize {
                return Err(format!("{name}: unexpected drained offset count").into());
            }
            words_max = words_max.max(queue.bitmap_words_scanned().saturating_sub(before_words));
            cow_delta_max = cow_delta_max.max(after_bytes.saturating_sub(before_bytes));
            peak_retained = peak_retained.max(after_bytes);
            latencies.push(elapsed);
            drop(held_prev);
        }
        let total_ns = started.elapsed().as_nanos() as u64;
        let summary = summarize_latencies(latencies, total_ns);
        drop(store);
        let post_drop_bytes = memory.used_bytes();

        emit_record(json!({
            "workload": name,
            "run": run_idx,
            "devices": 1,
            "points_per_device": 1000,
            "dirty_points": count,
            "iterations": iterations,
            "words_scanned_per_drain": words_max,
            "cow_copied_bytes_max": cow_delta_max,
            "retained_bytes_peak": peak_retained.saturating_sub(baseline),
            "post_drop_leak_bytes": post_drop_bytes.saturating_sub(baseline),
            "p50_ns": summary.p50_ns,
            "p95_ns": summary.p95_ns,
            "p99_ns": summary.p99_ns,
            "max_ns": summary.max_ns,
            "ops_per_sec": summary.ops_per_sec,
        }));
    }
    Ok(())
}

fn run_long_payload_billing(run_idx: usize) -> Result<(), Box<dyn Error>> {
    let iterations = 48u64;
    let payload_len = 32 * 1024usize;
    let memory = new_profile_budget(256 * 1024 * 1024)?;
    let baseline = memory.used_bytes();
    let dir = SlotDirectory::new();
    let queue = Arc::new(DirtyQueue::new());
    let (store, quota) = build_channel_store(&dir, &queue, &memory, 4, 1, 2, DataType::Binary)?;

    let mut latencies = Vec::with_capacity(iterations as usize);
    let mut peak_retained = baseline;
    let started = Instant::now();
    for tick in 1..=iterations {
        let t0 = Instant::now();
        let byte = (tick & 0xff) as u8;
        commit_slot_range(&store, &quota, 0, 1, tick, |_, _| {
            NGValue::Binary(BinaryValue::from(vec![byte; payload_len]))
        })?;
        let held_sample = store
            .load_full()
            .slot_by_local(0)
            .ok_or("missing long payload slot")?
            .to_point_sample();
        // Overwrite slot with new 32 KiB value while old detached sample stays alive.
        commit_slot_range(&store, &quota, 0, 1, tick + 1000, |_, _| {
            NGValue::Binary(BinaryValue::from(vec![byte.wrapping_add(1); payload_len]))
        })?;
        let both_held = memory.used_bytes().saturating_sub(baseline);
        if both_held < 2 * payload_len {
            return Err("detached long payload dropped physical billing prematurely".into());
        }
        peak_retained = peak_retained.max(memory.used_bytes());
        drop(held_sample);
        let after_old_drop = memory.used_bytes().saturating_sub(baseline);
        if after_old_drop >= both_held {
            return Err("dropping detached long payload did not return physical credit".into());
        }
        let _ = queue.dequeue_batch(16);
        latencies.push(t0.elapsed().as_nanos() as u64);
    }
    let total_ns = started.elapsed().as_nanos() as u64;
    let summary = summarize_latencies(latencies, total_ns);
    drop(store);
    let post_drop_bytes = memory.used_bytes();

    emit_record(json!({
        "workload": "long_payload_and_old_reader",
        "run": run_idx,
        "payload_bytes": payload_len,
        "iterations": iterations,
        "retained_bytes_peak": peak_retained.saturating_sub(baseline),
        "post_drop_leak_bytes": post_drop_bytes.saturating_sub(baseline),
        "p50_ns": summary.p50_ns,
        "p95_ns": summary.p95_ns,
        "p99_ns": summary.p99_ns,
        "max_ns": summary.max_ns,
        "ops_per_sec": summary.ops_per_sec,
    }));
    Ok(())
}

fn run_config_churn_concurrent_readers(run_idx: usize) -> Result<(), Box<dyn Error>> {
    let reloads = 32u64;
    let memory = new_profile_budget(256 * 1024 * 1024)?;
    let baseline = memory.used_bytes();
    let dir = Arc::new(SlotDirectory::new());
    let queue = Arc::new(DirtyQueue::new());
    let (initial_store, mut quota) =
        build_channel_store(&dir, &queue, &memory, 5, 16, 16, DataType::UInt32)?;
    let active_store = Arc::new(ArcSwap::from(initial_store));
    let stop = Arc::new(AtomicBool::new(false));
    let reads_completed = Arc::new(AtomicUsize::new(0));
    let reader_error = Arc::new(AtomicBool::new(false));

    let reader_store = Arc::clone(&active_store);
    let reader_stop = Arc::clone(&stop);
    let reader_count = Arc::clone(&reads_completed);
    let reader_err = Arc::clone(&reader_error);
    let reader = thread::spawn(move || {
        while !reader_stop.load(Ordering::Acquire) {
            let store = reader_store.load();
            let ver = store.load();
            // Atomic cross-device consistency check: either all 16 devices see the same version
            // or none have data yet (never a torn half-batch!).
            let mut seen_val: Option<u32> = None;
            for dev_idx in 0..16u32 {
                let slot = dev_idx * 16;
                if let Some(view) = ver.slot_by_local(slot) {
                    if let Some(NGValue::UInt32(v)) = view.slot.value.to_ng_value() {
                        match seen_val {
                            None => seen_val = Some(v),
                            Some(prev) if prev != v => {
                                reader_err.store(true, Ordering::Release);
                                return;
                            }
                            _ => {}
                        }
                    }
                }
            }
            reader_count.fetch_add(1, Ordering::Relaxed);
        }
    });

    let mut latencies = Vec::with_capacity(reloads as usize);
    let mut peak_retained = baseline;
    let started = Instant::now();
    for gen_idx in 1..=reloads {
        let t0 = Instant::now();
        let (next_store, next_quota) =
            build_channel_store(&dir, &queue, &memory, 5, 16, 16, DataType::UInt32)?;
        // Atomic cross-device batch writing identical value across all 16 devices.
        let version = next_store.load_full();
        let now = Utc::now();
        let mut updates = Vec::with_capacity(16);
        for dev_idx in 0..16u32 {
            let local_slot = dev_idx * 16;
            let meta = version
                .topology
                .point(local_slot)
                .ok_or("missing churn slot")?;
            let sample = PointSample::observed(
                meta.point_id,
                Arc::clone(&meta.point_key),
                NGValue::UInt32(gen_idx as u32),
                now,
            );
            let (next_state, old_bytes, changed) = next_store.project_against_version(
                &version,
                local_slot,
                meta.fixed_scope(),
                &sample,
                128,
                gen_idx,
            )?;
            updates.push(StagedSlotUpdate {
                local_slot,
                local_device_idx: meta.local_device_idx,
                #[cfg(ng_measurement)]
                point_id: meta.point_id,
                next_state,
                old_logical_bytes: old_bytes,
                new_logical_bytes: 128,
                semantic_changed: changed,
            });
        }
        next_store.commit_updates(
            &next_quota,
            updates,
            || Ok(()),
            #[cfg(ng_measurement)]
            false,
        )?;
        active_store.store(Arc::clone(&next_store));
        quota = next_quota;
        let drained = queue.dequeue_batch(64);
        if drained.len() != 16 {
            stop.store(true, Ordering::Release);
            let _ = reader.join();
            return Err("config churn did not deliver all 16 new-generation dirty devices".into());
        }
        peak_retained = peak_retained.max(memory.used_bytes());
        latencies.push(t0.elapsed().as_nanos() as u64);
    }

    stop.store(true, Ordering::Release);
    reader
        .join()
        .map_err(|_| "concurrent snapshot reader panicked")?;
    if reader_error.load(Ordering::Acquire) {
        return Err(
            "concurrent reader observed torn cross-device state during config churn".into(),
        );
    }
    let total_ns = started.elapsed().as_nanos() as u64;
    let summary = summarize_latencies(latencies, total_ns);
    drop(active_store);
    let _ = quota;
    let post_drop_bytes = memory.used_bytes();

    emit_record(json!({
        "workload": "config_churn_concurrent_readers",
        "run": run_idx,
        "reloads": reloads,
        "concurrent_reads": reads_completed.load(Ordering::Acquire),
        "torn_reads": usize::from(reader_error.load(Ordering::Acquire)),
        "retained_bytes_peak": peak_retained.saturating_sub(baseline),
        "post_drop_leak_bytes": post_drop_bytes.saturating_sub(baseline),
        "p50_ns": summary.p50_ns,
        "p95_ns": summary.p95_ns,
        "p99_ns": summary.p99_ns,
        "max_ns": summary.max_ns,
        "ops_per_sec": summary.ops_per_sec,
    }));
    Ok(())
}

#[test]
#[ignore = "invoked by xtask verify performance --suite components in Release mode"]
fn collection_state_and_dirty_performance_matrix() -> Result<(), Box<dyn Error>> {
    let run_idx = env::var("NG_COLLECTION_PERF_RUN")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1);
    run_fixed_dirty_scale_devices(run_idx)?;
    run_fixed_dirty_scale_points(run_idx)?;
    run_batch_shapes(run_idx)?;
    run_long_payload_billing(run_idx)?;
    run_config_churn_concurrent_readers(run_idx)?;
    Ok(())
}
