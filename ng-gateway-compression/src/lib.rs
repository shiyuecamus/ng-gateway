//! Synchronous codec ownership with admission before state, output and growth.
//!
//! The caller owns execution, cancellation, the absolute deadline and publication.
//! No codec creates a worker or retains input after returning. Streaming writers
//! send output only through the writer supplied by their caller.

use miniz_oxide::MZError;
pub mod brotli;
mod deflate;
pub mod native_zstd;

use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use std::{
    collections::TryReserveError,
    fmt::{Display, Formatter, Result as FmtResult},
};
use thiserror::Error;

/// The supported coded HTTP representations, in server preference order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Compression {
    /// Brotli quality 3 with an input-sized window capped at 22 bits.
    Brotli,
    /// Single-threaded Zstandard level 3.
    Zstd,
    /// RFC 1952 gzip, with deterministic metadata and miniz level 1.
    Gzip,
    /// The zlib-wrapped deflate coding, using miniz level 1.
    Deflate,
}

impl Compression {
    /// Every supported encoded representation; identity remains the caller's input.
    pub const ALL: [Self; 4] = [Self::Brotli, Self::Zstd, Self::Gzip, Self::Deflate];

    /// The exact content-coding token, without allocating a header string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Brotli => "br",
            Self::Zstd => "zstd",
            Self::Gzip => "gzip",
            Self::Deflate => "deflate",
        }
    }

    /// Source-audited state allocation bound for this fixed encoder profile.
    pub fn workspace_bytes(self, input_bytes: usize) -> Result<usize, EncodingError> {
        match self {
            Self::Brotli => brotli::workspace_bytes(input_bytes),
            Self::Zstd => native_zstd::workspace_bytes(input_bytes),
            Self::Gzip | Self::Deflate => deflate::workspace_bytes(),
        }
    }

    /// Encode under the original budget and caller checkpoint.
    ///
    /// `checkpoint` runs before input work, output copies, allocation initialization
    /// and growth; its original error is returned without conversion or retry.
    /// The work argument conservatively charges input/output/initialization bounds rather
    /// than claiming to measure every private instruction of a codec.
    pub fn encode<E>(
        self,
        input: &[u8],
        budget: &ByteBudget,
        mut checkpoint: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Encoded, CompressionFailure<E>> {
        checkpoint(0).map_err(CompressionFailure::Checkpoint)?;
        let bytes = self.workspace_bytes(input.len())?;
        let _workspace = budget
            .reserve(bytes)
            .ok_or(EncodingError::Quota("codec workspace"))?;
        let mut output = Encoded {
            data: Vec::new(),
            lease: ByteLease::new(budget.clone()),
        };
        match self {
            Self::Brotli => brotli::encode(input, &mut output, &mut checkpoint)?,
            Self::Zstd => native_zstd::encode(input, &mut output, bytes, &mut checkpoint)?,
            Self::Gzip | Self::Deflate => {
                deflate::encode(self, input, &mut output, &mut checkpoint)?;
            }
        }
        checkpoint(0).map_err(CompressionFailure::Checkpoint)?;
        Ok(output)
    }
}

impl Display for Compression {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        output.write_str(self.as_str())
    }
}

/// Encoding failure keeps a caller's original cancellation/deadline error intact.
#[derive(Debug, Error)]
pub enum CompressionFailure<E> {
    /// The original caller checkpoint rejected further work or publication.
    #[error("compression checkpoint rejected: {0}")]
    Checkpoint(#[source] E),
    /// A codec, allocation or admission error.
    #[error(transparent)]
    Encoding(#[from] EncodingError),
}

/// Bounded codec failures contain no copies of source content or credentials.
#[derive(Debug, Error)]
pub enum EncodingError {
    /// Original aggregate admission refused another live allocation.
    #[error("compression admission refused: {0}")]
    Quota(&'static str),
    /// Checked layout or length arithmetic exceeded the platform range.
    #[error("compression size overflow: {0}")]
    Overflow(&'static str),
    /// The standard allocator refused a fallible buffer allocation.
    #[error("compression allocation failed: {0}")]
    Allocation(#[from] TryReserveError),
    /// A pinned dependency failed one of its source-audited invariants.
    #[error("compression dependency invariant failed: {0}")]
    Invariant(&'static str),
    /// Miniz rejected the stream; the original status is retained.
    #[error("deflate encoder failed: {0:?}")]
    Deflate(MZError),
    /// Brotli rejected explicit encoding or finalization.
    #[error("brotli encoder rejected the operation")]
    Brotli,
    /// The original Zstandard native error code.
    #[error("zstd encoder failed with native status {0}")]
    Zstd(usize),
}

/// A complete output retains its full allocation until the last actual owner exits.
pub struct Encoded {
    /// Must be destroyed before the original charge.
    data: Vec<u8>,
    /// Includes unused capacity; an output slice does not release this charge.
    lease: ByteLease,
}

impl AsRef<[u8]> for Encoded {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl Encoded {
    /// Replace the buffer only after the complete old/new peak is admitted.
    fn reserve(&mut self, needed: usize) -> Result<(), EncodingError> {
        if needed <= self.data.capacity() {
            return Ok(());
        }
        let capacity = self
            .data
            .capacity()
            .checked_mul(2)
            .map(|n| n.max(needed).max(1024))
            .filter(|n| *n <= isize::MAX as usize)
            .ok_or(EncodingError::Overflow("output growth"))?;
        let mut replacement = Self {
            data: Vec::new(),
            lease: self
                .lease
                .budget()
                .reserve(capacity)
                .ok_or(EncodingError::Quota("old and new output backing"))?,
        };
        replacement.data.try_reserve_exact(capacity)?;
        if replacement.data.capacity() != capacity {
            return Err(EncodingError::Invariant("pinned Global Vec capacity"));
        }
        replacement.data.extend_from_slice(&self.data);
        // Assignment destroys the old allocation before releasing its lease.
        *self = replacement;
        Ok(())
    }

    /// Input, previous-backing copy and appended bytes are checked before work.
    fn append<E>(
        &mut self,
        bytes: &[u8],
        checkpoint: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<(), CompressionFailure<E>> {
        let needed = self
            .data
            .len()
            .checked_add(bytes.len())
            .ok_or(EncodingError::Overflow("output length"))?;
        let copied = if needed > self.data.capacity() {
            self.data.len()
        } else {
            0
        };
        checkpoint(
            bytes
                .len()
                .checked_add(copied)
                .ok_or(EncodingError::Overflow("output copy work"))?,
        )
        .map_err(CompressionFailure::Checkpoint)?;
        self.reserve(needed)?;
        self.data.extend_from_slice(bytes);
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/support/unit.rs"]
mod tests;
