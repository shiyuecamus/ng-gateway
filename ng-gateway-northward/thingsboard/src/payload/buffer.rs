//! Protocol-bounded ThingsBoard JSON storage in the original host byte domain.

use bytes::Bytes;
use ng_gateway_runtime::{admission::ByteBudget, allocation::mutable::Mutable};
use ng_gateway_sdk::error::{NorthwardError, NorthwardResult};
use std::{
    io::{self, Write as _},
    ops::Deref,
};

/// Mutable JSON backing admitted before allocation and retained through native Bytes aliases.
pub(super) struct Buffer {
    /// Canonical admitted data storage; no unguarded growth escapes this owner.
    storage: Mutable,
    /// Exact protocol ceiling; canonical Mutable admits geometric old-plus-new backing.
    limit: usize,
}

impl Buffer {
    /// Admit initial storage and every replacement in the caller's actual original domain.
    pub(super) fn new(original: &ByteBudget, limit: usize) -> NorthwardResult<Self> {
        Ok(Self {
            storage: Mutable::with_capacity(original, limit.min(64)).map_err(serialization_io)?,
            limit,
        })
    }

    /// Borrow the original domain for a simultaneous replacement while the old backing survives.
    pub(super) fn original(&self) -> &ByteBudget {
        self.storage.original()
    }

    /// Reset initialized bytes while retaining the physical capacity and its original credit.
    pub(super) fn clear(&mut self) {
        self.storage.clear();
    }

    /// Admit the complete final frame before mutating any initialized bytes.
    pub(super) fn reserve_to(&mut self, length: usize) -> NorthwardResult<()> {
        if length > self.limit {
            return Err(serialization_io(io::Error::new(
                io::ErrorKind::InvalidData,
                "ThingsBoard JSON exceeds configured payload ceiling",
            )));
        }
        self.storage
            .reserve(length.saturating_sub(self.storage.len()))
            .map_err(serialization_io)
    }

    /// Append only after the complete write fits the configured protocol ceiling.
    pub(super) fn extend_from_slice(&mut self, value: &[u8]) -> NorthwardResult<()> {
        self.write(value).map(|_| ()).map_err(serialization_io)
    }

    /// Append a framing byte without exposing an infallible Vec growth path.
    pub(super) fn push(&mut self, value: u8) -> NorthwardResult<()> {
        self.extend_from_slice(&[value])
    }

    /// Transfer both backing and original credit to every native clone or slice.
    pub(super) fn freeze(self) -> Bytes {
        self.storage.freeze()
    }
}

impl Deref for Buffer {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.storage.as_slice()
    }
}

impl io::Write for Buffer {
    fn write(&mut self, value: &[u8]) -> io::Result<usize> {
        if self
            .storage
            .len()
            .checked_add(value.len())
            .is_none_or(|length| length > self.limit)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ThingsBoard JSON exceeds configured payload ceiling",
            ));
        }
        self.storage.extend(value)?;
        Ok(value.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Preserve typed allocation refusal separately from a protocol serialization failure.
pub(super) fn serialization_io(error: io::Error) -> NorthwardError {
    if error.kind() == io::ErrorKind::OutOfMemory {
        NorthwardError::MemoryAdmission { kind: error.kind() }
    } else {
        NorthwardError::SerializationError {
            reason: error.to_string(),
        }
    }
}

/// Retain the original serde error unless an admitted writer explicitly refused memory.
pub(super) fn serialization(error: serde_json::Error) -> NorthwardError {
    if error.io_error_kind() == Some(io::ErrorKind::OutOfMemory) {
        NorthwardError::MemoryAdmission {
            kind: io::ErrorKind::OutOfMemory,
        }
    } else {
        NorthwardError::SerializationError {
            reason: error.to_string(),
        }
    }
}
