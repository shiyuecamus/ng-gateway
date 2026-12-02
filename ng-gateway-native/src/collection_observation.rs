//! Observations of collection boundaries for the registered dynamic-image workload.

use ng_gateway_sdk::collection::CollectionIdentity;
use std::{
    env,
    fs::OpenOptions,
    io::{self, BufWriter, Write},
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::Instant,
};

const OUTPUT_ENV: &str = "NG_PHASE01_NATIVE_ABI_TRACE";
const MAX_ROWS: usize = 32_768;
static CAPTURE: OnceLock<Option<Capture>> = OnceLock::new();

struct Capture {
    origin: Instant,
    path: PathBuf,
    rows: Mutex<Rows>,
}

struct Rows {
    entries: Vec<(u128, CollectionIdentity, Event)>,
    full: bool,
}

pub(crate) enum Event {
    Entry {
        ns: u128,
        status: u32,
    },
    Receive {
        ns: u128,
        callbacks: usize,
        envelopes: usize,
        points: usize,
        lease_bytes: usize,
        key_copy_bytes: u64,
    },
    Commit {
        accepted: usize,
        verified_values: usize,
    },
    Release {
        status: u32,
    },
}

fn capture() -> Option<&'static Capture> {
    CAPTURE
        .get_or_init(|| {
            Some(Capture {
                origin: Instant::now(),
                path: PathBuf::from(env::var_os(OUTPUT_ENV)?),
                rows: Mutex::new(Rows {
                    entries: Vec::with_capacity(MAX_ROWS),
                    full: false,
                }),
            })
        })
        .as_ref()
}

pub(crate) fn start() -> Option<Instant> {
    capture().map(|_| Instant::now())
}

impl Event {
    pub(crate) fn record(self, identity: CollectionIdentity, at: Instant) {
        let Some(capture) = capture() else { return };
        if let Ok(mut rows) = capture.rows.lock() {
            if rows.entries.len() == MAX_ROWS {
                rows.full = true;
                return;
            }
            rows.entries
                .push((at.duration_since(capture.origin).as_nanos(), identity, self));
        }
    }
}

/// Mark the actual publication time after the original publication guard has retired.
pub fn published(
    identity: CollectionIdentity,
    at: Instant,
    accepted: usize,
    verify_values: impl FnOnce() -> usize,
) {
    if capture().is_some() {
        Event::Commit {
            accepted,
            verified_values: verify_values(),
        }
        .record(identity, at);
    }
}

/// Flush only after the original collector and issuing-image owners have retired.
pub fn write() -> io::Result<()> {
    if env::var_os(OUTPUT_ENV).is_none() {
        return Ok(());
    }
    let capture = CAPTURE
        .get()
        .and_then(Option::as_ref)
        .ok_or_else(|| io::Error::other("native ABI observation never started"))?;
    let rows = capture
        .rows
        .lock()
        .map_err(|_| io::Error::other("native ABI observations are unavailable"))?;
    if rows.full || rows.entries.is_empty() {
        return Err(io::Error::other(
            "native ABI observations are empty or exceeded their bound",
        ));
    }
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&capture.path)?;
    let mut output = BufWriter::new(file);
    for (at, identity, event) in &rows.entries {
        let config = identity.generation.config_epoch;
        let session = identity.generation.session_epoch;
        let attempt = identity.attempt;
        match event {
            Event::Entry { ns, status } => writeln!(output, "entry\t{at}\t{config}\t{session}\t{attempt}\t{ns}\t{status}")?,
            Event::Receive { ns, callbacks, envelopes, points, lease_bytes, key_copy_bytes } => writeln!(
                output, "receive\t{at}\t{config}\t{session}\t{attempt}\t{ns}\t{callbacks}\t{envelopes}\t{points}\t{lease_bytes}\t{key_copy_bytes}",
            )?,
            Event::Commit { accepted, verified_values } => writeln!(
                output, "commit\t{at}\t{config}\t{session}\t{attempt}\t{accepted}\t{verified_values}",
            )?,
            Event::Release { status } => writeln!(output, "release\t{at}\t{config}\t{session}\t{attempt}\t{status}")?,
        }
    }
    output.flush()
}
