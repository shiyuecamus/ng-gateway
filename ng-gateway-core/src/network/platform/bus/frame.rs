//! Gate the fixed header before the public zbus receiver allocates a complete frame.
#![forbid(unsafe_code)]

use async_trait::async_trait;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    os::fd::OwnedFd,
};
use zbus::{
    connection::socket::ReadHalf,
    message::{EndianSig, PrimaryHeader},
    wire::{
        serialized::{Context, Data},
        Endian,
    },
};

/// One complete receive retains the original codec and checks its allocation boundary.
#[derive(Debug)]
pub(super) struct Frame<R> {
    pub(super) inner: R,
    maximum: usize,
    maximum_fds: usize,
    header: [u8; 16],
    prefix: usize,
    received_fds: usize,
}

impl<R> Frame<R> {
    /// Construct without receiving or allocating a peer-declared extent.
    pub(super) fn new(inner: R, maximum: usize, maximum_fds: usize) -> Self {
        Self {
            inner,
            maximum,
            maximum_fds,
            header: [0; 16],
            prefix: 0,
            received_fds: 0,
        }
    }

    /// Include bytes/FDs already received by authentication before the default receiver runs.
    pub(super) fn begin(&mut self, buffered: &[u8], fds: usize) -> StdResult<()> {
        self.prefix = buffered.len().min(self.header.len());
        self.header[..self.prefix].copy_from_slice(&buffered[..self.prefix]);
        self.received_fds = fds;
        if fds > self.maximum_fds {
            return Err(StdErrorKind::InvalidData.into());
        }
        if self.prefix == self.header.len() {
            self.check_header()?;
        }
        Ok(())
    }

    /// Decode only the fixed header through the selected public codec, with checked sizing.
    fn check_header(&self) -> StdResult<()> {
        let endian = Endian::from(EndianSig::try_from(self.header[0]).map_err(IoError::other)?);
        let data = Data::new(&self.header, Context::new(endian, 0));
        let (header, consumed) = data
            .deserialize::<PrimaryHeader>()
            .map_err(IoError::other)?;
        let (fields, _) = data
            .slice(consumed..)
            .deserialize::<u32>()
            .map_err(IoError::other)?;
        let length = 16usize
            .checked_add(fields as usize)
            .and_then(|size| size.checked_add((8 - size % 8) % 8))
            .and_then(|size| size.checked_add(header.body_len() as usize))
            .ok_or(StdErrorKind::InvalidData)?;
        if length > self.maximum {
            return Err(IoError::new(
                StdErrorKind::InvalidData,
                "native bus complete frame exceeds admitted limit",
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl<R: ReadHalf> ReadHalf for Frame<R> {
    /// Return the final fixed-header byte only after its complete declared extent is admitted.
    async fn recvmsg(&mut self, buffer: &mut [u8]) -> StdResult<(usize, Vec<OwnedFd>)> {
        let (read, fds) = self.inner.recvmsg(buffer).await?;
        self.received_fds = self
            .received_fds
            .checked_add(fds.len())
            .ok_or(StdErrorKind::InvalidData)?;
        if self.received_fds > self.maximum_fds {
            return Err(StdErrorKind::InvalidData.into());
        }
        if self.prefix < self.header.len() {
            let copy = read.min(self.header.len() - self.prefix);
            self.header[self.prefix..self.prefix + copy].copy_from_slice(&buffer[..copy]);
            self.prefix += copy;
            if self.prefix == self.header.len() {
                self.check_header()?;
            }
        }
        Ok((read, fds))
    }

    fn can_pass_unix_fd(&self) -> bool {
        self.inner.can_pass_unix_fd()
    }
}
