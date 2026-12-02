//! Capture the measured mapped encoder stages in isolated native benchmark images.

use super::NorthwardData;
use std::{
    env,
    fs::{File, OpenOptions},
    io::{self, Cursor, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
    time::Instant,
};

static DESTINATION: OnceLock<io::Result<Option<File>>> = OnceLock::new();
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(super) struct MappingObservation {
    pub(super) start: Option<Instant>,
    app: i32,
    points: usize,
    compilations: u8,
    compile_ns: u128,
}

impl MappingObservation {
    /// Begin before the actual configuration traversal or construction.
    pub(super) fn new(app: i32, data: &NorthwardData) -> io::Result<Self> {
        let destination = DESTINATION.get_or_init(|| {
            env::var_os("NG_PHASE01_MAPPING_OBSERVATION")
                .map(|path| OpenOptions::new().append(true).open(path))
                .transpose()
        });
        let start = destination
            .as_ref()
            .map_err(|error| io::Error::from(error.kind()))?
            .as_ref()
            .map(|_| Instant::now());
        let points = match data {
            NorthwardData::Telemetry(data) => data.values.len(),
            NorthwardData::Attributes(data) => {
                data.client_attributes.len()
                    + data.shared_attributes.len()
                    + data.server_attributes.len()
            }
            _ => 0,
        };
        Ok(Self {
            start,
            app,
            points,
            compilations: 0,
            compile_ns: 0,
        })
    }

    /// Record the completed real compiler call even when it returned an error.
    pub(super) fn compiled(&mut self, clock: Option<Instant>) {
        if let Some(clock) = clock {
            self.compilations += 1;
            self.compile_ns += clock.elapsed().as_nanos();
        }
    }

    /// Append the raw row after the real encoder finishes.
    pub(super) fn finish(self, success: bool, written: usize) -> io::Result<()> {
        let Some(start) = self.start else {
            return Ok(());
        };
        let total_ns = start.elapsed().as_nanos();
        let Some(destination) = DESTINATION
            .get()
            .and_then(|result| result.as_ref().ok())
            .and_then(Option::as_ref)
        else {
            return Err(io::Error::other(
                "mapping observation destination disappeared",
            ));
        };
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let mut row = [0u8; 192];
        let mut cursor = Cursor::new(row.as_mut_slice());
        writeln!(
            cursor,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            std::process::id(),
            sequence,
            self.app,
            self.points,
            self.compilations,
            self.compile_ns,
            total_ns,
            if success { written } else { 0 },
        )?;
        let length = cursor.position() as usize;
        let mut file = destination;
        file.write_all(&row[..length])
    }
}

/// Count bytes accepted by the existing bounded output writer.
pub(super) struct Output<'a, W> {
    pub(super) writer: &'a mut W,
    pub(super) written: usize,
}

impl<W: Write> Write for Output<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.writer.write(bytes)?;
        self.written = self
            .written
            .checked_add(count)
            .ok_or_else(|| io::Error::other("encoder observation size overflow"))?;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}
