//! Observe actual authorized snapshot reads and one retained input in the isolated workload.

use chrono::{DateTime, Utc};
use ng_gateway_models::{sample::PointSample, value::NGValue};
use ng_gateway_runtime::allocation::Buffer;
use std::{
    env,
    fs::OpenOptions,
    io::{BufWriter, Error as IoError, Result as StdResult, Write},
    mem,
    path::PathBuf,
    sync::{Mutex, OnceLock},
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

/// Observe a reader only while this image's snapshot sink is enabled.
pub(crate) fn observe<T>(
    retained: &mut Option<(i32, T)>,
    label: &str,
    device: i32,
    snapshot: T,
    read: impl Fn(i32, &T) -> Option<Reading>,
) {
    if capture().is_none() {
        return;
    }
    let Some(current) = read(device, &snapshot) else {
        return;
    };
    current.record(label, "read");
    if label == "phase01-0" {
        if let Some((held_device, held)) = retained.as_ref() {
            if let Some(original) = read(*held_device, held) {
                original.record(label, "held");
            }
        } else {
            current.record(label, "hold");
            *retained = Some((device, snapshot));
        }
    }
}

/// Record release after the retained alias has actually dropped.
pub(crate) fn release<T>(
    retained: &mut Option<(i32, T)>,
    label: &str,
    read: impl FnOnce(i32, &T) -> Option<Reading>,
) {
    if let Some((device, snapshot)) = retained.take() {
        let original = read(device, &snapshot);
        drop(snapshot);
        if let Some(original) = original {
            original.record(label, "release");
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Reading {
    device: i32,
    point: i32,
    value: u16,
    revision_ms: i64,
    clones: usize,
    cloned_bytes: usize,
    retained_bytes: usize,
}

impl Reading {
    /// Project copy and residency facts from the four original Web snapshot groups.
    pub(crate) fn from_groups<T>(
        device: i32,
        last_update: Option<DateTime<Utc>>,
        alias_bytes: usize,
        groups: [&Buffer<T>; 4],
        project: impl for<'a> Fn(&'a T) -> (Option<&'a str>, &'a PointSample),
    ) -> Option<Self> {
        let sample = groups[0]
            .iter()
            .map(project)
            .find_map(|(key, sample)| (key == Some("slow-sink-register")).then_some(sample))?;
        let Some(NGValue::UInt16(value)) = sample.value.as_ref() else {
            return None;
        };
        let clones = groups.iter().map(|group| group.len()).sum::<usize>();
        let capacity = groups.iter().map(|group| group.capacity()).sum::<usize>();
        Some(Self {
            device,
            point: sample.point_id,
            value: *value,
            revision_ms: last_update?.timestamp_millis(),
            clones,
            cloned_bytes: clones * mem::size_of::<PointSample>(),
            retained_bytes: alias_bytes + capacity * mem::size_of::<T>(),
        })
    }

    pub(crate) fn record(self, label: &str, stage: &'static str) {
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
    for (at, reader, stage, row) in &entries.rows {
        writeln!(
            output,
            "{stage}\t{at}\t{reader}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            row.device,
            row.point,
            row.value,
            row.revision_ms,
            row.clones,
            row.cloned_bytes,
            row.retained_bytes
        )?;
    }
    output.flush()
}
