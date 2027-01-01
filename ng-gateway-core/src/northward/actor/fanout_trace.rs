//! Capture original delivery attempts for the isolated fan-out and slow-sink comparison.

use ng_gateway_models::sample::SampleUpdateKind;
use ng_gateway_sdk::{
    delivery::{DeliveryConfirmation, DeliveryReceipt, DeliveryRequest},
    delivery_view::{BorrowedValue, DeliveryView},
};
use std::{
    env,
    fs::OpenOptions,
    io::{BufWriter, Error as IoError, Result as StdResult, Write},
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::Instant,
};
use uuid::Uuid;

const OUTPUT_ENV: &str = "NG_MEASURE_FANOUT_ACTOR_TRACE";
const MAX_ROWS: usize = 32_768;
static CAPTURE: OnceLock<Option<Capture>> = OnceLock::new();

struct Capture {
    origin: Instant,
    path: PathBuf,
    rows: Mutex<Rows>,
}

struct Rows {
    data: Vec<Row>,
    limit_reached: bool,
}

struct Row {
    app: i32,
    at_ns: u128,
    activity: Activity,
    event: Event,
}

enum Event {
    Submit(Selected),
    Complete(Uuid, &'static str),
}

fn capture() -> Option<&'static Capture> {
    CAPTURE
        .get_or_init(|| {
            Some(Capture {
                path: PathBuf::from(env::var_os(OUTPUT_ENV)?),
                origin: Instant::now(),
                rows: Mutex::new(Rows {
                    data: Vec::with_capacity(MAX_ROWS),
                    limit_reached: false,
                }),
            })
        })
        .as_ref()
}

pub(super) fn enabled() -> bool {
    capture().is_some()
}

impl Capture {
    fn record(&self, app: i32, activity: Activity, event: Event) {
        if let Ok(mut rows) = self.rows.lock() {
            if rows.data.len() == MAX_ROWS {
                rows.limit_reached = true;
                return;
            }
            rows.data.push(Row {
                app,
                at_ns: self.origin.elapsed().as_nanos(),
                activity,
                event,
            });
        }
    }

    fn write(&self, mut output: impl Write) -> StdResult<()> {
        let rows = self
            .rows
            .lock()
            .map_err(|_| IoError::other("fan-out observation is invalid"))?;
        if rows.limit_reached || rows.data.is_empty() {
            return Err(IoError::other(
                "fan-out observation is empty or exceeded its row bound",
            ));
        }
        for row in &rows.data {
            let Row {
                app,
                at_ns,
                activity,
                event,
            } = row;
            let Activity {
                active,
                ordinary,
                mailbox,
            } = activity;
            match event {
                Event::Submit(sample) => writeln!(
                    output,
                    "submit\t{at_ns}\t{app}\t{}\t{}\t{}\t{}\t{}\t{active}\t{ordinary}\t{mailbox}",
                    sample.delivery,
                    sample.device,
                    sample.sample,
                    sample.batch_wall_ms,
                    sample.kind,
                )?,
                Event::Complete(delivery, kind) => writeln!(
                    output,
                    "complete\t{at_ns}\t{app}\t{delivery}\t{kind}\t{active}\t{ordinary}\t{mailbox}",
                )?,
            }
        }
        output.flush()
    }
}

pub(super) struct Selected {
    delivery: Uuid,
    device: i32,
    sample: u16,
    batch_wall_ms: i64,
    kind: &'static str,
}

impl Selected {
    pub(super) fn from_request(request: &DeliveryRequest) -> Option<Self> {
        capture()?;
        let DeliveryView::Telemetry(batch) = request.data.view() else {
            return None;
        };
        if batch.device_name != "slow-sink-meter" {
            return None;
        }
        if batch.values.len() != 1 {
            return None;
        }
        let sample = batch.values.get(0)?;
        let Some(BorrowedValue::UInt16(value)) = sample.value else {
            return None;
        };
        Some(Self {
            delivery: request.delivery_id,
            device: batch.device_id,
            sample: value,
            batch_wall_ms: batch.timestamp.timestamp_millis(),
            kind: match sample.update_kind {
                SampleUpdateKind::Observation => "observation",
                SampleUpdateKind::Freshness => "freshness",
                SampleUpdateKind::SourceGap => "sourceGap",
            },
        })
    }
}

/// Counts held by the original actor immediately after an attempt enters or leaves.
pub(super) struct Activity {
    pub(super) active: usize,
    pub(super) ordinary: usize,
    pub(super) mailbox: usize,
}

impl Activity {
    pub(super) fn submitted(self, app: i32, sample: Selected) {
        if let Some(owner) = capture() {
            owner.record(app, self, Event::Submit(sample));
        }
    }

    pub(super) fn completed(self, app: i32, expected: Uuid, receipt: Option<&DeliveryReceipt>) {
        let Some(owner) = capture() else { return };
        let evidence = match receipt {
            Some(actual)
                if actual.delivery_id == expected
                    && actual.confirmation == DeliveryConfirmation::BrokerAcknowledged =>
            {
                "broker_ack"
            }
            Some(_) => "other",
            None => "failed",
        };
        owner.record(app, self, Event::Complete(expected, evidence));
    }
}

/// Write the buffered observations after the owned Gateway has stopped.
pub fn write() -> StdResult<()> {
    if env::var_os(OUTPUT_ENV).is_none() {
        return Ok(());
    }
    let owner = CAPTURE
        .get()
        .and_then(Option::as_ref)
        .ok_or_else(|| IoError::other("fan-out observation never started"))?;
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&owner.path)?;
    owner.write(BufWriter::new(output))
}
