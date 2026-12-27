//! Optional, bounded sample trace for the isolated measurement profile.
//!
//! The complete committed snapshot is the observation boundary. A failed admission
//! produces no record. Absence, overflow, and an unusable slot invalidate the run.

use super::state::{pages::SlotValue, snapshot::DefaultStateVersion};
use ng_gateway_models::sample::{Freshness, QualityValidity, SampleUpdateKind};
use parking_lot::Mutex;
use rustix::time::{clock_gettime, ClockId};
use std::{
    array, env,
    fs::File,
    io::{Error as IoError, Result as StdResult, Write},
    path::PathBuf,
    sync::OnceLock,
};

const LIMIT: usize = 12 * 1024 * 1024;
const LANES: usize = 16;
const HEADER: usize = 40;
const SAMPLE: usize = 16;
static OWNER: OnceLock<Option<Trace>> = OnceLock::new();

#[derive(Default)]
struct Lane {
    bytes: Vec<u8>,
    failed: bool,
}

struct Trace {
    path: PathBuf,
    lanes: [Mutex<Lane>; LANES],
}

fn active() -> Option<&'static Trace> {
    OWNER
        .get_or_init(|| {
            env::var_os("NG_MEASURE_COMMISSIONING_SAMPLES").map(|path| Trace {
                path: path.into(),
                lanes: array::from_fn(|_| Mutex::new(Lane::default())),
            })
        })
        .as_ref()
}

fn now() -> u64 {
    let ts = clock_gettime(ClockId::Monotonic);
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}

pub(super) struct Start {
    lane: &'static Mutex<Lane>,
    entered: u64,
}

impl Start {
    pub(super) fn capture(channel: i32) -> Option<Self> {
        active().map(|trace| Self {
            lane: &trace.lanes[channel as usize % LANES],
            entered: now(),
        })
    }

    pub(super) fn committed(
        self,
        version: &DefaultStateVersion,
        dirty: &[(u32, u32)],
        expected: usize,
    ) {
        let published = now();
        let mut lane = self.lane.lock();
        if !lane.failed && !lane.append(self.entered, published, version, dirty, expected) {
            lane.failed = true;
        }
    }
}

impl Lane {
    fn append(
        &mut self,
        start: u64,
        published: u64,
        version: &DefaultStateVersion,
        dirty: &[(u32, u32)],
        expected: usize,
    ) -> bool {
        if self.bytes.capacity() == 0 && self.bytes.try_reserve_exact(LIMIT).is_err() {
            return false;
        }
        if dirty.len() != expected
            || expected == 0
            || expected > LIMIT / SAMPLE
            || self.bytes.len() + HEADER + SAMPLE * expected > LIMIT
        {
            return false;
        }
        let dst = &mut self.bytes;
        dst.extend((expected as u32).to_le_bytes());
        dst.extend(version.topology.channel_id.to_le_bytes());
        dst.extend(version.topology.activation_generation.get().to_le_bytes());
        dst.extend(version.version.to_le_bytes());
        dst.extend(start.to_le_bytes());
        dst.extend(published.to_le_bytes());
        for &(device, offset) in dirty {
            let Some(local) = version
                .topology
                .device(device)
                .and_then(|d| d.point_range.start.checked_add(offset))
            else {
                return false;
            };
            let (Some(meta), Some(state)) =
                (version.topology.point(local), version.tree.get(local))
            else {
                return false;
            };
            if state.last_channel_version != version.version || meta.local_device_idx != device {
                return false;
            }
            let (kind, word) = match state.value {
                SlotValue::Boolean(v) => (0, u32::from(v)),
                SlotValue::Int16(v) => (3, i32::from(v) as u32),
                SlotValue::UInt16(v) => (4, u32::from(v)),
                SlotValue::Int32(v) => (5, v as u32),
                SlotValue::UInt32(v) => (6, v),
                SlotValue::Float32(bits) => (9, bits),
                _ => return false,
            };
            let valid = match state.flags.validity() {
                QualityValidity::Unknown => 0,
                QualityValidity::Good => 1,
                QualityValidity::Questionable => 2,
                QualityValidity::Invalid => 3,
            };
            dst.extend(meta.device_id.to_le_bytes());
            dst.extend(meta.point_id.to_le_bytes());
            dst.extend(word.to_le_bytes());
            dst.extend([
                kind,
                valid,
                u8::from(
                    state.flags.update_kind() == SampleUpdateKind::Observation
                        && state.flags.freshness() == Freshness::Current,
                ),
                u8::from(state.flags.source_test() == Some(true)),
            ]);
        }
        true
    }
}

/// Only after retirement. An incomplete write cannot produce a successful host receipt.
pub fn write() -> StdResult<()> {
    let Some(trace) = active() else { return Ok(()) };
    let mut file = File::create_new(&trace.path)?;
    file.write_all(b"NGCOM001")?;
    let mut total = 0;
    for lane in &trace.lanes {
        let lane = lane.lock();
        if lane.failed {
            return Err(IoError::other("commissioning measurement trace failed"));
        }
        file.write_all(&lane.bytes)?;
        total += lane.bytes.len();
    }
    if total == 0 {
        return Err(IoError::other("no committed samples in measurement"));
    }
    file.sync_all()
}
