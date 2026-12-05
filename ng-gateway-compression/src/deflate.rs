//! Exact miniz0.8.9 state admission with explicit RFC gzip/zlib finalization.

use crate::{Compression, CompressionFailure, Encoded, EncodingError};
use crc32fast::Hasher;
use miniz_oxide::{
    deflate::{core::CompressorOxide, stream::deflate},
    DataFormat, MZFlush, MZStatus,
};
use std::mem::size_of;

/// Six fixed allocations in CompressorOxide/ParamsOxide/HashBuffers; the
/// Huffman allocation is three 288-element arrays of u16/u16/u8.
pub(super) fn workspace_bytes() -> Result<usize, EncodingError> {
    size_of::<CompressorOxide>()
        .checked_add(3 * 288 * (2 * size_of::<u16>() + size_of::<u8>()))
        .and_then(|n| n.checked_add((64 * 1024 * 13) / 10))
        .and_then(|n| n.checked_add(32768 + 258))
        .and_then(|n| n.checked_add(2 * 32768 * size_of::<u16>()))
        .ok_or(EncodingError::Overflow("miniz fixed workspace"))
}

pub(super) fn encode<E>(
    format: Compression,
    input: &[u8],
    output: &mut Encoded,
    checkpoint: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<(), CompressionFailure<E>> {
    checkpoint(workspace_bytes()?).map_err(CompressionFailure::Checkpoint)?;
    let mut state = Box::<CompressorOxide>::default();
    let gzip = format == Compression::Gzip;
    state.set_format_and_level(
        if gzip {
            DataFormat::Raw
        } else {
            DataFormat::Zlib
        },
        1,
    );
    let mut crc = Hasher::new();
    if gzip {
        // RFC1952: no optional fields, MTIME=0, fastest algorithm, unknown OS.
        output.append(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 4, 255], checkpoint)?;
    }
    let mut position = 0usize;
    let mut scratch = [0u8; 16 * 1024];
    loop {
        let end = position.saturating_add(scratch.len()).min(input.len());
        let bytes = &input[position..end];
        checkpoint(bytes.len()).map_err(CompressionFailure::Checkpoint)?;
        let result = deflate(
            &mut state,
            bytes,
            &mut scratch,
            if end == input.len() {
                MZFlush::Finish
            } else {
                MZFlush::None
            },
        );
        if gzip {
            checkpoint(result.bytes_consumed).map_err(CompressionFailure::Checkpoint)?;
            crc.update(&bytes[..result.bytes_consumed]);
        }
        position = position
            .checked_add(result.bytes_consumed)
            .ok_or(EncodingError::Overflow("deflate input progress"))?;
        output.append(&scratch[..result.bytes_written], checkpoint)?;
        match result.status {
            Ok(MZStatus::StreamEnd) => {
                if position != input.len() {
                    return Err(EncodingError::Invariant("deflate incomplete input").into());
                }
                break;
            }
            Ok(MZStatus::Ok) if result.bytes_consumed != 0 || result.bytes_written != 0 => {}
            Ok(_) => return Err(EncodingError::Invariant("deflate progress").into()),
            Err(error) => return Err(EncodingError::Deflate(error).into()),
        }
    }
    if gzip {
        output.append(&crc.finalize().to_le_bytes(), checkpoint)?;
        output.append(&(input.len() as u32).to_le_bytes(), checkpoint)?;
    }
    Ok(())
}
