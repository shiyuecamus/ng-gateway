//! Record successful two-device publications for the isolated snapshot workload.

use ng_gateway_sdk::collection::CollectionContext;
use std::{
    env,
    fs::OpenOptions,
    io::{BufWriter, Error as IoError, Result as StdResult, Write},
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::Instant,
};

const OUTPUT_ENV: &str = "NG_MEASURE_SNAPSHOT_PUBLICATIONS";
const MAX_PUBLICATIONS: usize = 8192;
static CAPTURE: OnceLock<Option<Capture>> = OnceLock::new();

struct Capture {
    path: PathBuf,
    origin: Instant,
    entries: Mutex<Entries>,
}

struct Entries {
    rows: Vec<Publication>,
    full: bool,
}

struct Publication {
    started_ns: u128,
    config: u64,
    session: u64,
    attempt: u64,
    samples: [(i32, i32, u16); 2],
    accepted: usize,
}

fn capture() -> Option<&'static Capture> {
    CAPTURE
        .get_or_init(|| {
            Some(Capture {
                path: PathBuf::from(env::var_os(OUTPUT_ENV)?),
                origin: Instant::now(),
                entries: Mutex::new(Entries {
                    rows: Vec::with_capacity(MAX_PUBLICATIONS),
                    full: false,
                }),
            })
        })
        .as_ref()
}

/// Inspect the prepared batch topology only for an active snapshot capture.
pub(crate) fn publication_devices(count: impl FnOnce() -> usize) -> Option<usize> {
    capture().map(|_| count())
}

/// Record the actual two-device state only after the original atomic commit succeeds.
pub(crate) fn published(
    context: &CollectionContext,
    devices: usize,
    accepted: usize,
    mut read: impl FnMut(i32, i32) -> Option<u16>,
) {
    let Some(owner) = capture() else { return };
    if devices != 2 || accepted != context.expected().len() {
        return;
    }
    let mut selected = context
        .expected()
        .iter()
        .filter(|point| point.point_key.as_ref() == "slow-sink-register");
    let (Some(first), Some(second), None) = (selected.next(), selected.next(), selected.next())
    else {
        return;
    };
    let Some(left) = read(first.device_id, first.point_id) else {
        return;
    };
    let Some(right) = read(second.device_id, second.point_id) else {
        return;
    };
    let identity = context.identity();
    if let Ok(mut entries) = owner.entries.lock() {
        if entries.rows.len() == MAX_PUBLICATIONS {
            entries.full = true;
            return;
        }
        entries.rows.push(Publication {
            started_ns: owner.origin.elapsed().as_nanos(),
            config: identity.generation.config_epoch.get(),
            session: identity.generation.session_epoch.get(),
            attempt: identity.attempt,
            samples: [
                (first.device_id, first.point_id, left),
                (second.device_id, second.point_id, right),
            ],
            accepted,
        });
    }
}

/// Write the original publication trace once both snapshot and collector owners retire.
pub fn write() -> StdResult<()> {
    if env::var_os(OUTPUT_ENV).is_none() {
        return Ok(());
    }
    let owner = CAPTURE
        .get()
        .and_then(Option::as_ref)
        .ok_or_else(|| IoError::other("snapshot observation never started"))?;
    let entries = owner
        .entries
        .lock()
        .map_err(|_| IoError::other("snapshot observations are unavailable"))?;
    if entries.full || entries.rows.is_empty() {
        return Err(IoError::other(
            "snapshot observations are empty or exceeded their bound",
        ));
    }
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&owner.path)?;
    let mut output = BufWriter::new(file);
    for row in &entries.rows {
        let [(left_device, left_point, left), (right_device, right_point, right)] = row.samples;
        writeln!(output, "{}\t{}\t{}\t{}\t{}\t{left_device}\t{left_point}\t{left}\t{right_device}\t{right_point}\t{right}",
                 row.started_ns, row.config, row.session, row.attempt, row.accepted)?;
    }
    output.flush()
}
