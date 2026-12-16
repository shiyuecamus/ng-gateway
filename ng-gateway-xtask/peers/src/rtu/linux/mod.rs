//! Two PTYs connect independent Linux clients. No forwarding occurs outside the assigned pair.
use super::{nonblocking, wait_for_io, Pair};
use anyhow::{ensure, Result as AnyhowResult};
use rustix::{
    event::{PollFd, PollFlags},
    io::{read, write, Errno},
};
use std::{
    os::fd::OwnedFd,
    path::PathBuf,
    process::{ChildStdout, Command, Stdio},
    thread,
    time::Duration,
};

struct Link {
    driver: OwnedFd,
    peer: OwnedFd,
    observed: bool,
    request: Pending,
    response: Pending,
}

/// At most one unconsumed span in each direction. A short write never drops the tail.
struct Pending {
    bytes: [u8; 512],
    offset: usize,
    len: usize,
}

impl Default for Pending {
    fn default() -> Self {
        Self {
            bytes: [0; 512],
            offset: 0,
            len: 0,
        }
    }
}

impl Pending {
    fn empty(&self) -> bool {
        self.offset == self.len
    }

    fn push(&mut self, send: impl FnOnce(&[u8]) -> Result<usize, Errno>) -> Result<(), Errno> {
        if self.empty() {
            return Ok(());
        }
        match send(&self.bytes[self.offset..self.len]) {
            Ok(0) => Err(Errno::IO),
            Ok(sent) if sent <= self.len - self.offset => {
                self.offset += sent;
                Ok(())
            }
            Ok(_) => Err(Errno::INVAL),
            Err(Errno::AGAIN | Errno::INTR) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn pull(&mut self, fd: &OwnedFd) -> Result<usize, Errno> {
        if !self.empty() {
            return Ok(0);
        }
        match read(fd, &mut self.bytes) {
            Ok(0) => Err(Errno::IO),
            Ok(n) => {
                self.offset = 0;
                self.len = n;
                Ok(n)
            }
            Err(Errno::AGAIN | Errno::INTR) => Ok(0),
            Err(e) => Err(e),
        }
    }
}

impl Link {
    fn relay(&mut self, output: &ChildStdout) -> AnyhowResult<bool> {
        let interests = |input: &Pending, output: &Pending| {
            let mut flags = PollFlags::empty();
            if input.empty() {
                flags |= PollFlags::IN;
            }
            if !output.empty() {
                flags |= PollFlags::OUT;
            }
            flags
        };
        let mut fds = [
            PollFd::new(output, PollFlags::IN),
            PollFd::new(&self.driver, interests(&self.request, &self.response)),
            PollFd::new(&self.peer, interests(&self.response, &self.request)),
        ];
        wait_for_io(&mut fds)?;
        match self.request.pull(&self.driver) {
            Ok(n) => self.observed |= n != 0,
            // Before the driver opens its slave, the unused Linux master reports EIO.
            Err(Errno::IO) if !self.observed => {
                thread::sleep(Duration::from_millis(5));
                return Ok(true);
            }
            Err(Errno::IO) => {
                ensure!(
                    self.request.empty() && self.response.empty(),
                    "Driver closed before a complete RTU exchange"
                );
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        }
        self.request.push(|data| write(&self.peer, data))?;
        self.response.pull(&self.peer)?;
        self.response.push(|data| write(&self.driver, data))?;
        Ok(true)
    }
}

pub(super) struct Transport {
    slaves: Option<(OwnedFd, OwnedFd)>,
    link: Option<Link>,
}

impl Transport {
    pub(super) fn configure(command: &mut Command) -> AnyhowResult<(Self, PathBuf)> {
        let peer = Pair::open()?;
        let driver = Pair::open()?;
        ensure!(peer.path != driver.path, "Same RTU endpoint selected twice");
        nonblocking(&peer.master)?;
        nonblocking(&driver.master)?;
        command.arg(peer.path).stdin(Stdio::null());
        let link = Link {
            driver: driver.master,
            peer: peer.master,
            observed: false,
            request: Pending::default(),
            response: Pending::default(),
        };
        Ok((
            Self {
                slaves: Some((peer.slave, driver.slave)),
                link: Some(link),
            },
            driver.path,
        ))
    }

    pub(super) fn ready(&mut self) -> AnyhowResult<()> {
        ensure!(
            self.slaves.take().is_some(),
            "RTU slave readiness was repeated"
        );
        Ok(())
    }

    pub(super) fn service(&mut self, output: &ChildStdout, connected: bool) -> AnyhowResult<()> {
        if let Some(link) = self.link.as_mut().filter(|_| connected) {
            if !link.relay(output)? {
                self.link.take();
            }
        } else {
            wait_for_io(&mut [PollFd::new(output, PollFlags::IN)])?;
        }
        Ok(())
    }

    pub(super) fn retired(&self) -> bool {
        self.slaves.is_none() && self.link.is_none()
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/serial_forwarding.rs"]
mod tests;
