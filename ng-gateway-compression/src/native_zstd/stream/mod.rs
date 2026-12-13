//! Fixed-profile Zstd streaming state, distinct from the one-shot CCtx bound.

use super::{AlignedWord, NATIVE_VERSION};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use std::{
    ffi::c_void,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
};
use zstd_sys::{
    ZSTD_EndDirective, ZSTD_ResetDirective, ZSTD_cParameter, ZSTD_inBuffer, ZSTD_outBuffer,
};

/// Matches the existing HTTP streaming encoder's output staging capacity.
const OUTPUT_BYTES: usize = 32 * 1024;

/// Both physical buffers retire before the original aggregate charge.
struct Storage {
    /// Never resized, read or cloned after native context initialization.
    workspace: Vec<AlignedWord>,
    /// Fully initialized staging; no output pointer survives a native call.
    output: Vec<u8>,
    _credit: ByteLease,
}

/// Single-threaded level3 streaming with original-domain admission before init.
///
/// The fixed native profile has no dictionary, sequence producer or worker pool.
/// Its streaming-specific static workspace cannot grow or call native malloc.
/// Only `finish` ends a frame. Dropping an abandoned or failed writer performs
/// no compression, flush or underlying writer callbacks.
pub struct ZstdWriter<W> {
    writer: W,
    storage: Storage,
    offset: usize,
    pending: usize,
    ended: bool,
    failed: bool,
}

impl<W: Write> ZstdWriter<W> {
    /// The complete workspace and staging allocation for this exact profile.
    pub fn allocation_bytes() -> StdResult<usize> {
        // SAFETY: Both scalar native queries have no pointer inputs or allocation.
        if unsafe { zstd_sys::ZSTD_versionNumber() } != NATIVE_VERSION {
            return Err(StdErrorKind::Unsupported.into());
        }
        // Unlike estimateCCtxSize, this includes the streaming history and
        // internal input/output buffers for unknown-length level3 input.
        // SAFETY: The size query takes a valid compression level and accesses no caller buffers.
        let bytes = checked(unsafe { zstd_sys::ZSTD_estimateCStreamSize(3) })?;
        bytes
            .checked_add(7)
            .map(|n| n & !7)
            .and_then(|n| n.checked_add(OUTPUT_BYTES))
            .filter(|n| *n <= isize::MAX as usize)
            .ok_or_else(|| StdErrorKind::OutOfMemory.into())
    }

