//! Atomic publication, dirty offsets, and retained ownership under concurrent reads.

use super::{
    directory::SlotMutation,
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
    value::{binary::BinaryValue, data_type::DataType, range::NumericBound, NGValue},
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    southward::{
        types::{AccessMode, DataPointType, ReportType, Status},
        RuntimeDevice, RuntimePoint,
    },
    transform::Transform,
};
use std::{
    error::Error,
    sync::{
        atomic::AtomicUsize,
        mpsc::{sync_channel, TryRecvError},
        Arc,
    },
    thread,
    time::Duration,
};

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
        "collection-test"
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
        channel_name: "collection-test",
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
) -> Result<(), Box<dyn Error>> {
    let version = store.load_full();
    let now = Utc::now();
    let mut updates = Vec::with_capacity(count as usize);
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

#[test]
#[ignore = "builds up to 100,000 devices with 6.4 million points"]
fn fixed_dirty_scale_devices() -> Result<(), Box<dyn Error>> {
    let iterations = 64u64;
    for device_count in [100usize, 1_000, 10_000, 50_000, 100_000] {
        let memory = test_budget(256 * 1024 * 1024)?;
        let dir = SlotDirectory::new();
        let queue = Arc::new(DirtyQueue::new());
        let (store, quota) =
            build_channel_store(&dir, &queue, &memory, 1, device_count, 64, DataType::UInt32)?;
        let target_slot = u32::try_from((device_count - 1) * 64 + 31)?;

        commit_slot_range(&store, &quota, target_slot, 1, 1, |_, t| {
            NGValue::UInt32(t as u32)
        })?;
        let _ = queue.dequeue_batch(256);

        for tick in 2..(2 + iterations) {
            let held_prev = store.load_full();
            commit_slot_range(&store, &quota, target_slot, 1, tick, |_, t| {
                NGValue::UInt32(t as u32)
            })?;
            let drained = queue.dequeue_batch(256);
            if drained.len() != 1 || drained[0].dirty_offsets != vec![31] {
                return Err("fixed-dirty scale-devices lost exact dirty offset".into());
            }
            drop(held_prev);
        }
    }
    Ok(())
}

#[test]
fn fixed_dirty_scale_points() -> Result<(), Box<dyn Error>> {
    let iterations = 64u64;
    for points_per_device in [64usize, 1_024, 16_384, 100_000] {
        let memory = test_budget(256 * 1024 * 1024)?;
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

        for tick in 2..(2 + iterations) {
            let held_prev = store.load_full();
            commit_slot_range(&store, &quota, target_slot, 1, tick, |_, t| {
                NGValue::UInt32(t as u32)
            })?;
            let drained = queue.dequeue_batch(64);
            if drained.len() != 1 || drained[0].dirty_offsets != vec![target_slot] {
                return Err("fixed-dirty scale-points lost exact dirty offset".into());
            }
            drop(held_prev);
        }
    }
    Ok(())
}

#[test]
fn dirty_batch_shapes() -> Result<(), Box<dyn Error>> {
    for (name, count, iterations) in [
        ("sparse_update", 1u32, 128u64),
        ("full_page_update", 64u32, 128u64),
        ("full_channel_update", 1_000u32, 64u64),
    ] {
        let memory = test_budget(256 * 1024 * 1024)?;
        let dir = SlotDirectory::new();
        let queue = Arc::new(DirtyQueue::new());
        let (store, quota) =
            build_channel_store(&dir, &queue, &memory, 3, 1, 1_000, DataType::UInt32)?;
        // Populate all 1,000 slots initially.
        commit_slot_range(&store, &quota, 0, 1_000, 1, |slot, t| {
            NGValue::UInt32(slot + t as u32)
        })?;
        let _ = queue.dequeue_batch(64);

        for tick in 2..(2 + iterations) {
            let held_prev = store.load_full();
            commit_slot_range(&store, &quota, 0, count, tick, |slot, t| {
                NGValue::UInt32(slot.wrapping_add(t as u32))
            })?;
            let drained = queue.dequeue_batch(64);
            if drained.len() != 1 || drained[0].dirty_offsets.len() != count as usize {
                return Err(format!("{name}: unexpected drained offset count").into());
            }
            drop(held_prev);
        }
    }
    Ok(())
}

#[test]
fn detached_payload_retains_credit_until_dropped() -> Result<(), Box<dyn Error>> {
    let iterations = 48u64;
    let payload_len = 32 * 1024usize;
    let memory = test_budget(256 * 1024 * 1024)?;
    let baseline = memory.used_bytes();
    let dir = SlotDirectory::new();
    let queue = Arc::new(DirtyQueue::new());
    let (store, quota) = build_channel_store(&dir, &queue, &memory, 4, 1, 2, DataType::Binary)?;

    for tick in 1..=iterations {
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
        drop(held_sample);
        let after_old_drop = memory.used_bytes().saturating_sub(baseline);
        if after_old_drop >= both_held {
            return Err("dropping detached long payload did not return physical credit".into());
        }
        let _ = queue.dequeue_batch(16);
    }
    Ok(())
}

#[test]
fn concurrent_readers_observe_consistent_device_updates_during_churn() -> Result<(), Box<dyn Error>>
{
    let reloads = 32u64;
    let memory = test_budget(256 * 1024 * 1024)?;
    let dir = Arc::new(SlotDirectory::new());
    let queue = Arc::new(DirtyQueue::new());
    let (initial_store, mut _quota) =
        build_channel_store(&dir, &queue, &memory, 5, 16, 16, DataType::UInt32)?;
    let active_store = ArcSwap::from(initial_store);
    thread::scope(|scope| -> Result<(), Box<dyn Error>> {
        let (start, published) = sync_channel(0);
        let (report, observed) = sync_channel(0);
        let reader_store = &active_store;
        scope.spawn(move || {
            if published.recv().is_err() {
                return;
            }
            let mut previous = None;
            while matches!(published.try_recv(), Err(TryRecvError::Empty)) {
                let store = reader_store.load();
                let ver = store.load();
                let mut generation = None;
                for dev_idx in 0..16u32 {
                    let view = ver
                        .slot_by_local(dev_idx * 16)
                        .expect("published device slot");
                    let Some(NGValue::UInt32(value)) = view.slot.value.to_ng_value() else {
                        panic!("missing or invalid generation for device {dev_idx}");
                    };
                    assert_eq!(
                        *generation.get_or_insert(value),
                        value,
                        "torn device update"
                    );
                }
                if generation != previous {
                    if report.send(generation).is_err() {
                        return;
                    }
                    previous = generation;
                }
            }
        });

        for gen_idx in 1..=reloads {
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
                    mutation: SlotMutation {
                        local_slot,
                        state: next_state,
                    },
                    old_logical_bytes: old_bytes,
                    new_logical_bytes: 128,
                    semantic_changed: changed,
                });
            }
            next_store.commit_updates(&next_quota, updates, || Ok(()))?;
            active_store.store(Arc::clone(&next_store));
            _quota = next_quota;
            if gen_idx == 1 {
                start.send(())?;
            }
            assert_eq!(
                observed.recv_timeout(Duration::from_secs(5))?,
                Some(u32::try_from(gen_idx)?)
            );
            let drained = queue.dequeue_batch(64);
            assert_eq!(
                drained.len(),
                16,
                "all new-generation devices must be dirty"
            );
        }

        drop(start);
        Ok(())
    })
}
