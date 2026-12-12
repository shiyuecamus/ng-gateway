//! Capture the measured mapped encoder stages in isolated native benchmark images.

use crate::observation::TraceFile;
use ng_gateway_sdk::{
    delivery_view::DeliveryView, ffi::allocation_observation::ImageAllocationScope,
};
use std::{
    fmt::Arguments,
    fs::File,
    io::{Cursor, Error as IoError, Result as StdResult, Write},
    num::NonZeroU64,
    process,
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
    time::Instant,
};

static TRACE: TraceFile = TraceFile::new("NG_PHASE01_MAPPING_OBSERVATION");
static SEQUENCE: AtomicU64 = AtomicU64::new(0);
static PLAN_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static ORIGIN: OnceLock<Instant> = OnceLock::new();

fn clock(at: Instant) -> u128 {
    at.saturating_duration_since(*ORIGIN.get_or_init(|| at))
        .as_nanos()
}

fn append(mut file: &File, fields: Arguments<'_>) -> StdResult<()> {
    let mut row = [0u8; 256];
    let mut cursor = Cursor::new(row.as_mut_slice());
    writeln!(cursor, "{fields}")?;
    let length = cursor.position() as usize;
    file.write_all(&row[..length])
}

pub(super) struct MappingObservation {
    start: Instant,
    destination: &'static File,
    app: i32,
    points: usize,
    timestamp_ms: i64,
    first_point: i32,
    plan: NonZeroU64,
}

impl MappingObservation {
    /// Begin before the actual configuration traversal or construction.
    pub(super) fn begin<'a>(
        inputs: impl FnOnce() -> (i32, DeliveryView<'a>, Option<NonZeroU64>),
    ) -> Option<Self> {
        let destination = TRACE.destination()?;
        let start = Instant::now();
        let (app, view, plan) = inputs();
        let Some(plan) = plan else {
            TRACE.failed(IoError::other("Mapped encoding has no measured activation"));
            return None;
        };
        let timestamp_ms = view.timestamp_ms();
        let (points, first_point) = match view {
            DeliveryView::Telemetry(data) => (data.values.len(), data.values.get(0)),
            DeliveryView::Attributes(data) => (
                data.client_attributes.len()
                    + data.shared_attributes.len()
                    + data.server_attributes.len(),
                data.first_sample(),
            ),
            _ => (0, None),
        };
        Some(Self {
            start,
            destination,
            app,
            points,
            timestamp_ms,
            first_point: first_point.map_or(0, |p| p.point_id),
            plan,
        })
    }

    /// Observe the actual bounded compiler, separately from every delivery using its result.
    pub(super) fn compile<T, E>(
        work: impl FnOnce() -> Result<T, E>,
    ) -> Result<(T, Option<NonZeroU64>), E> {
        let Some(file) = TRACE.destination() else {
            return work().map(|plan| (plan, None));
        };
        let Some(id) = PLAN_SEQUENCE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .ok()
            .and_then(|id| NonZeroU64::new(id + 1))
        else {
            TRACE.failed(IoError::other("Mapping activation identity exhausted"));
            return work().map(|plan| (plan, None));
        };
        let start = Instant::now();
        let at = clock(start);
        let allocations = ImageAllocationScope::begin();
        let result = work();
        let counts = allocations.and_then(ImageAllocationScope::finish);
        let elapsed = start.elapsed().as_nanos();
        let success = u8::from(result.is_ok());
        let write = match counts {
            Some(cost) => append(
                file,
                format_args!(
                    "compile\t{}\t{id}\t{at}\t{elapsed}\t{success}\t{}\t{}",
                    process::id(),
                    cost.requests,
                    cost.bytes
                ),
            ),
            None => append(
                file,
                format_args!(
                    "compile\t{}\t{id}\t{at}\t{elapsed}\t{success}\t-\t-",
                    process::id()
                ),
            ),
        };
        if let Err(error) = write {
            TRACE.failed(error);
        }
        result.map(|plan| (plan, Some(id)))
    }

    fn finish(self, success: bool, written: usize) -> StdResult<()> {
        let total_ns = self.start.elapsed().as_nanos();
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        append(
            self.destination,
            format_args!(
                "encode\t{}\t{sequence}\t{}\t{}\t{}\t{}\t{total_ns}\t{}\t{}\t{}",
                process::id(),
                self.app,
                self.points,
                self.plan,
                clock(self.start),
                if success { written } else { 0 },
                self.timestamp_ms,
                self.first_point
            ),
        )
    }

    pub(super) fn encode<W: Write, T, E>(
        self,
        output: &mut W,
        work: impl FnOnce(&mut Output<'_, W>) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut measured = Output {
            writer: output,
            written: Some(0),
        };
        let result = work(&mut measured);
        let recorded = measured
            .written
            .ok_or_else(|| IoError::other("encoder observation size overflow"))
            .and_then(|count| self.finish(result.is_ok(), count));
        if let Err(cause) = recorded {
            TRACE.failed(cause);
        }
        result
    }
}

/// Count bytes accepted by the existing bounded output writer.
pub(super) struct Output<'a, W> {
    writer: &'a mut W,
    written: Option<usize>,
}

impl<W: Write> Write for Output<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        let count = self.writer.write(bytes)?;
        self.written = self.written.and_then(|written| written.checked_add(count));
        Ok(count)
    }

    fn flush(&mut self) -> StdResult<()> {
        self.writer.flush()
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/mapping_observation.rs"]
mod tests;
