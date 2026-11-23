//! Fixed quality-3 paths, explicit finish and destroy-only cancellation cleanup.

pub mod stream;

use crate::{CompressionFailure, Encoded, EncodingError};
use ::brotli::enc::{
    command::Command,
    encode::{
        BrotliEncoderDestroyInstance, BrotliEncoderOperation, BrotliEncoderParameter,
        BrotliEncoderStateStruct,
    },
    StandardAlloc,
};
use std::mem::size_of;

/// Quality 3 uses ComputeLgBlock=14, independently of the window parameter.
const BLOCK: usize = 1 << 14;
/// The unchanged maximum Brotli window used by HTTP streaming.
const MAX_WINDOW_BITS: u32 = 22;
/// Maximum retained meta-block history for the fixed streaming profile.
const STREAM_HISTORY_BYTES: usize = 1 << (MAX_WINDOW_BITS + 1);

/// Use the available source history rather than an unnecessary 4MiB window.
fn window_bits(length: usize) -> Result<u32, EncodingError> {
    let history = length
        .checked_add(16)
        .ok_or(EncodingError::Overflow("brotli source history"))?;
    Ok((usize::BITS - history.saturating_sub(1).leading_zeros()).clamp(10, MAX_WINDOW_BITS))
}

/// Ring growth, command replacement, storage and the H3 table are the only
/// heap paths for this private quality-3/Generic/non-logging encoder profile.
pub(super) fn workspace_bytes(length: usize) -> Result<usize, EncodingError> {
    workspace_bytes_for(length, window_bits(length)?, length >= BLOCK)
}

/// Reserve the bounded native workspace before a streaming expansion.
/// This is a profile capacity bound, not a measurement of private allocations.
pub(super) fn stream_workspace_bytes(
    history: usize,
    full_ring: bool,
) -> Result<usize, EncodingError> {
    workspace_bytes_for(
        history.min(STREAM_HISTORY_BYTES),
        MAX_WINDOW_BITS,
        full_ring,
    )
}

fn workspace_bytes_for(
    length: usize,
    window: u32,
    full_ring: bool,
) -> Result<usize, EncodingError> {
    let meta = 1usize << (window.max(14) + 1);
    let ring = if !full_ring {
        length.checked_add(9)
    } else {
        meta.checked_add(BLOCK + 9)
            // At most one old short initial ring can coexist with the full ring.
            .and_then(|n| n.checked_add(BLOCK + 9))
    }
    .ok_or(EncodingError::Overflow("brotli ring peak"))?;
    let storage = length
        .min(meta)
        .checked_add(BLOCK)
        .and_then(|n| n.checked_mul(2))
        .and_then(|n| n.checked_add(527))
        .ok_or(EncodingError::Overflow("brotli storage"))?;
    // Before a block remains unflushed, literals+commands < 0x2fff.
    // Growth adds bytes/2+1, then bytes/4+16. Both old and new can coexist.
    let commands = (0x2fffusize.min(length))
        .checked_add(3 * length.min(BLOCK) / 4 + 17)
        .and_then(|n| n.checked_mul(2 * size_of::<Command>()))
        .ok_or(EncodingError::Overflow("brotli command peak"))?;
    ring.checked_add(storage)
        .and_then(|n| n.checked_add(commands))
        .and_then(|n| n.checked_add((65538 + 8) * size_of::<u32>()))
        .ok_or(EncodingError::Overflow("brotli workspace"))
}

/// Never invoke FINISH from Drop: revocation only destroys the existing state.
struct State(BrotliEncoderStateStruct<StandardAlloc>);
impl Drop for State {
    fn drop(&mut self) {
        BrotliEncoderDestroyInstance(&mut self.0);
    }
}

pub(super) fn encode<E>(
    input: &[u8],
    output: &mut Encoded,
    checkpoint: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<(), CompressionFailure<E>> {
    checkpoint(workspace_bytes(input.len())?).map_err(CompressionFailure::Checkpoint)?;
    let mut state = State(BrotliEncoderStateStruct::new(StandardAlloc::default()));
    for (parameter, value) in [
        (BrotliEncoderParameter::BROTLI_PARAM_QUALITY, 3),
        (
            BrotliEncoderParameter::BROTLI_PARAM_LGWIN,
            window_bits(input.len())?,
        ),
    ] {
        if !state.0.set_parameter(parameter, value) {
            return Err(EncodingError::Brotli.into());
        }
    }
    let mut source = 0usize;
    let mut total = Some(0);
    let mut scratch = [0u8; BLOCK];
    let mut callback = |_: &mut ::brotli::enc::interface::PredictionModeContextMap<
        ::brotli::enc::interface::InputReferenceMut,
    >,
                        _: &mut [::brotli::enc::interface::StaticCommand],
                        _: ::brotli::enc::interface::InputPair,
                        _: &mut StandardAlloc| {};
    while source < input.len() {
        let end = source.saturating_add(BLOCK).min(input.len());
        let bytes = &input[source..end];
        let mut available = bytes.len();
        let mut offset = 0;
        loop {
            checkpoint(available).map_err(CompressionFailure::Checkpoint)?;
            let before = available;
            let mut room = scratch.len();
            let mut written = 0;
            if !state.0.compress_stream(
                BrotliEncoderOperation::BROTLI_OPERATION_PROCESS,
                &mut available,
                bytes,
                &mut offset,
                &mut room,
                &mut scratch,
                &mut written,
                &mut total,
                &mut callback,
            ) {
                return Err(EncodingError::Brotli.into());
            }
            output.append(&scratch[..written], checkpoint)?;
            if available == 0 {
                break;
            }
            if available == before && written == 0 {
                return Err(EncodingError::Invariant("brotli input progress").into());
            }
        }
        source = end;
    }
    while !state.0.is_finished() {
        checkpoint(0).map_err(CompressionFailure::Checkpoint)?;
        let mut available = 0;
        let mut offset = 0;
        let mut room = scratch.len();
        let mut written = 0;
        if !state.0.compress_stream(
            BrotliEncoderOperation::BROTLI_OPERATION_FINISH,
            &mut available,
            &[],
            &mut offset,
            &mut room,
            &mut scratch,
            &mut written,
            &mut total,
            &mut callback,
        ) {
            return Err(EncodingError::Brotli.into());
        }
        output.append(&scratch[..written], checkpoint)?;
        if written == 0 && !state.0.is_finished() {
            return Err(EncodingError::Invariant("brotli finish progress").into());
        }
    }
    Ok(())
}
