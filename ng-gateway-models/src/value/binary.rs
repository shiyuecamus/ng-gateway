//! Complete owned binary allocations with no hidden prefix, owner or spare capacity.

use bytes::Bytes;
use hex::FromHexError;
use std::{
    collections::TryReserveError,
    hash::{Hash, Hasher},
    mem,
    ops::Deref,
    str::FromStr,
};

/// Immutable binary material whose length describes its entire backing allocation.
/// Borrowed native views are copied while the caller's original working admission is held.
#[derive(Clone, Debug, Default)]
pub struct BinaryValue {
    bytes: Bytes,
    retention_bytes: usize,
}

impl FromStr for BinaryValue {
    type Err = FromHexError;

    /// First-party binary fields use exactly two lowercase hex digits per octet.
    /// An explicit external codec must decode its own transport encoding first.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if !text.len().is_multiple_of(2) {
            return Err(FromHexError::OddLength);
        }
        if let Some((index, c)) = text
            .char_indices()
            .find(|(_, c)| !matches!(c, '0'..='9' | 'a'..='f'))
        {
            return Err(FromHexError::InvalidHexCharacter { c, index });
        }
        hex::decode(text).map(Self::from)
    }
}

impl PartialEq for BinaryValue {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}

impl Eq for BinaryValue {}

impl Hash for BinaryValue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.bytes.hash(state);
    }
}

impl BinaryValue {
    /// Bound complete payload and the constructor's fixed shared control block.
    /// The pinned bytes1.12.1 promotion stores pointer, capacity and refcount.
    pub fn heap_bytes_for_len(length: usize) -> Option<usize> {
        if length == 0 {
            Some(0)
        } else {
            length.checked_add(3 * mem::size_of::<usize>())
        }
    }

    /// Credit retained by the complete allocation and its pre-admitted clone metadata.
    pub fn retained_heap_bytes(&self) -> Option<usize> {
        Self::heap_bytes_for_len(self.len())?.checked_add(self.retention_bytes)
    }

    /// Physical bytes of an exact boxed payload and its reference-counted retention record.
    pub fn retained_layout<L>(length: usize) -> Option<usize> {
        // bytes::Bytes stores an AtomicUsize next to the owner supplied to from_owner.
        Self::heap_bytes_for_len(length)?.checked_add(mem::size_of::<(usize, RetainedBinary<L>)>())
    }

    /// Bind an independent lease to an exact payload. Plain owned material transfers
    /// without copying. A previously leased payload is detached to avoid retaining
    /// an unrelated credit domain or building an unbounded chain of lease owners.
    pub fn try_with_retention<L: Send + 'static>(&self, lease: L) -> Result<Self, TryReserveError> {
        let bytes = if self.retention_bytes == 0 {
            self.bytes.clone()
        } else {
            let mut exact = Vec::new();
            exact.try_reserve_exact(self.len())?;
            exact.extend_from_slice(self);
            Self::from(exact).bytes
        };
        Ok(Self {
            bytes: Bytes::from_owner(RetainedBinary {
                bytes,
                _lease: lease,
            }),
            retention_bytes: mem::size_of::<(usize, RetainedBinary<L>)>(),
        })
    }

    /// Whether two immutable values retain the same complete allocation.
    pub fn shares_backing(&self, other: &Self) -> bool {
        self.as_ptr() == other.as_ptr() && self.len() == other.len()
    }
}

struct RetainedBinary<L> {
    bytes: Bytes,
    _lease: L,
}

impl<L> AsRef<[u8]> for RetainedBinary<L> {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl From<Vec<u8>> for BinaryValue {
    /// Transfer exact capacity without copying; admit shrink's old/new peak for spare capacity.
    fn from(value: Vec<u8>) -> Self {
        Self::from(value.into_boxed_slice())
    }
}

impl From<Box<[u8]>> for BinaryValue {
    fn from(value: Box<[u8]>) -> Self {
        let original = Bytes::from(value);
        // Complete first-clone promotion before any reference can leave admission.
        let shared = original.clone();
        drop(original);
        Self {
            retention_bytes: 0,
            bytes: shared,
        }
    }
}

impl From<&[u8]> for BinaryValue {
    fn from(value: &[u8]) -> Self {
        Self::from(Box::<[u8]>::from(value))
    }
}

impl<const N: usize> From<&[u8; N]> for BinaryValue {
    fn from(value: &[u8; N]) -> Self {
        Self::from(Box::<[u8]>::from(value.as_slice()))
    }
}

impl From<BinaryValue> for Bytes {
    fn from(value: BinaryValue) -> Self {
        value.bytes
    }
}

impl From<&BinaryValue> for Bytes {
    fn from(value: &BinaryValue) -> Self {
        value.bytes.clone()
    }
}

impl From<BinaryValue> for Vec<u8> {
    fn from(value: BinaryValue) -> Self {
        value.bytes.into()
    }
}

impl AsRef<[u8]> for BinaryValue {
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_ref()
    }
}

impl Deref for BinaryValue {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.bytes.as_ref()
    }
}
