//! Actual HTTP1 write backing and its original allocation receipt.

use crate::Response;
use bytes::BytesMut;
use ng_gateway_runtime::admission::{output::OutputOwner, ByteLease};
use std::{io, mem};

const WRITE_BUFFER_RETENTION_LIMIT: usize = 128 * 1024;

/// Backing is destroyed before its receipt, including cancellation during a partial write.
pub(super) struct OutputBuffer {
    pub(super) bytes: BytesMut,
    credit: Option<ByteLease>,
    reset_unmanaged: bool,
}
impl OutputBuffer {
    /// Existing unmanaged connection storage retains its ordinary allocation policy.
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            bytes: BytesMut::with_capacity(capacity),
            credit: None,
            reset_unmanaged: false,
        }
    }

    /// Admit old/new coexistence before allocating or copying a larger native backing.
    pub(super) fn reserve(
        &mut self,
        owner: Option<&dyn OutputOwner>,
        additional: usize,
    ) -> io::Result<()> {
        let Some(owner) = owner else {
            return Ok(());
        };
        owner.check_output()?;
        if self.credit.is_none() && self.bytes.is_empty() {
            drop(mem::take(&mut self.bytes));
        }
        let needed = self
            .bytes
            .len()
            .checked_add(additional)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        if self.credit.is_some() && needed <= self.bytes.capacity() {
            return Ok(());
        }
        let capacity = needed.max(
            self.bytes
                .capacity()
                .checked_mul(2)
                .ok_or(io::ErrorKind::OutOfMemory)?,
        );
        let credit = owner
            .allocation_budget()
            .reserve(capacity)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let mut bytes = BytesMut::with_capacity(capacity);
        bytes.extend_from_slice(&self.bytes);
        let previous = mem::replace(&mut self.bytes, bytes);
        drop(previous);
        self.credit = Some(credit);
        Ok(())
    }

    /// Remember oversized unmanaged backing before a partial advance hides its capacity.
    pub(super) fn observe_unmanaged_capacity(&mut self, watermark: usize) {
        let retention_limit = watermark.max(WRITE_BUFFER_RETENTION_LIMIT);
        self.reset_unmanaged |= self.credit.is_none() && self.bytes.capacity() > retention_limit;
    }

    /// Retire unmanaged storage once I/O has accepted every byte.
    pub(super) fn clear_written(&mut self, initial_capacity: usize) {
        let reset = mem::take(&mut self.reset_unmanaged);
        if reset && self.credit.is_none() {
            self.bytes = BytesMut::with_capacity(initial_capacity);
        } else {
            self.bytes.clear();
        }
    }

    /// Managed storage retires after the real underlying flush, then its credit can return.
    pub(super) fn flushed(&mut self) {
        if self.credit.is_some() {
            drop(mem::take(&mut self.bytes));
            self.credit.take();
        } else {
            self.bytes.clear();
        }
    }

    /// Bound all explicit headers and the native status/date/framing fields before encoding.
    pub(super) fn head_bound(response: &Response<()>) -> io::Result<usize> {
        response.headers().iter().try_fold(
            512usize
                .checked_add(response.head().reason.map_or(0, str::len))
                .ok_or(io::ErrorKind::OutOfMemory)?,
            |size, (name, value)| {
                size.checked_add(name.as_str().len())
                    .and_then(|size| size.checked_add(value.len()))
                    .and_then(|size| size.checked_add(4))
                    .ok_or(io::ErrorKind::OutOfMemory.into())
            },
        )
    }
}
