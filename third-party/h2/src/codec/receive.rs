//! Receiving storage binds real mutable backing to the caller's original runtime source.
use bytes::{Buf, Bytes, BytesMut};
use ng_gateway_runtime::{admission::ByteBudget, allocation::mutable::Mutable};
use std::{
    io,
    ops::{Deref, DerefMut},
};

/// The admitted path cannot fall back to ordinary storage after any refusal.
#[derive(Debug)]
pub struct ReceiveBuffer {
    /// Keep native growth and admission selection behind this carrier boundary.
    storage: Storage,
}

/// Ordinary standalone use and admitted storage cannot be exchanged after construction.
#[derive(Debug)]
enum Storage {
    Admitted(Mutable),
    External(BytesMut),
}

impl ReceiveBuffer {
    /// Create actual backing only after original-domain admission when a source is registered.
    pub fn with_capacity(original: Option<&ByteBudget>, capacity: usize) -> io::Result<Self> {
        let storage = match original {
            Some(original) => Storage::Admitted(Mutable::with_capacity(original, capacity)?),
            None => Storage::External(BytesMut::with_capacity(capacity)),
        };
        Ok(Self { storage })
    }

    /// Growth is fallible under a registered source and preserves all old aliases.
    pub fn reserve(&mut self, additional: usize) -> io::Result<()> {
        match &mut self.storage {
            Storage::Admitted(value) => value.reserve(additional),
            Storage::External(value) => {
                value.reserve(additional);
                Ok(())
            }
        }
    }

    /// Append only through the selected receiving allocation owner.
    pub fn extend_from_slice(&mut self, bytes: &[u8]) -> io::Result<()> {
        match &mut self.storage {
            Storage::Admitted(value) => value.extend(bytes),
            Storage::External(value) => {
                value.extend_from_slice(bytes);
                Ok(())
            }
        }
    }

    /// Resize initialized read storage after the same original admission.
    pub fn resize(&mut self, length: usize, byte: u8) -> io::Result<()> {
        match &mut self.storage {
            Storage::Admitted(value) => value.resize(length, byte),
            Storage::External(value) => {
                value.resize(length, byte);
                Ok(())
            }
        }
    }

    /// Truncation leaves full backing charged until its actual final alias.
    pub fn truncate(&mut self, length: usize) {
        match &mut self.storage {
            Storage::Admitted(value) => value.truncate(length),
            Storage::External(value) => value.truncate(length),
        }
    }

    /// Validated native slices share the original control instead of creating another receipt.
    pub fn split_to(&mut self, at: usize) -> io::Result<Self> {
        if at > self.len() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        match &mut self.storage {
            Storage::Admitted(value) => value.split_to(at).map(|value| Self {
                storage: Storage::Admitted(value),
            }),
            Storage::External(value) => Ok(Self {
                storage: Storage::External(value.split_to(at)),
            }),
        }
    }

    /// A suffix keeps complete shared backing credited to its original source.
    pub fn split_off(&mut self, at: usize) -> io::Result<Self> {
        if at > self.len() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        match &mut self.storage {
            Storage::Admitted(value) => value.split_off(at).map(|value| Self {
                storage: Storage::Admitted(value),
            }),
            Storage::External(value) => Ok(Self {
                storage: Storage::External(value.split_off(at)),
            }),
        }
    }

    /// Publish all initialized bytes as a same-backing view.
    pub fn split(&mut self) -> io::Result<Self> {
        self.split_to(self.len())
    }

    /// Append one decoded byte through a pre-admitted receive workspace.
    pub fn put_u8(&mut self, byte: u8) -> io::Result<()> {
        self.extend_from_slice(&[byte])
    }

    /// Frozen payloads retain the original control through every immutable alias.
    pub fn freeze(self) -> Bytes {
        match self.storage {
            Storage::Admitted(value) => value.freeze(),
            Storage::External(value) => value.freeze(),
        }
    }
}

impl Deref for ReceiveBuffer {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match &self.storage {
            Storage::Admitted(value) => value.as_slice(),
            Storage::External(value) => value.as_ref(),
        }
    }
}
impl DerefMut for ReceiveBuffer {
    fn deref_mut(&mut self) -> &mut [u8] {
        match &mut self.storage {
            Storage::Admitted(value) => value.as_mut_slice(),
            Storage::External(value) => value.as_mut(),
        }
    }
}
impl AsRef<[u8]> for ReceiveBuffer {
    fn as_ref(&self) -> &[u8] {
        self
    }
}
impl Buf for ReceiveBuffer {
    fn remaining(&self) -> usize {
        self.len()
    }
    fn chunk(&self) -> &[u8] {
        self
    }
    fn advance(&mut self, count: usize) {
        match &mut self.storage {
            Storage::Admitted(value) => bytes::Buf::advance(value, count),
            Storage::External(value) => value.advance(count),
        }
    }
}
