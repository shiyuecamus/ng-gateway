//! Admitted variable fragment slots retain their actual wire owners until message retirement.

use super::{message_chunk::MessageChunk, received_chunk::ReceivedChunk};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use opcua_types::{Error, StatusCode};
use std::alloc::Layout;

/// A fragmented message owns both every frame charge and its vector allocation.
pub struct ReceivedChunks {
    /// Drop incoming frames before their containing vector's charge.
    chunks: Vec<ReceivedChunk>,
    /// Preserve the original domain for future slot growth.
    budget: ByteBudget,
    /// Last field: slot backing is destroyed before returning credit.
    lease: ByteLease,
}
impl ReceivedChunks {
    /// Bind a fragment owner without allocating unused slots.
    pub fn new(budget: &ByteBudget) -> Self {
        Self {
            chunks: Vec::new(),
            budget: budget.clone(),
            lease: ByteLease::new(budget.clone()),
        }
    }
    /// Retain an authenticated frame only after checked vector-growth admission.
    pub fn push(&mut self, chunk: ReceivedChunk) -> Result<(), Error> {
        if !chunk.lease.is_admitted_by(&self.budget) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "fragment belongs to another receive domain",
            ));
        }
        if self.chunks.len() == self.chunks.capacity() {
            let capacity = self
                .chunks
                .capacity()
                .max(1)
                .checked_mul(2)
                .ok_or_else(|| {
                    Error::new(
                        StatusCode::BadEncodingLimitsExceeded,
                        "fragment slot count overflow",
                    )
                })?;
            let bytes = Layout::array::<ReceivedChunk>(capacity)
                .map_err(|_| {
                    Error::new(
                        StatusCode::BadEncodingLimitsExceeded,
                        "fragment slot layout overflow",
                    )
                })?
                .size();
            let old = self.lease.bytes();
            if !self.lease.grow(bytes) {
                return Err(Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "aggregate fragment slot bytes exhausted",
                ));
            }
            if self
                .chunks
                .try_reserve_exact(capacity - self.chunks.len())
                .is_err()
            {
                let _ = self.lease.shrink_to(old);
                return Err(Error::new(
                    StatusCode::BadOutOfMemory,
                    "fragment vector allocation failed",
                ));
            }
            if self.chunks.capacity() != capacity || !self.lease.shrink_to(bytes) {
                return Err(Error::new(
                    StatusCode::BadInternalError,
                    "fragment capacity exceeds its original plan",
                ));
            }
        }
        self.chunks.push(chunk);
        Ok(())
    }
    /// Number of retained ordinary chunks, including the final frame.
    pub fn len(&self) -> usize {
        self.chunks.len()
    }
    /// Whether this owner retains no frame payloads.
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }
    /// Borrow protocol bytes without detaching their incoming quota owners.
    pub fn iter(&self) -> impl Clone + ExactSizeIterator<Item = &MessageChunk> {
        self.chunks.iter().map(AsRef::as_ref)
    }
}
