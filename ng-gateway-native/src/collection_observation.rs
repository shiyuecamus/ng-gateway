//! Observations of collection boundaries for the registered dynamic-image workload.

use ng_gateway_sdk::{collection::CollectionIdentity, measurement::ingress_output};
use std::{
    cell::Cell,
    env,
    fs::OpenOptions,
    io::{BufWriter, Error as IoError, Result as StdResult, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::Instant,
};

const OUTPUT_ENV: &str = "NG_MEASURE_NATIVE_ABI_TRACE";
const MAX_ROWS: usize = 32_768;
static CAPTURE: OnceLock<Option<Capture>> = OnceLock::new();

/// Synchronous preparation crossings in this measurement scope.
#[derive(Clone, Copy, Default)]
pub struct Preparation {
    /// The reader rejects repeated crossings and successes without a crossing.
    pub calls: u64,
    /// Image allocation row for the first crossing, when image tracing is enabled.
    pub ordinal: Option<u64>,
}

thread_local! {
    static PREPARATION: Cell<Option<Preparation>> = const { Cell::new(None) };
}

impl Preparation {
    /// Capture only work on this stack, restoring any enclosing scope on unwind.
    pub fn observe<T>(work: impl FnOnce() -> T) -> (T, Option<Self>) {
        struct Restore(Option<Preparation>);

        impl Drop for Restore {
            fn drop(&mut self) {
                PREPARATION.set(self.0);
            }
        }

        let _restore = Restore(PREPARATION.replace(Some(Self::default())));
        let result = work();
        (result, PREPARATION.get())
    }
}

/// The driver counts *all* C entries, including those outside marked host phases.
pub(crate) fn preparing() {
    static IMAGE_TRACE: OnceLock<bool> = OnceLock::new();
    static ORDINAL: AtomicU64 = AtomicU64::new(0);
    let ordinal =
        if *IMAGE_TRACE.get_or_init(|| env::var_os("NG_MEASURE_COLLECTION_IMAGE_TSV").is_some()) {
            ORDINAL
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
                    previous.checked_add(1)
                })
                .ok()
                .map(|previous| previous + 1)
        } else {
            None
        };
    if let Some(mut call) = PREPARATION.get() {
        call.calls = call.calls.saturating_add(1);
        if call.calls == 1 {
            call.ordinal = ordinal;
        }
        PREPARATION.set(Some(call));
    }
}

/// Copy-byte accounting serves both the ingress trace and the native ABI trace.
pub(crate) fn measure_copies() -> bool {
    ingress_output().is_some() || enabled()
}

/// Share the commit timestamp with other active observers or sample it for the ABI trace alone.
pub fn publication_time(measured: Option<Instant>) -> Option<Instant> {
    capture().map(|_| measured.unwrap_or_else(Instant::now))
}

pub(crate) fn enabled() -> bool {
    capture().is_some()
}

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
pub fn write() -> StdResult<()> {
    if env::var_os(OUTPUT_ENV).is_none() {
        return Ok(());
    }
    let capture = CAPTURE
        .get()
        .and_then(Option::as_ref)
        .ok_or_else(|| IoError::other("native ABI observation never started"))?;
    let rows = capture
        .rows
        .lock()
        .map_err(|_| IoError::other("native ABI observations are unavailable"))?;
    if rows.full || rows.entries.is_empty() {
        return Err(IoError::other(
            "native ABI observations are empty or exceeded their bound",
        ));
    }
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&capture.path)?;
    let mut output = BufWriter::new(file);
    for (at, identity, event) in &rows.entries {
        let config = identity.generation.config_epoch.get();
        let session = identity.generation.session_epoch.get();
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

#[cfg(test)]
mod tests {
    use super::{preparing, Preparation, PREPARATION};
    use std::panic::catch_unwind;

    #[test]
    fn synchronous_callbacks_preserve_nested_counts_and_retire_on_unwind() {
        let ((), outer) = Preparation::observe(|| {
            preparing();
            let ((), empty) = Preparation::observe(|| {});
            assert_eq!(empty.map(|call| call.calls), Some(0));
            let ((), repeated) = Preparation::observe(|| {
                preparing();
                preparing();
            });
            assert_eq!(repeated.map(|call| call.calls), Some(2));
            assert!(catch_unwind(|| Preparation::observe(|| panic!("interrupted"))).is_err());
        });
        assert_eq!(outer.map(|call| call.calls), Some(1));
        assert!(PREPARATION.get().is_none());
    }
}
