//! Measure allocator requests in isolated native preparation and encoding workloads.

use super::allocation_observation::{AllocationCounts, ImageAllocationScope};
use std::{
    env,
    fs::{File, OpenOptions},
    io::{Error as IoError, Result as StdResult, Write},
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

const OUTPUT_ENV: &str = "NG_GATEWAY_P01_COLLECTION_IMAGE_TSV";
const MAX_CALLBACKS: u64 = 131_072;
const HEADER: &[u8] =
    b"ng-gateway.p01.collection-image.v1\nordinal\tallocations\tallocated_bytes\n";

struct Recorder {
    output: File,
    ordinal: u64,
    active: bool,
    failed: bool,
}

static RECORDER: OnceLock<Option<Mutex<Recorder>>> = OnceLock::new();
impl Recorder {
    fn open(path: PathBuf) -> StdResult<Self> {
        if !path.is_absolute() {
            return Err(IoError::other(
                "image preparation trace requires an absolute path",
            ));
        }
        let mut output = OpenOptions::new().write(true).create_new(true).open(path)?;
        output.write_all(HEADER)?;
        Ok(Self {
            output,
            ordinal: 0,
            active: false,
            failed: false,
        })
    }

    fn begin(&mut self) -> Option<u64> {
        if self.failed || self.active || self.ordinal == MAX_CALLBACKS {
            self.invalidate();
            return None;
        }
        self.active = true;
        self.ordinal += 1;
        Some(self.ordinal)
    }

    fn record(&mut self, ordinal: u64, counts: AllocationCounts) {
        if self.failed {
            return;
        }
        if !self.active || self.ordinal != ordinal {
            self.invalidate();
            return;
        }
        self.active = false;
        if writeln!(
            self.output,
            "{ordinal}\t{}\t{}",
            counts.requests, counts.bytes
        )
        .is_err()
        {
            self.failed = true;
        }
    }

    fn invalidate(&mut self) {
        self.failed = true;
        let _ = self.output.write_all(b"invalid\n");
    }
}

/// Scope the image allocator to the actual synchronous C preparation callback.
pub(super) struct Capture {
    recorder: &'static Mutex<Recorder>,
    ordinal: u64,
    allocations: Option<ImageAllocationScope>,
}

impl Capture {
    pub(super) fn begin() -> Option<Self> {
        let recorder = RECORDER.get_or_init(|| {
            let path = PathBuf::from(env::var_os(OUTPUT_ENV)?);
            match Recorder::open(path) {
                Ok(recorder) => Some(Mutex::new(recorder)),
                Err(cause) => {
                    tracing::error!(%cause, "could not open the image collection preparation trace");
                    None
                }
            }
        }).as_ref()?;
        if !ImageAllocationScope::allocator_used() {
            if let Ok(mut recorder) = recorder.lock() {
                recorder.invalidate();
            }
            return None;
        }
        let ordinal = recorder.lock().ok()?.begin()?;
        let Some(allocations) = ImageAllocationScope::begin() else {
            if let Ok(mut recorder) = recorder.lock() {
                recorder.invalidate();
            }
            return None;
        };
        Some(Self {
            recorder,
            ordinal,
            allocations: Some(allocations),
        })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let measured = self
            .allocations
            .take()
            .and_then(ImageAllocationScope::finish);
        if let Ok(mut recorder) = self.recorder.lock() {
            if let Some(counts) = measured {
                recorder.record(self.ordinal, counts);
            } else {
                recorder.invalidate();
            }
        }
    }
}
