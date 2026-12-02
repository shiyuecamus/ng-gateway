//! Observe allocator requests made by the isolated Kafka image's encoding thread.

use ng_gateway_sdk::ffi::preparation_observer::{AllocationScope, ObservedAllocator};
use std::{
    alloc::System,
    env,
    fs::{File, OpenOptions},
    io::{self, Cursor, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
    time::Instant,
};

#[global_allocator]
static OBSERVED: ObservedAllocator<System> = ObservedAllocator::new(System);

static TRACE: OnceLock<io::Result<Option<File>>> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) struct Sample {
    started: Option<Instant>,
    allocations: Option<AllocationScope>,
    app: i32,
    route: u8,
    timestamp_ms: i64,
}

impl Sample {
    /// Start the counter on the original synchronous encoder thread.
    pub(crate) fn begin(app: i32, topic: &str, timestamp_ms: i64) -> io::Result<Self> {
        let destination = TRACE.get_or_init(|| {
            env::var_os("NG_PHASE01_MAPPING_ALLOCATION_TRACE")
                .map(|path| OpenOptions::new().append(true).open(path))
                .transpose()
        });
        let Some(_) = destination
            .as_ref()
            .map_err(|error| io::Error::from(error.kind()))?
        else {
            return Ok(Self {
                started: None,
                allocations: None,
                app,
                route: 0,
                timestamp_ms,
            });
        };
        if !AllocationScope::allocator_used() {
            return Err(io::Error::other(
                "the original Kafka image allocator was not observed",
            ));
        }
        let route = if topic.ends_with("-a") {
            b'a'
        } else if topic.ends_with("-b") {
            b'b'
        } else {
            return Err(io::Error::other("unknown measured mapping topic"));
        };
        START.get_or_init(Instant::now);
        let started = Instant::now();
        let allocations = AllocationScope::begin().ok_or_else(|| {
            io::Error::other("mapping allocator could not begin its synchronous scope")
        })?;
        Ok(Self {
            started: Some(started),
            allocations: Some(allocations),
            app,
            route,
            timestamp_ms,
        })
    }

    /// Retire the counter before formatting or writing the observation.
    pub(crate) fn finish(self, succeeded: bool) -> io::Result<()> {
        let Some(started) = self.started else {
            return Ok(());
        };
        let elapsed = started.elapsed().as_nanos();
        let counts = self
            .allocations
            .and_then(AllocationScope::finish)
            .ok_or_else(|| {
                io::Error::other("mapping allocation scope disappeared or overflowed")
            })?;
        let origin = START
            .get()
            .ok_or_else(|| io::Error::other("mapping observer clock disappeared"))?;
        let file = TRACE
            .get()
            .and_then(|result| result.as_ref().ok())
            .and_then(Option::as_ref)
            .ok_or_else(|| io::Error::other("mapping allocation trace disappeared"))?;
        let index = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let mut row = [0u8; 192];
        let mut writer = Cursor::new(row.as_mut_slice());
        writeln!(
            writer,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            std::process::id(),
            index,
            self.app,
            started.duration_since(*origin).as_nanos(),
            elapsed,
            counts.requests,
            counts.bytes,
            u8::from(succeeded),
            char::from(self.route),
            self.timestamp_ms
        )?;
        let length = writer.position() as usize;
        let mut output = file;
        output.write_all(&row[..length])
    }
}
