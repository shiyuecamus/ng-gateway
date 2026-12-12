//! Observe allocator requests made by the isolated Kafka image's encoding thread.

use ng_gateway_northward_codec::observation::TraceFile;
use ng_gateway_sdk::ffi::allocation_observation::{ImageAllocationScope, ObservedAllocator};
use std::{
    alloc::System,
    fs::File,
    io::{Cursor, Error as IoError, Result as StdResult, Write},
    process,
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
    time::Instant,
};

#[global_allocator]
static OBSERVED: ObservedAllocator<System> = ObservedAllocator::image(System);

static TRACE: TraceFile = TraceFile::new("NG_PHASE01_MAPPING_ALLOCATION_TRACE");
static START: OnceLock<Instant> = OnceLock::new();
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) struct Sample {
    started: Instant,
    origin: Instant,
    destination: &'static File,
    allocations: ImageAllocationScope,
    app: i32,
    route: u8,
    timestamp_ms: i64,
    first_point: i32,
}

impl Sample {
    /// Start the counter on the original synchronous encoder thread.
    pub(crate) fn begin<'a>(
        inputs: impl FnOnce() -> Option<(i32, &'a str, i64, i32)>,
    ) -> Option<Self> {
        let destination = TRACE.destination()?;
        let (app, topic, timestamp_ms, first_point) = inputs()?;
        if !ImageAllocationScope::allocator_used() {
            TRACE.failed(IoError::other(
                "the original Kafka image allocator was not observed",
            ));
            return None;
        }
        let route = if topic.ends_with("-a") {
            b'a'
        } else if topic.ends_with("-b") {
            b'b'
        } else {
            TRACE.failed(IoError::other("unknown measured mapping topic"));
            return None;
        };
        let origin = *START.get_or_init(Instant::now);
        let started = Instant::now();
        let Some(allocations) = ImageAllocationScope::begin() else {
            TRACE.failed(IoError::other(
                "mapping allocator could not begin its synchronous scope",
            ));
            return None;
        };
        Some(Self {
            started,
            origin,
            destination,
            allocations,
            app,
            route,
            timestamp_ms,
            first_point,
        })
    }

    /// Finish measurement independently of the business encoder result.
    pub(crate) fn finish(self, succeeded: bool) {
        if let Err(error) = self.write(succeeded) {
            TRACE.failed(error);
        }
    }

    fn write(self, succeeded: bool) -> StdResult<()> {
        let elapsed = self.started.elapsed().as_nanos();
        let counts = self
            .allocations
            .finish()
            .ok_or_else(|| IoError::other("mapping allocation scope disappeared or overflowed"))?;
        let index = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let mut row = [0u8; 192];
        let mut writer = Cursor::new(row.as_mut_slice());
        writeln!(
            writer,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            process::id(),
            index,
            self.app,
            self.started.duration_since(self.origin).as_nanos(),
            elapsed,
            counts.requests,
            counts.bytes,
            u8::from(succeeded),
            char::from(self.route),
            self.timestamp_ms,
            self.first_point,
        )?;
        let length = writer.position() as usize;
        let mut output = self.destination;
        output.write_all(&row[..length])
    }
}
