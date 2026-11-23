//! Operation-local reservations for the pinned producer codec profiles.
use crate::{error::ProducerError, executor::PayloadAdmission};
use bytes::Bytes;
use std::io;

pub(super) fn admit(
    admission: Option<&PayloadAdmission>,
    capacity: impl FnOnce() -> io::Result<usize>,
) -> Result<Option<Bytes>, ProducerError> {
    admission
        .map(|admit| capacity().and_then(|bytes| admit(bytes)))
        .transpose()
        .map_err(ProducerError::Io)
}

#[cfg(feature = "lz4")]
pub(super) fn lz4_capacity(mode: lz4::block::CompressionMode) -> usize {
    match mode {
        // The pinned 1.10.0 state and largest optimal-parser table can overlap.
        lz4::block::CompressionMode::HIGHCOMPRESSION(_) => 262_200 + (4096 + 3) * 16,
        // The one-shot standard state is fixed stack scratch in the pinned build.
        _ => 16_416,
    }
}

#[cfg(feature = "flate2")]
// Bounds the pinned default zlib-rs window, chain, hash and pending buffers,
// including their state. It also covers the selected standalone miniz backend.
pub(super) const ZLIB_CAPACITY: usize = 512 * 1024;

#[cfg(feature = "snap")]
pub(super) fn snappy_capacity(input_bytes: usize) -> usize {
    // The encoder owns a 1024-entry inline table and allocates a 16K-entry
    // table when the first block exceeds it.
    2 * 1024 + if input_bytes > 1024 { 32 * 1024 } else { 0 }
}

#[cfg(feature = "zstd")]
// Pinned 1.5.7 ZSTD_estimateCStreamSize values for the single-threaded,
// dictionary-free streaming profile with an unknown input size.
// Row zero represents negative fast levels. Level zero uses row three.
const ZSTD_STREAM_ESTIMATES_157: [usize; 23] = [
    1_336_857,
    1_369_625,
    2_090_521,
    3_663_385,
    4_974_105,
    6_022_681,
    6_022_681,
    9_168_409,
    9_168_409,
    17_557_017,
    30_139_929,
    30_139_929,
    55_305_753,
    55_305_753,
    55_305_753,
    72_082_969,
    72_082_969,
    72_082_969,
    72_082_969,
    93_848_215,
    202_900_119,
    404_226_711,
    874_070_679,
];

#[cfg(feature = "zstd")]
pub(super) fn zstd_capacity(level: i32) -> io::Result<usize> {
    const MAX_LEVEL: i32 = 22;
    if zstd::zstd_safe::version_number() != 10507 || zstd::zstd_safe::max_c_level() != MAX_LEVEL {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsupported Zstd producer workspace profile",
        ));
    }
    let level = if level == 0 {
        zstd::DEFAULT_COMPRESSION_LEVEL
    } else {
        level
    };
    let index = level.clamp(0, MAX_LEVEL) as usize;
    // Keep an explicit margin for alignment and context layout differences.
    Ok(ZSTD_STREAM_ESTIMATES_157[index] + 64 * 1024)
}
