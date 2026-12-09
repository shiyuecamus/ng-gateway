//! Complete owned binary allocations with no hidden prefix, owner or spare capacity.

use bytes::Bytes;
use std::{mem, ops::Deref};

/// Immutable binary material whose length describes its entire backing allocation.
/// Borrowed native views are copied while the caller's original working admission is held.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct BinaryValue(Bytes);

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
        Self::heap_bytes_for_len(self.len())
    }

    /// Construct an immutable binary value backed by a custom reference-counted owner.
    ///
    /// Any physical budget lease held inside `owner` stays charged until the very last
    /// clone of this `BinaryValue` (or `Bytes` derived from it) is dropped.
    pub fn from_owner<T>(owner: T) -> Self
    where
        T: AsRef<[u8]> + Send + 'static,
    {
        Self(Bytes::from_owner(owner))
    }

    /// Whether two immutable values retain the same complete allocation.
    pub fn shares_backing(&self, other: &Self) -> bool {
        self.as_ptr() == other.as_ptr() && self.len() == other.len()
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
        Self(shared)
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
        value.0
    }
}

impl From<&BinaryValue> for Bytes {
    fn from(value: &BinaryValue) -> Self {
        value.0.clone()
    }
}

impl From<BinaryValue> for Vec<u8> {
    fn from(value: BinaryValue) -> Self {
        value.0.into()
    }
}

impl AsRef<[u8]> for BinaryValue {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl Deref for BinaryValue {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.0.as_ref()
    }
}
