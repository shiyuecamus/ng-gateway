//! Observe preparation of the original collection batches in the isolated performance host.

use crate::performance_observer::{IngressCounts, IngressStart, Publication};
use ng_gateway_native::operation::CollectionPrepareCall;
use ng_gateway_sdk::{
    collection::CollectionIdentity, ffi::allocation_observation::AllocationCounts,
};
use std::{
    env,
    fs::{File, OpenOptions},
    io::{BufWriter, Error as IoError, Read, Result as StdResult, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::Instant,
};

const OUTPUT_ENV: &str = "NG_GATEWAY_P01_COLLECTION_PREPARE_TSV";
const PHASE_ENV: &str = "NG_GATEWAY_P01_COLLECTION_PREPARE_PHASE";
const MAX_EVENTS: usize = 131_072;
const HEADER: &str = concat!(
    "ng-gateway.p01.collection-prepare.v2\n",
    "event\tphase\tpreparation_id\tconfig_epoch\tsession_epoch\tattempt\tstarted_ns\tfinished_ns\toutcome",
    "\thost_allocations\thost_allocated_bytes\timage_allocations\timage_allocated_bytes\tcallbacks\tcallback_ordinal\n",
);

static RECORDER: OnceLock<Recorder> = OnceLock::new();

struct Recorder {
    output: PathBuf,
    phase: PathBuf,
    origin: Instant,
    next: AtomicU64,
    incomplete: AtomicBool,
    rows: Mutex<Vec<Row>>,
}

#[derive(Clone, Copy)]
pub(crate) struct Probe {
    id: u64,
    phase: &'static str,
    recorder: &'static Recorder,
}

struct Row {
    event: &'static str,
    phase: &'static str,
    id: u64,
    identity: Option<CollectionIdentity>,
    begin: Instant,
    end: Instant,
    success: bool,
    host: Option<AllocationCounts>,
    callback: Option<CollectionPrepareCall>,
}

/// Admit the bounded recording and its private phase marker before the isolated host starts.
pub fn initialize() -> StdResult<()> {
    let Some(output) = env::var_os(OUTPUT_ENV).map(PathBuf::from) else {
        return Ok(());
    };
    let phase = env::var_os(PHASE_ENV)
        .map(PathBuf::from)
        .ok_or_else(|| IoError::other("collection phase marker is required"))?;
    if !output.is_absolute() || !phase.is_absolute() || output.exists() || !phase.is_file() {
        return Err(IoError::other(
            "invalid collection preparation observer paths",
        ));
    }
    let mut rows = Vec::new();
    rows.try_reserve_exact(MAX_EVENTS).map_err(IoError::other)?;
    RECORDER
        .set(Recorder {
            output,
            phase,
            origin: Instant::now(),
            next: AtomicU64::new(1),
            incomplete: AtomicBool::new(false),
            rows: Mutex::new(rows),
        })
        .map_err(|_| IoError::other("collection preparation recorder is already initialized"))
}

impl Probe {
    /// Select one actual group and capture its phase before its synchronous preparation.
    pub(crate) fn offer() -> Option<Self> {
        let recorder = RECORDER.get()?;
        let mut marker = String::new();
        let read =
            File::open(&recorder.phase).and_then(|file| file.take(32).read_to_string(&mut marker));
        let phase = match read.ok().filter(|bytes| *bytes < 32).map(|_| marker.trim()) {
            Some("off") => return None,
            Some("initial") => "initial",
            Some("steady") => "steady",
            Some("reconnect") => "reconnect",
            Some("reconfigured") => "reconfigured",
            _ => {
                recorder.incomplete.store(true, Ordering::Relaxed);
                return None;
            }
        };
        let id = recorder
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| recorder.incomplete.store(true, Ordering::Relaxed))
            .ok()?;
        Some(Self {
            id,
            phase,
            recorder,
        })
    }

    pub(crate) fn coverage<T, E>(self, work: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let allocations = IngressStart::now();
        let result = work();
        let observed = allocations.published(IngressCounts::default());
        self.record("host_coverage", None, result.is_ok(), Some(observed), None);
        result
    }

    pub(crate) fn native<T, E>(
        self,
        identity: CollectionIdentity,
        work: impl FnOnce(&mut CollectionPrepareCall) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut callback = CollectionPrepareCall::default();
        let allocations = IngressStart::now();
        let result = work(&mut callback);
        let observed = allocations.published(IngressCounts::default());
        self.record(
            "native_prepare",
            Some(identity),
            result.is_ok(),
            Some(observed),
            Some(callback),
        );
        result
    }

    fn record(
        self,
        event: &'static str,
        identity: Option<CollectionIdentity>,
        success: bool,
        observed: Option<Publication>,
        callback: Option<CollectionPrepareCall>,
    ) {
        let (begin, end, host) = match observed {
            Some(interval) => (
                interval.started,
                interval.published,
                Some(interval.allocation),
            ),
            None => {
                let now = Instant::now();
                (now, now, None)
            }
        };
        let row = Row {
            event,
            phase: self.phase,
            id: self.id,
            identity,
            begin,
            end,
            success,
            host,
            callback,
        };
        match self.recorder.rows.lock() {
            Ok(mut rows) if rows.len() < MAX_EVENTS => rows.push(row),
            _ => self.recorder.incomplete.store(true, Ordering::Relaxed),
        }
    }
}

