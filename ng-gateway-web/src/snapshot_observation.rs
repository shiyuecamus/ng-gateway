//! Observe actual authorized snapshot reads and one retained input in the isolated workload.

use ng_gateway_domain::ports::observation::ObservedDeviceState;
use ng_gateway_models::{key::SnapshotScope, sample::PointSample, value::NGValue};
use ng_gateway_sdk::ffi::allocation_observation::{AllocationCounts, HostAllocationScope};
use std::{
    alloc::Layout,
    env,
    fs::OpenOptions,
    io::{BufWriter, Error as IoError, Result as StdResult, Write},
    ops::ControlFlow,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};

const OUTPUT_ENV: &str = "NG_PHASE01_SNAPSHOT_READERS";
const MAX_ROWS: usize = 8192;
static CAPTURE: OnceLock<Option<Capture>> = OnceLock::new();

struct Capture {
    origin: Instant,
    path: PathBuf,
    entries: Mutex<Entries>,
}

struct Entries {
    rows: Vec<(u128, u16, &'static str, Reading)>,
    full: bool,
}

fn capture() -> Option<&'static Capture> {
    CAPTURE
        .get_or_init(|| {
            Some(Capture {
                path: PathBuf::from(env::var_os(OUTPUT_ENV)?),
                origin: Instant::now(),
                entries: Mutex::new(Entries {
                    rows: Vec::with_capacity(MAX_ROWS),
                    full: false,
                }),
            })
        })
        .as_ref()
}

/// Hold exactly the observation acquired for this reader and its original acquisition cost.
pub(crate) struct RetainedReader {
    device: i32,
    state: Arc<dyn ObservedDeviceState>,
    cost: AllocationCounts,
}

/// Bound allocator measurement to the synchronous acquisition, excluding encoding and the recorder.
pub(crate) fn measure<T>(acquire: impl FnOnce() -> T) -> (T, Option<AllocationCounts>) {
    let probe = capture().map(|_| HostAllocationScope::begin());
    let state = acquire();
    (state, probe.map(|probe| probe.finish().counts))
}

pub(crate) fn observe(
    retained: &mut Option<RetainedReader>,
    label: &str,
    device: i32,
    state: Arc<dyn ObservedDeviceState>,
    cost: Option<AllocationCounts>,
) {
    let Some(cost) = cost else { return };
    let reader = RetainedReader {
        device,
        state,
        cost,
    };
    let Some(current) = reader.sample() else {
        return;
    };
    current.record(label, "read");
    if label == "phase01-0" {
        if let Some(held) = retained.as_ref() {
            if let Some(original) = held.sample() {
                original.record(label, "held");
            }
        } else {
            current.record(label, "hold");
            *retained = Some(reader);
        }
    }
}

pub(crate) fn release(retained: &mut Option<RetainedReader>, label: &str) {
    if let Some(reader) = retained.take() {
        let original = reader.sample();
        let witness = Arc::downgrade(&reader.state);
        drop(reader);
        if let Some(original) = original {
            original.record(
                label,
                if witness.strong_count() == 0 {
                    "release"
                } else {
                    "still_held"
                },
            );
        }
    }
}

#[derive(Clone, Copy)]
struct Reading {
    device: i32,
    point: i32,
    value: u16,
    version: u64,
    cost: AllocationCounts,
    view_bytes: usize,
    version_header_bytes: usize,
    inspected: usize,
}

impl RetainedReader {
    fn sample(&self) -> Option<Reading> {
        let mut found = None;
        let mut inspected = 0;
        self.state
            .visit_scope(SnapshotScope::Telemetry, &mut |key, sample| {
                inspected += 1;
                if key.as_ref() == "slow-sink-register" {
                    if let Some(NGValue::UInt16(value)) = sample.value.as_ref() {
                        found = Some((sample.point_id, *value));
                        return ControlFlow::Break(());
                    }
                }
                ControlFlow::Continue(())
            });
        let (point, value) = found?;
        let view = Layout::new::<[usize; 2]>()
            .extend(Layout::for_value(self.state.as_ref()))
            .ok()?
            .0;
        Some(Reading {
            device: self.device,
            point,
            value,
            version: self.state.version(),
            cost: self.cost,
            view_bytes: view.pad_to_align().size(),
            version_header_bytes: self.state.version_header_bytes()?,
            inspected,
        })
    }
}

impl Reading {
    fn record(self, label: &str, stage: &'static str) {
        let Some(owner) = capture() else { return };
        let Some(reader) = label
            .strip_prefix("phase01-")
            .and_then(|text| text.parse().ok())
        else {
            return;
        };
        if let Ok(mut entries) = owner.entries.lock() {
            if entries.rows.len() == MAX_ROWS {
                entries.full = true;
                return;
            }
            entries
                .rows
                .push((owner.origin.elapsed().as_nanos(), reader, stage, self));
        }
    }
}

/// Write raw observations after the process has joined the actual WebSocket owners.
pub fn write() -> StdResult<()> {
    if env::var_os(OUTPUT_ENV).is_none() {
        return Ok(());
    }
    let owner = CAPTURE
        .get()
        .and_then(Option::as_ref)
        .ok_or_else(|| IoError::other("snapshot reader observation never started"))?;
    let entries = owner
        .entries
        .lock()
        .map_err(|_| IoError::other("snapshot readers are unavailable"))?;
    if entries.full || entries.rows.is_empty() {
        return Err(IoError::other(
            "snapshot reader observations are empty or exceeded the bound",
        ));
    }
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&owner.path)?;
    let mut output = BufWriter::new(file);
    writeln!(output, "ng-gateway.snapshot-reader.v3")?;
    for (at, reader, stage, row) in &entries.rows {
        writeln!(
            output,
            "{stage}\t{at}\t{reader}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            row.device,
            row.point,
            row.value,
            row.version,
            row.cost.requests,
            row.cost.bytes,
            row.view_bytes,
            row.version_header_bytes,
            size_of::<PointSample>(),
            row.inspected,
        )?;
    }
    output.flush()
}
