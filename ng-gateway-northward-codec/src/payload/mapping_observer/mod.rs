//! Capture the measured mapped encoder stages in isolated native benchmark images.

use crate::observation::TraceFile;
use ng_gateway_sdk::delivery_view::DeliveryView;
use std::{
    fs::File,
    io::{Cursor, Error as IoError, Result as StdResult, Write},
    process,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

static TRACE: TraceFile = TraceFile::new("NG_PHASE01_MAPPING_OBSERVATION");
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(super) struct MappingObservation {
    start: Instant,
    destination: &'static File,
    app: i32,
    points: usize,
    compilations: u8,
    compile_ns: u128,
}

impl MappingObservation {
    /// Begin before the actual configuration traversal or construction.
    pub(super) fn begin<'a>(inputs: impl FnOnce() -> (i32, DeliveryView<'a>)) -> Option<Self> {
        let destination = TRACE.destination()?;
        let start = Instant::now();
        let (app, view) = inputs();
        let points = match view {
            DeliveryView::Telemetry(data) => data.values.len(),
            DeliveryView::Attributes(data) => {
                data.client_attributes.len()
                    + data.shared_attributes.len()
                    + data.server_attributes.len()
            }
            _ => 0,
        };
        Some(Self {
            start,
            destination,
            app,
            points,
            compilations: 0,
            compile_ns: 0,
        })
    }

    /// Record a completed compiler call in unit observation fixtures.
    #[cfg(test)]
    pub(super) fn compile<T>(observer: Option<&mut Self>, work: impl FnOnce() -> T) -> T {
        let Some(observer) = observer else {
            return work();
        };
        let clock = Instant::now();
        let result = work();
        observer.compilations += 1;
        observer.compile_ns += clock.elapsed().as_nanos();
        result
    }

    /// Append the raw row after the real encoder finishes.
    fn finish(self, success: bool, written: usize) -> StdResult<()> {
        let total_ns = self.start.elapsed().as_nanos();
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let mut row = [0u8; 192];
        let mut cursor = Cursor::new(row.as_mut_slice());
        writeln!(
            cursor,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            process::id(),
            sequence,
            self.app,
            self.points,
            self.compilations,
            self.compile_ns,
            total_ns,
            if success { written } else { 0 },
        )?;
        let length = cursor.position() as usize;
        let mut file = self.destination;
        file.write_all(&row[..length])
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
