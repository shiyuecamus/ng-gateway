//! Original-domain capacity for the actual encoded source and its native message consumers.
use bytes::Bytes;
use ng_gateway_northward_codec::payload::PayloadBuffer;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
};
use ng_gateway_sdk::error::{NorthwardError, NorthwardResult};
use std::io::{ErrorKind as StdErrorKind, Result as StdResult, Write};

/// A capacity reservation covers the bounded encoded source; data retires before its credit.
/// Native additional copies, wire backing and intermediate transformation peaks have separate gates.
pub(crate) struct EncodedPayload {
    /// Bounded actual receiver used by the canonical SDK writer.
    data: PayloadBuffer,
    /// Same original init domain, never a numerically equivalent fresh root.
    capacity: ByteLease,
}
impl EncodedPayload {
    /// Admit the complete configured encoded-source capacity before any receiver allocation.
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
    /// Transfer actual backing and retain the same capacity through native clone/queue/pending views.
    fn from(encoded: EncodedPayload) -> Self {
        let EncodedPayload { data, capacity } = encoded;
        // A nonempty opaque view retains ownership even when application JSON is empty.
        // Native Bytes control is infrastructure, not an application payload byte claim.
        (
            data.into(),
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
    /// Source old+new growth capacity is original-domain and survives every retained native alias.
    #[test]
    fn encoded_capacity_stays_in_original_domain_until_last_opaque_owner(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(4096)?;
        let root = original.used_bytes();
        let other = ByteBudget::try_new(4096)?;
        let other_root = other.used_bytes();
        let mut output = EncodedPayload::new(&original, 512)?;
        output.write_all(b"encoded-state")?;
        assert_eq!(original.used_bytes(), root + 1024);
        assert_eq!(other.used_bytes(), other_root);
        let (payload, owner): (Vec<u8>, Bytes) = output.into();
        assert_eq!(payload, b"encoded-state");
        assert!(!owner.is_empty());
        let last = owner.clone();
        drop(payload);
        drop(owner);
        assert_eq!(original.used_bytes(), root + 1024);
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
            Some(StdErrorKind::InvalidData)
        );
        assert_eq!(original.used_bytes(), root + 8);
        drop(output);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }
}