/// Publish at most one use of the preparation. Retirement before dispatch remains observable.
pub(crate) struct FirstUse {
    probe: Option<Probe>,
    identity: CollectionIdentity,
}

impl FirstUse {
    pub(crate) fn new(probe: Option<Probe>, identity: CollectionIdentity) -> Self {
        Self { probe, identity }
    }

    pub(crate) fn observe(&mut self, identity: CollectionIdentity) {
        self.identity = identity;
        self.record(true);
    }

    fn record(&mut self, success: bool) {
        if let Some(probe) = self.probe.take() {
            probe.record("first_use", Some(self.identity), success, None, None);
        }
    }
}

impl Drop for FirstUse {
    fn drop(&mut self) {
        self.record(false);
    }
}

fn optional(value: Option<u64>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| value.to_string())
}

/// Flush the owned trace after the normal Application shutdown has joined its producers.
pub fn write() -> StdResult<()> {
    let Some(recorder) = RECORDER.get() else {
        return Ok(());
    };
    if recorder.incomplete.load(Ordering::Relaxed) {
        return Err(IoError::other(
            "collection preparation observation was incomplete",
        ));
    }
    let rows = recorder
        .rows
        .lock()
        .map_err(|_| IoError::other("collection preparation recorder was poisoned"))?;
    if rows.is_empty() {
        return Err(IoError::other("no collection preparations were observed"));
    }
    let mut output = BufWriter::new(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&recorder.output)?,
    );
    output.write_all(HEADER.as_bytes())?;
    for row in rows.iter() {
        let begin = u64::try_from(row.begin.duration_since(recorder.origin).as_nanos())
            .map_err(IoError::other)?;
        let end = u64::try_from(row.end.duration_since(recorder.origin).as_nanos())
            .map_err(IoError::other)?;
        writeln!(
            output,
            "{}\t{}\t{}\t{}\t{}\t{}\t{begin}\t{end}\t{}\t{}\t{}\t-\t-\t{}\t{}",
            row.event,
            row.phase,
            row.id,
            optional(row.identity.map(|value| value.generation.config_epoch)),
            optional(row.identity.map(|value| value.generation.session_epoch)),
            optional(row.identity.map(|value| value.attempt)),
            if row.success { "ok" } else { "failed" },
            optional(row.host.map(|value| value.requests)),
            optional(row.host.map(|value| value.bytes)),
            optional(row.callback.map(|call| u64::from(call.entered))),
            optional(row.callback.and_then(|call| call.ordinal)),
        )?;
    }
    output.flush()
}