    /// Reserve every physical buffer before allocation or native initialization.
    pub fn new_admitted(writer: W, budget: &ByteBudget) -> StdResult<Self> {
        let bytes = Self::allocation_bytes()?;
        let credit = budget.reserve(bytes).ok_or(StdErrorKind::OutOfMemory)?;
        let words = (bytes - OUTPUT_BYTES) / 8;
        let mut storage = Storage {
            workspace: Vec::new(),
            output: Vec::new(),
            _credit: credit,
        };
        storage
            .workspace
            .try_reserve_exact(words)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if storage.workspace.capacity() != words {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        storage
            .workspace
            .resize(words, AlignedWord { _bytes: [0; 8] });
        storage
            .output
            .try_reserve_exact(OUTPUT_BYTES)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if storage.output.capacity() != OUTPUT_BYTES {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        storage.output.resize(OUTPUT_BYTES, 0);
        let workspace = storage.workspace.as_mut_ptr().cast::<c_void>();
        // SAFETY: The complete uniquely owned allocation is live,8-aligned and
        // sized by the selected native streaming estimator. Its Vec is never
        // resized or cloned. Moving this owner does not move its backing memory.
        let context = unsafe { zstd_sys::ZSTD_initStaticCCtx(workspace, bytes - OUTPUT_BYTES) };
        if context.is_null() || context.cast::<c_void>() != workspace {
            return Err(StdErrorKind::InvalidData.into());
        }
        // SAFETY: The context is initialized and exclusively owned. These
        // no-dictionary scalar setup calls allocate nothing for a static CCtx.
        // Reset parameters explicitly so frame flags match ordinary defaults.
        unsafe {
            checked(zstd_sys::ZSTD_CCtx_reset(
                context,
                ZSTD_ResetDirective::ZSTD_reset_session_and_parameters,
            ))?;
            checked(zstd_sys::ZSTD_initCStream(context, 3))?;
            checked(zstd_sys::ZSTD_CCtx_setParameter(
                context,
                ZSTD_cParameter::ZSTD_c_nbWorkers,
                0,
            ))?;
        }
        Ok(Self {
            writer,
            storage,
            offset: 0,
            pending: 0,
            ended: false,
            failed: false,
        })
    }

    /// Borrow the actual caller writer without changing native stream state.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.writer
    }

    /// Explicitly finish one frame; errors destroy state without retrying output.
    pub fn finish(mut self) -> StdResult<W> {
        self.complete(ZSTD_EndDirective::ZSTD_e_end)?;
        Ok(self.writer)
    }

    /// Preserve pending output until the original writer has accepted it.
    fn drain(&mut self) -> StdResult<()> {
        if self.failed {
            return Err(StdErrorKind::BrokenPipe.into());
        }
        while self.offset < self.pending {
            match self
                .writer
                .write(&self.storage.output[self.offset..self.pending])
            {
                Ok(0) => {
                    self.failed = true;
                    return Err(StdErrorKind::WriteZero.into());
                }
                Ok(n) if n <= self.pending - self.offset => self.offset += n,
                Ok(_) => {
                    self.failed = true;
                    return Err(StdErrorKind::InvalidData.into());
                }
                Err(error) if error.kind() == StdErrorKind::Interrupted => {}
                Err(error) => {
                    self.failed = true;
                    return Err(error);
                }
            }
        }
        self.offset = 0;
        self.pending = 0;
        Ok(())
    }

    /// Only fully drained, healthy contexts may reenter the native stream.
    fn process(&mut self, bytes: &[u8], directive: ZSTD_EndDirective) -> StdResult<(usize, usize)> {
        if self.failed || self.ended || self.pending != 0 {
            return Err(StdErrorKind::BrokenPipe.into());
        }
        let mut input = ZSTD_inBuffer {
            src: bytes.as_ptr().cast::<c_void>(),
            size: bytes.len(),
            pos: 0,
        };
        let mut output = ZSTD_outBuffer {
            dst: self.storage.output.as_mut_ptr().cast::<c_void>(),
            size: self.storage.output.len(),
            pos: 0,
        };
        // A native error leaves the context undefined for another stream call.
        // Keep this terminal flag set on every failure; Drop never calls native.
        self.failed = true;
        // SAFETY: This is the same stable workspace address returned by native
        // init. The buffers are disjoint, live and valid for their exact lengths.
        // Single-threaded buffered mode retains no borrowed input/output slice.
        let remaining = checked(unsafe {
            zstd_sys::ZSTD_compressStream2(
                self.storage.workspace.as_mut_ptr().cast(),
                &mut output,
                &mut input,
                directive,
            )
        })?;
        if input.pos > bytes.len() || output.pos > self.storage.output.len() {
            return Err(StdErrorKind::InvalidData.into());
        }
        self.failed = false;
        self.pending = output.pos;
        Ok((input.pos, remaining))
    }

    /// Flush/end requires repeated calls until all native buffered output exits.
    fn complete(&mut self, directive: ZSTD_EndDirective) -> StdResult<()> {
        loop {
            self.drain()?;
            if self.ended {
                return Ok(());
            }
            let (_, remaining) = self.process(&[], directive)?;
            if remaining == 0 {
                if directive == ZSTD_EndDirective::ZSTD_e_end {
                    self.ended = true;
                }
                return self.drain();
            }
            if self.pending == 0 {
                self.failed = true;
                return Err(StdErrorKind::InvalidData.into());
            }
        }
    }
}

impl<W: Write> Write for ZstdWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        loop {
            self.drain()?;
            let (consumed, _) = self.process(bytes, ZSTD_EndDirective::ZSTD_e_continue)?;
            if consumed > 0 || bytes.is_empty() {
                return Ok(consumed);
            }
            if self.pending == 0 {
                self.failed = true;
                return Err(StdErrorKind::InvalidData.into());
            }
        }
    }

    fn flush(&mut self) -> StdResult<()> {
        self.complete(ZSTD_EndDirective::ZSTD_e_flush)?;
        if let Err(error) = self.writer.flush() {
            self.failed = true;
            return Err(error);
        }
        Ok(())
    }
}

/// Preserve the native numeric failure as the I/O error's typed source.
fn checked(code: usize) -> StdResult<usize> {
    super::checked(code).map_err(IoError::other)
}

#[cfg(test)]
#[path = "../../../tests/unit/native_zstd/stream.rs"]
mod tests;
