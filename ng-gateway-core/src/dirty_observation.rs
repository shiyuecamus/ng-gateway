//! Observe the registered change-only collection and delivery workload.

use ng_gateway_models::{
    sample::{Freshness, PointSample, SampleUpdateKind},
    value::NGValue,
};
use ng_gateway_sdk::collection::CollectionIdentity;
use std::{
    env,
    fs::OpenOptions,
    io::{BufWriter, Error as IoError, Result as StdResult, Write},
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::Instant,
};
use uuid::Uuid;

const OUTPUT_ENV: &str = "NG_MEASURE_DIRTY_TRACE";
const MAX_ROWS: usize = 200_000;
pub(crate) const MAX_CHANGED_POINTS: usize = 100;
static CAPTURE: OnceLock<Option<Capture>> = OnceLock::new();

struct Capture {
    origin: Instant,
    path: PathBuf,
    rows: Mutex<Rows>,
}

struct Rows {
    entries: Vec<(u128, Event)>,
    full: bool,
}

#[derive(Clone, Copy)]
struct Batch {
    channel: i32,
    identity: CollectionIdentity,
}

#[derive(Clone, Copy)]
pub(crate) struct Point {
    pub(crate) id: i32,
    pub(crate) value: Option<u16>,
}

struct SubmittedPoint {
    point: Point,
    update_kind: SampleUpdateKind,
    freshness: Freshness,
}

pub(crate) struct DirtyBatch {
    batch: Batch,
    changed: usize,
    points: [Point; MAX_CHANGED_POINTS],
}

enum Event {
    Offer {
        batch: Batch,
    },
    Commit {
        batch: Batch,
        accepted: usize,
        unavailable: usize,
        changed: usize,
        points: Vec<Point>,
    },
    Snapshot {
        device: i32,
        points: usize,
        envelopes: usize,
    },
    Ready {
        visited: usize,
        waiting: usize,
        selected: usize,
    },
    Retry {
        point_id: i32,
    },
    Submit {
        id: Uuid,
        points: usize,
        observed: Vec<SubmittedPoint>,
    },
    Complete {
        id: Uuid,
        acknowledged: bool,
    },
    Replace {
        in_flight: Option<Uuid>,
        point: i32,
        previous: u16,
        next: u16,
    },
}

fn capture() -> Option<&'static Capture> {
    CAPTURE
        .get_or_init(|| {
            Some(Capture {
                path: PathBuf::from(env::var_os(OUTPUT_ENV)?),
                origin: Instant::now(),
                rows: Mutex::new(Rows {
                    entries: Vec::with_capacity(MAX_ROWS),
                    full: false,
                }),
            })
        })
        .as_ref()
}

pub(crate) fn enabled() -> bool {
    capture().is_some()
}

fn record(event: Event, at: Instant) {
    let Some(capture) = capture() else { return };
    if let Ok(mut rows) = capture.rows.lock() {
        if rows.entries.len() == MAX_ROWS {
            rows.full = true;
            return;
        }
        rows.entries.push((
            at.saturating_duration_since(capture.origin).as_nanos(),
            event,
        ));
    }
}

impl DirtyBatch {
    pub(crate) fn offered(
        channel: i32,
        identity: impl FnOnce() -> CollectionIdentity,
    ) -> Option<Self> {
        capture()?;
        let batch = Batch {
            channel,
            identity: identity(),
        };
        record(Event::Offer { batch }, Instant::now());
        Some(Self {
            batch,
            changed: 0,
            points: [Point { id: 0, value: None }; MAX_CHANGED_POINTS],
        })
    }

    pub(crate) fn changed(&mut self, id: i32, value: Option<u16>) {
        if let Some(point) = self.points.get_mut(self.changed) {
            *point = Point { id, value };
        }
        self.changed += 1;
    }

    pub(crate) fn committed(
        self,
        accepted: usize,
        unavailable: usize,
        original_changes: usize,
        at: Instant,
    ) {
        if self.changed != original_changes {
            if let Some(capture) = capture() {
                if let Ok(mut rows) = capture.rows.lock() {
                    rows.full = true;
                }
            }
            return;
        }
        let points = self.points[..self.changed.min(MAX_CHANGED_POINTS)].to_vec();
        record(
            Event::Commit {
                batch: self.batch,
                accepted,
                unavailable,
                changed: self.changed,
                points,
            },
            at,
        );
    }
}

pub(crate) fn built(device: i32, points: impl FnOnce() -> usize, envelopes: usize) {
    if capture().is_some() {
        record(
            Event::Snapshot {
                device,
                points: points(),
                envelopes,
            },
            Instant::now(),
        );
    }
}

pub(crate) fn scanned(visited: usize, waiting: usize, selected: usize, now: Instant) {
    if visited > 0 {
        record(
            Event::Ready {
                visited,
                waiting,
                selected,
            },
            now,
        );
    }
}

pub(crate) fn scheduled_retry(point_id: i32, now: Instant) {
    record(Event::Retry { point_id }, now);
}

