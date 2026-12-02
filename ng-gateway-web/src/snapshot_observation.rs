//! Observe actual authorized snapshot reads and one retained input in the isolated workload.

use std::{
    env,
    fs::OpenOptions,
    io::{self, BufWriter, Write},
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
                origin: Instant::now(),
                path: PathBuf::from(env::var_os(OUTPUT_ENV)?),
                entries: Mutex::new(Entries {
                    rows: Vec::with_capacity(MAX_ROWS),
                    full: false,
                }),
            })
        })
        .as_ref()
}

pub(crate) fn enabled() -> bool {
    capture().is_some()
}

#[derive(Clone, Copy)]
pub(crate) struct Reading {
    pub(crate) device: i32,
    pub(crate) point: i32,
    pub(crate) value: u16,
    pub(crate) revision_ms: i64,
    pub(crate) clones: usize,
    pub(crate) cloned_bytes: usize,
    pub(crate) retained_bytes: usize,
}

impl Reading {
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
pub fn write() -> io::Result<()> {
    if env::var_os(OUTPUT_ENV).is_none() {
        return Ok(());
    }
    let owner = CAPTURE
        .get()
        .and_then(Option::as_ref)
        .ok_or_else(|| io::Error::other("snapshot reader observation never started"))?;
    let entries = owner
        .entries
        .lock()
        .map_err(|_| io::Error::other("snapshot readers are unavailable"))?;
    if entries.full || entries.rows.is_empty() {
        return Err(io::Error::other(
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
