//! Safe ancillary I/O and real socket-half retirement for the shared native bus.
#![forbid(unsafe_code)]

use super::frame::Frame;
use async_trait::async_trait;
use ng_gateway_models::settings::NetworkBusSettings;
use ng_gateway_runtime::{admission::ByteLease, allocation::Shared};
use rustix::net::{
    recvmsg, sendmsg, shutdown, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, Shutdown,
};
use std::{
    io::{self, IoSlice, IoSliceMut},
    mem::MaybeUninit,
    os::fd::{BorrowedFd, OwnedFd},
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Mutex,
    },
    time::Instant,
};
use tokio::{io::Interest, net::UnixStream, sync::Notify};
use zbus::{
    connection::socket::{ReadHalf, Socket, Split, WriteHalf},
    Message,
};

/// Actual socket storage retains its capacity reservation through every native reader/writer.
#[derive(Debug)]
pub(super) struct Io {
    pub(super) stream: UnixStream,
    pub(super) _capacity: ByteLease,
}

impl Io {
    /// Conservative kernel-delivery FD capacity includes native ancillary header/alignment room.
    pub(super) fn descriptor_capacity(accepted: usize) -> usize {
        rustix::cmsg_space!(ScmRights(accepted)) / std::mem::size_of::<BorrowedFd<'_>>()
    }
}

/// A retirement witness follows actual half destruction, not a logical connection-closed flag.
#[derive(Debug)]
pub(super) struct Life {
    pub(super) born: AtomicBool,
    retired: AtomicU8,
    changed: Notify,
}

impl Life {
    /// Allocate only in the original admitted connection domain.
    pub(super) fn new() -> Self {
        Self {
            born: AtomicBool::new(false),
            retired: AtomicU8::new(0),
            changed: Notify::new(),
        }
    }

    /// Publish only after the corresponding half released its socket owner.
    fn retire(&self, bit: u8) {
        self.retired.fetch_or(bit, Ordering::AcqRel);
        self.changed.notify_waiters();
    }

    /// One absolute deadline survives cancellation and repeated retirement waits.
    pub(super) async fn wait(&self, deadline: Instant) -> io::Result<()> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.born.load(Ordering::Acquire) || self.retired.load(Ordering::Acquire) == 3 {
                return Ok(());
            }
            tokio::time::timeout_at(deadline.into(), changed)
                .await
                .map_err(|_| io::ErrorKind::TimedOut)?;
        }
    }
}

/// The synchronous close authority can interrupt an I/O future holding zbus's write lock.
#[derive(Debug)]
pub(super) struct Control {
    pub(super) io: Mutex<Option<Shared<Io>>>,
    pub(super) life: Shared<Life>,
}

impl Control {
    /// Shutdown both directions and release the control's own descriptor reference.
    pub(super) fn close(&self) -> io::Result<()> {
        let io = self.io.lock().map_err(|_| io::ErrorKind::Other)?.take();
        match io {
            Some(io) => match shutdown(&io.stream, Shutdown::Both) {
                Ok(()) => Ok(()),
                Err(rustix::io::Errno::NOTCONN) => Ok(()),
                Err(error) => Err(error.into()),
            },
            None => Ok(()),
        }
    }
}

/// Public zbus transport keeps authentication and normal messages on one bounded receiver.
pub(super) struct BusSocket {
    pub(super) io: Shared<Io>,
    pub(super) life: Shared<Life>,
    pub(super) settings: NetworkBusSettings,
}

impl Socket for BusSocket {
    type ReadHalf = Reader;
    type WriteHalf = Writer;

    fn split(self) -> Split<Reader, Writer> {
        self.life.born.store(true, Ordering::Release);
        let reader = RawReader {
            io: Some(self.io.clone()),
            life: self.life.clone(),
            maximum_fds: self.settings.max_message_fds,
        };
        Split::new(
            Reader {
                frame: Frame::new(
                    reader,
                    self.settings.max_message_bytes,
                    self.settings.max_message_fds,
                ),
                auth_remaining: self.settings.max_auth_bytes,
            },
            Writer {
                io: Some(self.io),
                life: self.life,
                maximum_fds: self.settings.max_message_fds,
            },
        )
    }
}

/// Authentication has a cumulative byte cap; framed reads use the official public receiver.
#[derive(Debug)]
pub(super) struct Reader {
    frame: Frame<RawReader>,
    auth_remaining: usize,
}