pub(crate) fn submitted<'a>(
    id: Uuid,
    samples: impl ExactSizeIterator<Item = &'a PointSample>,
    now: Instant,
) {
    if capture().is_some() {
        let points = samples.len();
        let observed = samples
            .take(MAX_CHANGED_POINTS)
            .map(|sample| SubmittedPoint {
                point: Point {
                    id: sample.point_id,
                    value: match sample.value.as_ref() {
                        Some(NGValue::UInt16(value)) => Some(*value),
                        _ => None,
                    },
                },
                update_kind: sample.update_kind,
                freshness: sample.freshness,
            })
            .collect();
        record(
            Event::Submit {
                id,
                points,
                observed,
            },
            now,
        );
    }
}

pub(crate) fn completed(id: Uuid, acknowledged: bool, now: Instant) {
    record(Event::Complete { id, acknowledged }, now);
}

pub(crate) fn superseded(
    in_flight: Option<Uuid>,
    point: i32,
    previous: u16,
    next: u16,
    now: Instant,
) {
    if previous != next {
        record(
            Event::Replace {
                in_flight,
                point,
                previous,
                next,
            },
            now,
        );
    }
}

fn write_point(output: &mut impl Write, point: &Point) -> StdResult<()> {
    write!(output, "\t{}=", point.id)?;
    if let Some(value) = point.value {
        write!(output, "{value}")
    } else {
        write!(output, "-")
    }
}

fn write_points(output: &mut impl Write, points: &[Point]) -> StdResult<()> {
    for point in points {
        write_point(output, point)?;
    }
    writeln!(output)
}

fn write_submitted_points(output: &mut impl Write, points: &[SubmittedPoint]) -> StdResult<()> {
    for entry in points {
        let kind = match entry.update_kind {
            SampleUpdateKind::Observation => "observation",
            SampleUpdateKind::Freshness => "freshness",
            SampleUpdateKind::SourceGap => "sourceGap",
        };
        let freshness = match entry.freshness {
            Freshness::Unknown => "unknown",
            Freshness::Current => "current",
            Freshness::Recovering => "recovering",
            Freshness::Stale => "stale",
        };
        write_point(output, &entry.point)?;
        write!(output, ":{kind}:{freshness}")?;
    }
    writeln!(output)
}

/// Flush the complete workload only after the original runtime has joined.
pub fn write() -> StdResult<()> {
    if env::var_os(OUTPUT_ENV).is_none() {
        return Ok(());
    }
    let capture = CAPTURE
        .get()
        .and_then(Option::as_ref)
        .ok_or_else(|| IoError::other("dirty collection observation never started"))?;
    let rows = capture
        .rows
        .lock()
        .map_err(|_| IoError::other("dirty observations are unavailable"))?;
    if rows.full || rows.entries.is_empty() {
        return Err(IoError::other(
            "dirty observation is incomplete, inconsistent or beyond its bound",
        ));
    }
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&capture.path)?;
    let mut output = BufWriter::new(file);
    for (at, event) in &rows.entries {
        match event {
            Event::Offer { batch } => {
                let Batch { channel, identity } = batch;
                let (config, session) = (
                    identity.generation.config_epoch.get(),
                    identity.generation.session_epoch.get(),
                );
                writeln!(
                    output,
                    "offer\t{at}\t{channel}\t{config}\t{session}\t{}",
                    identity.attempt
                )?;
            }
            Event::Commit {
                batch,
                accepted,
                unavailable,
                changed,
                points,
            } => {
                let Batch { channel, identity } = batch;
                let (config, session) = (
                    identity.generation.config_epoch.get(),
                    identity.generation.session_epoch.get(),
                );
                write!(output, "commit\t{at}\t{channel}\t{config}\t{session}\t{}\t{accepted}\t{unavailable}\t{changed}", identity.attempt)?;
                write_points(&mut output, points)?;
            }
            Event::Snapshot {
                device,
                points,
                envelopes,
            } => writeln!(output, "build\t{at}\t{device}\t{points}\t{envelopes}")?,
            Event::Ready {
                visited,
                waiting,
                selected,
            } => writeln!(output, "scan\t{at}\t{visited}\t{waiting}\t{selected}")?,
            Event::Retry { point_id } => writeln!(output, "retry\t{at}\t{point_id}")?,
            Event::Submit {
                id,
                points,
                observed,
            } => {
                write!(output, "submit\t{at}\t{id}\t{points}")?;
                write_submitted_points(&mut output, observed)?;
            }
            Event::Complete { id, acknowledged } => {
                writeln!(output, "complete\t{at}\t{id}\t{}", u8::from(*acknowledged))?
            }
            Event::Replace {
                in_flight,
                point,
                previous,
                next,
            } => {
                write!(output, "replace\t{at}\t")?;
                match in_flight {
                    Some(attempt) => write!(output, "{attempt}")?,
                    None => write!(output, "ready")?,
                }
                writeln!(output, "\t{point}\t{previous}\t{next}")?;
            }
        }
    }
    output.flush()
}
