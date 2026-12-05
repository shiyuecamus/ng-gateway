//! Audited native ABI boundary over a caller-owned static CCtx workspace.

pub mod stream;

use crate::{CompressionFailure, Encoded, EncodingError};
use std::{ffi::c_void, mem};

/// The exact vendored native ABI audited with zstd-sys2.1.2.
const NATIVE_VERSION: u32 = 10507;

#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct AlignedWord {
    /// Storage is accessed exclusively by the audited C workspace interface.
    _bytes: [u8; 8],
}

pub(super) fn workspace_bytes(input_bytes: usize) -> Result<usize, EncodingError> {
    // SAFETY: A read-only version query has no pointer inputs or allocation.
    let version = unsafe { zstd_sys::ZSTD_versionNumber() };
    if version != NATIVE_VERSION {
        return Err(EncodingError::Invariant("pinned native Zstd version"));
    }
    let input_bytes = u64::try_from(input_bytes)
        .map_err(|_| EncodingError::Overflow("zstd known input length"))?;
    // SAFETY: Both pinned static ABI queries are read-only and allocate nothing.
    // These are the fixed level3/no-dictionary parameters the one-shot call uses.
    // The upstream estimator covers both row-match choices. Zero is intentionally
    // the documented unknown-size case, retaining its conservative native bound.
    let bound = unsafe {
        let parameters = zstd_sys::ZSTD_getCParams(3, input_bytes, 0);
        zstd_sys::ZSTD_estimateCCtxSize_usingCParams(parameters)
    };
    checked(bound)?
        .checked_add(7)
        .map(|n| n & !7)
        .filter(|n| *n <= isize::MAX as usize)
        .ok_or(EncodingError::Overflow("zstd static workspace"))
}

fn checked(code: usize) -> Result<usize, EncodingError> {
    // SAFETY: ZSTD_isError only inspects the numeric return code.
    if unsafe { zstd_sys::ZSTD_isError(code) } == 0 {
        Ok(code)
    } else {
        Err(EncodingError::Zstd(code))
    }
}

pub(super) fn encode<E>(
    input: &[u8],
    output: &mut Encoded,
    workspace_bytes: usize,
    checkpoint: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<(), CompressionFailure<E>> {
    if !workspace_bytes.is_multiple_of(mem::size_of::<AlignedWord>()) {
        return Err(EncodingError::Invariant("zstd aligned workspace size").into());
    }
    checkpoint(workspace_bytes).map_err(CompressionFailure::Checkpoint)?;
    let mut workspace = Vec::<AlignedWord>::new();
    workspace
        .try_reserve_exact(workspace_bytes / 8)
        .map_err(EncodingError::from)?;
    if workspace.capacity() != workspace_bytes / 8 {
        return Err(EncodingError::Invariant("pinned aligned workspace capacity").into());
    }
    workspace.resize(workspace_bytes / 8, AlignedWord { _bytes: [0; 8] });
    // SAFETY: AlignedWord storage is 8-aligned, initialized and uniquely borrowed. Its
    // complete allocation stays live and unmoved through the one-shot call.
    // ZSTD1.5.7 static CCtx never mallocs/resizes and has no corresponding free.
    let context = unsafe {
        zstd_sys::ZSTD_initStaticCCtx(workspace.as_mut_ptr().cast::<c_void>(), workspace_bytes)
    };
    if context.is_null() {
        return Err(EncodingError::Invariant("zstd static context creation").into());
    }
    // SAFETY: Size-only query; returns a checked numeric bound for one-shot input.
    let bound = checked(unsafe { zstd_sys::ZSTD_compressBound(input.len()) })?;
    checkpoint(bound).map_err(CompressionFailure::Checkpoint)?;
    output.reserve(bound)?;
    output.data.resize(bound, 0);
    checkpoint(input.len()).map_err(CompressionFailure::Checkpoint)?;
    // SAFETY: The static context points into the unique live aligned workspace.
    // Input and output have disjoint valid slices of the lengths provided. The
    // fixed one-shot level3 call resets advanced parameters, never starts workers
    // or creates a dictionary, and retains no source/output pointer on return.
    let size = checked(unsafe {
        zstd_sys::ZSTD_compressCCtx(
            context,
            output.data.as_mut_ptr().cast::<c_void>(),
            bound,
            input.as_ptr().cast::<c_void>(),
            input.len(),
            3,
        )
    })?;
    if size > bound {
        return Err(EncodingError::Invariant("zstd output bound").into());
    }
    output.data.truncate(size);
    checkpoint(0).map_err(CompressionFailure::Checkpoint)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{encode, CompressionFailure, Encoded, EncodingError};
    use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
    use std::{convert::Infallible, io::Result as StdResult};

    #[test]
    fn rejects_partial_workspace_word() -> StdResult<()> {
        let budget = ByteBudget::try_new(4096)?;
        let baseline = budget.used_bytes();
        let mut output = Encoded {
            data: Vec::new(),
            lease: ByteLease::new(budget.clone()),
        };
        let mut checkpoints = 0;
        let rejected = encode(b"a", &mut output, 1, &mut |_| {
            checkpoints += 1;
            Ok::<(), Infallible>(())
        });
        assert!(matches!(
            rejected,
            Err(CompressionFailure::Encoding(EncodingError::Invariant(
                "zstd aligned workspace size"
            )))
        ));
        assert_eq!(checkpoints, 0);
        assert!(output.data.is_empty());
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }
}
