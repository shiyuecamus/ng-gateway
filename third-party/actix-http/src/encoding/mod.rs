//! Content-Encoding support.

use bytes::Bytes;
use ng_gateway_runtime::admission::{output::Output, ByteLease};
use std::{io, mem};

// Payload-capacity bounds for pinned flate2 1.1.10, not codec scratch accounting.
// Its zio Vec has fixed capacity and compress_vec/decompress_vec never grow it.
#[cfg(feature = "compress-gzip")]
const FLATE_BUFFER_BYTES: usize = 32 * 1024;
#[cfg(feature = "compress-gzip")]
const GZIP_ENCODER_DATA_BYTES: usize = FLATE_BUFFER_BYTES + 10;
// Rust 1.99.1 Vec<u8> doubles capacity. The parser visits three <=65535-byte
// fields sequentially, so only one can retain an old 32768-byte allocation
// while growing to 65536. Include the fixed eight-byte trailer separately.
#[cfg(feature = "compress-gzip")]
const GZIP_DECODER_DATA_BYTES: usize = FLATE_BUFFER_BYTES + 3 * 65536 + 32768 + 8;

mod decoder;
mod encoder;
#[cfg(test)]
mod owner_tests;

pub use self::{decoder::Decoder, encoder::Encoder};

/// Actual compression backing retires before its original allocation receipts.
struct Backing {
    bytes: Vec<u8>,
    credit: Option<ByteLease>,
    owner: Option<Output>,
}
impl AsRef<[u8]> for Backing {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

struct Writer {
    backing: Backing,
    /// Decoded input has a cumulative resource limit across yielded chunks.
    limit: Option<usize>,
    /// Taking a backing chunk never resets the original decoded byte count.
    written: usize,
}
impl Writer {
    fn new(owner: Option<Output>, limit: Option<usize>) -> io::Result<Self> {
        let mut writer = Self {
            backing: Backing {
                bytes: Vec::new(),
                owner,
                credit: None,
            },
            limit,
            written: 0,
        };
        writer.reserve(limit.map_or(8192, |limit| limit.min(8192)))?;
        Ok(writer)
    }

    fn check(&self) -> io::Result<()> {
        if let Some(owner) = &self.backing.owner {
            owner.check_output()?;
        }
        Ok(())
    }

    /// Keep old and new allocations charged until the previous backing physically retires.
    fn reserve(&mut self, additional: usize) -> io::Result<()> {
        self.check()?;
        let needed = self
            .backing
            .bytes
            .len()
            .checked_add(additional)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        if needed <= self.backing.bytes.capacity() {
            return Ok(());
        }
        let capacity = needed.max(
            self.backing
                .bytes
                .capacity()
                .checked_mul(2)
                .ok_or(io::ErrorKind::OutOfMemory)?,
        );
        let credit = self
            .backing
            .owner
            .as_ref()
            .map(|owner| {
                owner
                    .allocation_budget()
                    .reserve(capacity)
                    .ok_or(io::ErrorKind::OutOfMemory)
            })
            .transpose()?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(capacity)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        if bytes.capacity() != capacity {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        bytes.extend_from_slice(&self.backing.bytes);
        let old = mem::replace(&mut self.backing.bytes, bytes);
        drop(old);
        self.backing.credit = credit;
        Ok(())
    }

    /// Transfer actual backing and publication through every returned Bytes alias.
    fn take(&mut self) -> io::Result<Bytes> {
        self.check()?;
        if self.backing.bytes.is_empty() {
            return Ok(Bytes::new());
        }
        let backing = Backing {
            bytes: mem::take(&mut self.backing.bytes),
            owner: self.backing.owner.clone(),
            credit: self.backing.credit.take(),
        };
        Ok(Bytes::from_owner(backing))
    }

    fn finish(mut self) -> io::Result<Bytes> {
        self.take()
    }
}
impl io::Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self
            .written
            .checked_add(bytes.len())
            .filter(|written| self.limit.is_none_or(|limit| *written <= limit))
            .ok_or(io::ErrorKind::FileTooLarge)?;
        self.reserve(bytes.len())?;
        self.backing.bytes.extend_from_slice(bytes);
        self.written = written;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.check()
    }
}
