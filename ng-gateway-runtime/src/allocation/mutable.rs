//! Mutable receiving data retains its original budget through native bytes aliases.
use crate::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
};
use bytes::{Buf, Bytes, BytesMut};
use std::{
    io::{ErrorKind as StdErrorKind, Result as StdResult, Write},
    mem,
    ops::{Deref, DerefMut},
    sync::Arc,
};

/// Private native storage prevents infallible growth from bypassing original admission.
#[derive(Debug)]
pub struct Mutable {
    value: BytesMut,
    credit: Arc<ByteLease>,
    original: ByteBudget,
}

impl Mutable {
    /// Admit payload before allocation and keep its receipt with all mutable and frozen aliases.
    pub fn with_capacity(original: &ByteBudget, capacity: usize) -> StdResult<Self> {
        let credit = original
            .reserve(capacity)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut value = Vec::new();
        value
            .try_reserve_exact(capacity)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if value.capacity() != capacity {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        // A unique Vec-backed Bytes transfers its allocation through the public API.
        // Owner-backed Bytes must never enter this conversion because that would copy data.
        let value = if capacity == 0 {
            BytesMut::new()
        } else {
            Bytes::from(value)
                .try_into_mut()
                .map_err(|_| StdErrorKind::InvalidData)?
        };
        Ok(Self {
            value,
            credit: Arc::new(credit),
            original: original.clone(),
        })
    }

    /// Borrow initialized storage for a prepared native read without exposing infallible growth.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.value
    }

    /// Discard visible data while retaining its real allocation and original credit.
    pub fn clear(&mut self) {
        self.value.clear();
    }

    /// Shorten the view without returning credit for still-allocated storage.
    pub fn truncate(&mut self, length: usize) {
        self.value.truncate(length);
    }

    /// Initialize read capacity only after complete physical storage admission.
    pub fn resize(&mut self, length: usize, byte: u8) -> StdResult<()> {
        if length > self.value.len() {
            self.reserve(length - self.value.len())?;
        }
        self.value.resize(length, byte);
        Ok(())
    }

    /// Advance a validated receiving view without allocation or source replacement.
    pub fn advance(&mut self, count: usize) -> StdResult<()> {
        if count > self.value.len() {
            return Err(StdErrorKind::InvalidInput.into());
        }
        Buf::advance(&mut self.value, count);
        Ok(())
    }

    /// Split an initialized suffix while its native shared control retains the original receipt.
    pub fn split_off(&mut self, at: usize) -> StdResult<Self> {
        if at > self.value.len() {
            return Err(StdErrorKind::InvalidInput.into());
        }
        Ok(Self {
            value: self.value.split_off(at),
            credit: Arc::clone(&self.credit),
            original: self.original.clone(),
        })
    }

    /// Move all initialized bytes to a view of the same existing backing.
    pub fn split(&mut self) -> StdResult<Self> {
        self.split_to(self.value.len())
    }

    /// Borrow the exact original receiving domain without constructing a replacement.
    pub fn original(&self) -> &ByteBudget {
        &self.original
    }

    /// Current visible bytes; mutable native internals and infallible growth do not escape.
    pub fn as_slice(&self) -> &[u8] {
        &self.value
    }

    /// The currently available view capacity remains backed by the complete original receipt.
    pub fn capacity(&self) -> usize {
        self.value.capacity()
    }

    /// Reclaim only existing storage; otherwise admit complete new backing alongside old aliases.
    pub fn reserve(&mut self, additional: usize) -> StdResult<()> {
        let required = self
            .value
            .len()
            .checked_add(additional)
            .ok_or(StdErrorKind::OutOfMemory)?;
        if required <= self.value.capacity() || self.value.try_reclaim(additional) {
            return Ok(());
        }
        let capacity = required.max(
            self.value
                .capacity()
                .checked_mul(2)
                .ok_or(StdErrorKind::OutOfMemory)?,
        );
        let mut next = Self::with_capacity(&self.original, capacity)?;
        next.value.extend_from_slice(&self.value);
        drop(mem::replace(self, next));
        Ok(())
    }

    /// The physical append cannot grow after the preceding exact-capacity admission.
    pub fn extend(&mut self, bytes: &[u8]) -> StdResult<()> {
        self.reserve(bytes.len())?;
        self.value.extend_from_slice(bytes);
        Ok(())
    }

    /// A receiving copy has independent pre-admitted backing in this same original domain.
    pub fn try_clone(&self) -> StdResult<Self> {
        let mut next = Self::with_capacity(&self.original, self.value.len())?;
        next.value.extend_from_slice(&self.value);
        Ok(next)
    }

    /// Split data without copying payload; private native sharing controls are infrastructure.
    pub fn split_to(&mut self, length: usize) -> StdResult<Self> {
        if length > self.value.len() {
            return Err(StdErrorKind::InvalidInput.into());
        }
        Ok(Self {
            value: self.value.split_to(length),
            credit: Arc::clone(&self.credit),
            original: self.original.clone(),
        })
    }

    /// Original shared retirement follows every immutable clone/slice through its final free.
    pub fn freeze(self) -> Bytes {
        Bytes::from_owner(BackingOwner::new(self.value.freeze(), self.credit))
    }
}

impl AsRef<[u8]> for Mutable {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}
impl Deref for Mutable {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}
impl DerefMut for Mutable {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.as_mut_slice()
    }
}

impl Buf for Mutable {
    fn remaining(&self) -> usize {
        self.value.len()
    }
    fn chunk(&self) -> &[u8] {
        &self.value
    }
    fn advance(&mut self, count: usize) {
        Buf::advance(&mut self.value, count);
    }
}

impl Write for Mutable {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.extend(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}
