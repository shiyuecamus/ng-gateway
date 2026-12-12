//! Original-domain capacity for the actual encoded source and its native message consumers.
use bytes::Bytes;
use ng_gateway_northward_codec::payload::PayloadBuffer;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
};
use ng_gateway_sdk::error::{NorthwardError, NorthwardResult};
use std::io::{ErrorKind as StdErrorKind, Result as StdResult, Write};

/// A capacity reservation covers the bounded encoded source during write, then shrinks to
/// actual retained backing capacity before handoff so queued messages never pin `2 * limit` bytes.
pub(crate) struct EncodedPayload {
    /// Bounded actual receiver used by the canonical SDK writer.
    data: PayloadBuffer,
    /// Same original init domain, never a numerically equivalent fresh root.
    capacity: ByteLease,
}

impl EncodedPayload {
    /// Admit the conservative doubling peak before any receiver allocation.
    pub(crate) fn new(original: &ByteBudget, limit: usize) -> NorthwardResult<Self> {
        let capacity_bytes = limit
            .checked_mul(2)
            .ok_or(NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
            })?;
        let capacity = original
            .reserve(capacity_bytes)
            .ok_or(NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
            })?;
        Ok(Self {
            data: PayloadBuffer::new(limit),
            capacity,
        })
    }
}

impl Write for EncodedPayload {
    /// Canonical hard ceiling and fallible growth stay inside this original capacity owner.
    fn write(&mut self, value: &[u8]) -> StdResult<usize> {
        self.data.write(value)
    }

    fn flush(&mut self) -> StdResult<()> {
        self.data.flush()
    }
}

impl From<EncodedPayload> for (Vec<u8>, Bytes) {
    /// Shrink vector backing and lease to actual retained capacity before handing off ownership.
    fn from(encoded: EncodedPayload) -> Self {
        let EncodedPayload { data, mut capacity } = encoded;
        let payload = data.into_exact_vec();
        let actual_backing = payload.capacity();
        // Return unused conservative peak headroom immediately; keep exact physical capacity billed.
        let _ = capacity.shrink_to(actual_backing);
        // A nonempty opaque view retains ownership even when application JSON is empty.
        (
            payload,
            Bytes::from_owner(BackingOwner::new([0u8], capacity)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        error::Error,
        io::{ErrorKind as StdErrorKind, Write},
    };

    /// Peak doubling budget is reserved during write, then shrunk to exact physical backing capacity
    /// on handoff and released only when the final opaque owner drops (P06.14).
    #[test]
    fn encoded_capacity_shrinks_to_actual_backing_and_retires_with_last_owner(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(4096)?;
        let root = original.used_bytes();
        let other = ByteBudget::try_new(4096)?;
        let other_root = other.used_bytes();
        let mut output = EncodedPayload::new(&original, 512)?;
        output.write_all(b"encoded-state")?;
        // Conservative peak reservation is active during encoding.
        assert_eq!(original.used_bytes(), root + 1024);
        assert_eq!(other.used_bytes(), other_root);
        let (payload, owner): (Vec<u8>, Bytes) = output.into();
        assert_eq!(payload, b"encoded-state");
        let actual_backing = payload.capacity();
        assert!(actual_backing >= payload.len() && actual_backing < 512);
        // Lease immediately shrunk from 1024 B to actual physical Vec capacity!
        assert_eq!(original.used_bytes(), root + actual_backing);
        assert!(!owner.is_empty());
        let last = owner.clone();
        drop(payload);
        drop(owner);
        assert_eq!(original.used_bytes(), root + actual_backing);
        drop(last);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    /// Capacity refusal happens before receiver growth; a rejected writer retires with its credit.
    #[test]
    fn original_capacity_refuses_recovers_and_size_error_keeps_backing_owned(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(4096)?;
        let root = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - root)
            .ok_or("pressure")?;
        assert!(matches!(
            EncodedPayload::new(&original, 512),
            Err(NorthwardError::MemoryAdmission { .. })
        ));
        drop(pressure);
        let mut output = EncodedPayload::new(&original, 4)?;
        assert_eq!(
            output
                .write_all(b"too-large")
                .err()
                .map(|error| error.kind()),
            Some(StdErrorKind::FileTooLarge)
        );
        assert_eq!(original.used_bytes(), root + 8);
        drop(output);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }
}