#[async_trait]
impl ReadHalf for Reader {
    async fn recvmsg(&mut self, buffer: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        if self.auth_remaining == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "native bus authentication exceeds admitted limit",
            ));
        }
        // A single authentication byte cannot overread a binary frame/SCM_RIGHTS into the
        // library handshake buffer. Authentication is a bounded, one-time cold operation.
        let limit = self.auth_remaining.min(buffer.len()).min(1);
        let result = self.frame.inner.recvmsg(&mut buffer[..limit]).await?;
        self.auth_remaining -= result.0;
        if !result.1.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(result)
    }

    async fn receive_message(
        &mut self,
        seq: u64,
        bytes: &mut Vec<u8>,
        fds: &mut Vec<OwnedFd>,
    ) -> zbus::Result<Message> {
        self.frame.begin(bytes, fds.len())?;
        self.frame.receive_message(seq, bytes, fds).await
    }

    fn can_pass_unix_fd(&self) -> bool {
        true
    }
}

/// Native recvmsg owns every accepted FD immediately, including all error/truncation paths.
#[derive(Debug)]
struct RawReader {
    io: Option<Shared<Io>>,
    life: Shared<Life>,
    maximum_fds: usize,
}

#[async_trait]
impl ReadHalf for RawReader {
    async fn recvmsg(&mut self, buffer: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        let io = self.io.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
        let mut fds = Vec::new();
        fds.try_reserve_exact(self.maximum_fds)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        loop {
            io.stream.readable().await?;
            let result = io.stream.try_io(Interest::READABLE, || {
                let mut storage = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(64))];
                // rustix requires the documented alignment/padding space for safe iteration.
                // The kernel may temporarily deliver padding-sized excess; its conservative
                // native FD capacity is reserved separately from accepted message descriptors.
                let extent = rustix::cmsg_space!(ScmRights(self.maximum_fds));
                let mut ancillary = RecvAncillaryBuffer::new(&mut storage[..extent]);
                let result = recvmsg(
                    &io.stream,
                    &mut [IoSliceMut::new(buffer)],
                    &mut ancillary,
                    receive_flags(),
                )?;
                let truncated = result.flags.contains(ReturnFlags::CTRUNC);
                let mut overflow = truncated;
                for message in ancillary.drain() {
                    match message {
                        RecvAncillaryMessage::ScmRights(received) => {
                            for fd in received {
                                if fds.len() < self.maximum_fds {
                                    fds.push(fd);
                                } else {
                                    overflow = true;
                                }
                            }
                        }
                        _ => overflow = true,
                    }
                }
                if overflow {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        if truncated {
                            "native bus ancillary data was truncated"
                        } else {
                            "native bus ancillary data exceeds admitted descriptors"
                        },
                    ));
                }
                Ok(result.bytes)
            });
            match result {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                result => return result.map(|read| (read, fds)),
            }
        }
    }

    fn can_pass_unix_fd(&self) -> bool {
        true
    }
}

impl Drop for RawReader {
    fn drop(&mut self) {
        drop(self.io.take());
        self.life.retire(1);
    }
}

/// Send/close ownership releases the real socket even while Connection clones remain alive.
#[derive(Debug)]
pub(super) struct Writer {
    io: Option<Shared<Io>>,
    life: Shared<Life>,
    maximum_fds: usize,
}

#[async_trait]
impl WriteHalf for Writer {
    async fn sendmsg(&mut self, buffer: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
        if fds.len() > self.maximum_fds {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let io = self.io.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
        loop {
            io.stream.writable().await?;
            let result = io.stream.try_io(Interest::WRITABLE, || {
                let mut storage = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(64))];
                let mut ancillary = SendAncillaryBuffer::new(&mut storage);
                if !fds.is_empty() && !ancillary.push(SendAncillaryMessage::ScmRights(fds)) {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let written = sendmsg(
                    &io.stream,
                    &[IoSlice::new(buffer)],
                    &mut ancillary,
                    send_flags(),
                )?;
                if written == 0 && !buffer.is_empty() {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                Ok(written)
            });
            match result {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                result => return result,
            }
        }
    }

    async fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }

    async fn close(&mut self) -> io::Result<()> {
        let result = self
            .io
            .as_ref()
            .map(|io| shutdown(&io.stream, Shutdown::Both));
        drop(self.io.take());
        self.life.retire(2);
        match result {
            None | Some(Ok(())) | Some(Err(rustix::io::Errno::NOTCONN)) => Ok(()),
            Some(Err(error)) => Err(error.into()),
        }
    }

    fn can_pass_unix_fd(&self) -> bool {
        true
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        drop(self.io.take());
        self.life.retire(2);
    }
}

/// Linux installs CLOEXEC atomically on received descriptors, with no unsafe adoption.
fn receive_flags() -> RecvFlags {
    #[cfg(target_os = "linux")]
    {
        RecvFlags::CMSG_CLOEXEC
    }
    #[cfg(not(target_os = "linux"))]
    {
        RecvFlags::empty()
    }
}

/// Linux production writes suppress SIGPIPE; Darwin exercises the same receiver in host tests.
fn send_flags() -> SendFlags {
    #[cfg(target_os = "linux")]
    {
        SendFlags::NOSIGNAL
    }
    #[cfg(not(target_os = "linux"))]
    {
        SendFlags::empty()
    }
}
