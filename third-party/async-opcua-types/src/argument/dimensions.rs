//! Temporary dimensions own their original-domain backing through validation and transfer.

use crate::{admission::Decoded, Context, EncodingResult, Error, StatusCode};
use ng_gateway_runtime::admission::ByteLease;
use std::alloc::Layout;

/// Buffer fields retire before their exact allocation credit on every error path.
pub(super) struct DimensionBuffer {
    values: Vec<u32>,
    lease: ByteLease,
}

impl DimensionBuffer {
    /// Bind to the caller's message domain; a decoder cannot invent an unowned fallback.
    pub(super) fn new(ctx: &Context<'_>) -> EncodingResult<Self> {
        let original = ctx.options().allocation.ok_or_else(|| {
            Error::new(
                StatusCode::BadInvalidArgument,
                "Nonempty Argument dimensions require their original DecodeScope",
            )
        })?;
        Ok(Self {
            values: Vec::new(),
            lease: original.allocation_lease()?,
        })
    }

    /// Borrow the retained logical count without exposing its storage or lease.
    pub(super) fn len(&self) -> usize {
        self.values.len()
    }

    /// Admit complete old+new backing before allocating a replacement, then retire in owner order.
    pub(super) fn reserve_exact(&mut self, capacity: usize) -> EncodingResult<()> {
        if capacity <= self.values.capacity() {
            return Ok(());
        }
        let layout = Layout::array::<u32>(capacity).map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Dimension backing layout overflow",
            )
        })?;
        let mut replacement_lease = ByteLease::new(self.lease.budget().clone());
        if !replacement_lease.grow(layout.size()) {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Dimension backing growth exceeds its original byte budget",
            ));
        }
        let mut replacement = Vec::new();
        replacement.try_reserve_exact(capacity).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Cannot allocate admitted dimensions",
            )
        })?;
        // The pinned default-allocator RawVec stores the requested non-ZST capacity exactly.
        if replacement.capacity() != capacity {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Dimension allocator layout differs from the qualified toolchain",
            ));
        }
        replacement.extend_from_slice(&self.values);
        let old = std::mem::replace(&mut self.values, replacement);
        drop(old);
        drop(std::mem::replace(&mut self.lease, replacement_lease));
        Ok(())
    }

    /// Refuse count or growth peak before invoking the next untrusted element decoder.
    pub(super) fn decode_push(
        &mut self,
        limit: usize,
        decode: impl FnOnce() -> EncodingResult<u32>,
    ) -> EncodingResult<()> {
        if self.values.len() >= limit {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Argument dimension array exceeds its original count limit",
            ));
        }
        if self.values.len() == self.values.capacity() {
            let capacity = self
                .values
                .capacity()
                .max(2)
                .checked_mul(2)
                .ok_or_else(|| {
                    Error::new(
                        StatusCode::BadEncodingLimitsExceeded,
                        "Dimension capacity overflow",
                    )
                })?
                .min(limit);
            self.reserve_exact(capacity)?;
        }
        self.values.push(decode()?);
        Ok(())
    }

    /// A validated payload keeps its same-domain charge when entering the final message.
    pub(super) fn finish(self, ctx: &Context<'_>) -> EncodingResult<Vec<u32>> {
        let original = ctx.options().allocation.ok_or_else(|| {
            Error::new(
                StatusCode::BadInvalidArgument,
                "Missing original dimension owner",
            )
        })?;
        original.adopt(Decoded::try_from((self.values, self.lease))?)
    }
}
