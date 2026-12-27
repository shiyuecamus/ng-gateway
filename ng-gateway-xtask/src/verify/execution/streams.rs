//! Multiplex the three pipes without blocking on any one producer or consumer.
use super::LOG_BYTES;
use crate::verify::{
    evidence::{regular_digest, unchanged},
    kafka,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use rustix::{
    event::{poll, PollFd, PollFlags},
    fs::{fcntl_getfl, fcntl_setfl, OFlags},
    io::Errno,
    time::Timespec,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{
        pipe, ErrorKind as StdErrorKind, PipeReader, PipeWriter, Read, Result as StdResult, Write,
    },
    os::{
        fd::AsFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

#[derive(Clone, Copy)]
pub(super) enum Output {
    Logs(u64),
    KafkaTopic,
    Telemetry,
    Private(u64),
}

impl Output {
    pub(super) fn limits(self) -> AnyhowResult<(u64, u64)> {
        match self {
            Self::Logs(bytes) | Self::Private(bytes) if (1..=LOG_BYTES).contains(&bytes) => {
                Ok((bytes, bytes))
            }
            Self::Logs(_) | Self::Private(_) => anyhow::bail!("Invalid command I/O budget"),
            Self::KafkaTopic => Ok((kafka::TOPIC_BYTES, LOG_BYTES)),
            Self::Telemetry => Ok((super::SUBSCRIBER_BYTES, LOG_BYTES)),
        }
    }
}
const BLOCK: usize = 32 * 1024;

/// Identity of one fully drained stream, including the empty stream.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Log {
    pub(crate) path: PathBuf,
    pub(crate) sha256: String,
    pub(crate) bytes: u64,
}

impl Log {
    /// The owner selects the stream path. Authenticating a supplied path alone cannot bind its role.
    pub(in crate::verify) fn verify(&self, expected: &Path) -> AnyhowResult<()> {
        let meta = expected.symlink_metadata()?;
        ensure!(
            self.path == expected
                && meta.is_file()
                && meta.nlink() == 1
                && meta.len() == self.bytes
                && self.bytes <= LOG_BYTES
                && regular_digest(expected, self.bytes)? == self.sha256,
            "Changed original command stream {}",
            expected.display()
        );
        unchanged(expected, &meta)
    }
}

/// Only the parent's ends are nonblocking. The child retains normal buffering.
pub(super) fn nonblocking(fd: &impl AsFd) -> StdResult<()> {
    fcntl_setfl(fd, fcntl_getfl(fd)? | OFlags::NONBLOCK)?;
    Ok(())
}

/// The writer and the readback digest must refer to the same file bytes.
struct Sink {
    reader: PipeReader,
    path: PathBuf,
    file: Option<File>,
    hash: Sha256,
    bytes: u64,
    closed: bool,
}

impl Sink {
    /// Claim the log before the child can start.
    fn create(path: PathBuf, private: bool) -> AnyhowResult<(Self, PipeWriter)> {
        let file = (!private)
            .then(|| {
                OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&path)
                    .with_context(|| format!("Create private output {}", path.display()))
            })
            .transpose()?;
        let (reader, writer) = pipe()?;
        nonblocking(&reader)?;
        Ok((
            Self {
                reader,
                path,
                file,
                hash: Sha256::new(),
                bytes: 0,
                closed: false,
            },
            writer,
        ))
    }

    /// Read one block per turn so a continuously writable descriptor cannot starve its sibling.
    fn pump(&mut self, limit: u64) -> AnyhowResult<bool> {
        if self.closed {
            return Ok(false);
        }
        let mut block = [0; BLOCK];
        let size = match self.reader.read(&mut block) {
            Ok(0) => {
                self.closed = true;
                // EOF is a one-time state transition. The command owner must
                // check waitid again before it can wait on another descriptor.
                return Ok(true);
            }
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    StdErrorKind::Interrupted | StdErrorKind::WouldBlock
                ) =>
            {
                return Ok(false)
            }
            Err(e) => return Err(e.into()),
        };
        let keep = size.min((limit - self.bytes) as usize);
        if let Some(file) = &mut self.file {
            file.write_all(&block[..keep])?;
            self.hash.update(&block[..keep]);
        }
        self.bytes += keep as u64;
        ensure!(
            keep == size,
            "Output exceeded {limit} bytes at {}",
            self.path.display()
        );
        Ok(true)
    }

    /// No further input is accepted once a command or its cleanup failed.
    fn finish(self) -> AnyhowResult<Option<Log>> {
        if self.file.is_none() {
            return Ok(None);
        }
        let sha256 = hex::encode(self.hash.finalize());
        let metadata = self.path.symlink_metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.len() == self.bytes
                && regular_digest(&self.path, self.bytes)? == sha256,
            "Output changed during capture at {}",
            self.path.display()
        );
        Ok(Some(Log {
            path: self.path,
            sha256,
            bytes: self.bytes,
        }))
    }
}

/// A single owner alternates stdout, stderr and optional finite input.
pub(super) struct Streams<'a> {
    stdout: Sink,
    stderr: Sink,
    stdin: Option<(PipeWriter, &'a [u8])>,
    stdout_limit: u64,
    stderr_limit: u64,
    after_eof: Duration,
}

impl<'a> Streams<'a> {
    /// Prepare pipes while failure still means no child exists.
    pub(super) fn attach(
        cmd: &mut Command,
        stem: &Path,
        input: &'a [u8],
        limit: Output,
    ) -> AnyhowResult<Self> {
        let (stdout_limit, stderr_limit) = limit.limits()?;
        ensure!(
            input.len() as u64 <= LOG_BYTES,
            "Invalid command I/O budget"
        );
        let private = matches!(limit, Output::Private(_));
        let (stdout, out) = Sink::create(stem.with_extension("stdout"), private)?;
        let (stderr, err) = Sink::create(stem.with_extension("stderr"), private)?;
        cmd.stdout(out).stderr(err);
        let stdin = if input.is_empty() {
            cmd.stdin(Stdio::null());
            None
        } else {
            let (reader, writer) = pipe()?;
            nonblocking(&writer)?;
            cmd.stdin(reader);
            Some((writer, input))
        };
        Ok(Self {
            stdout,
            stderr,
            stdin,
            stdout_limit,
            stderr_limit,
            after_eof: Duration::from_millis(1),
        })
    }

    /// Closing stdin on the final byte makes EOF part of the command contract.
    pub(super) fn pump(&mut self) -> AnyhowResult<bool> {
        let mut changed = self.stdout.pump(self.stdout_limit)?;
        changed |= self.stderr.pump(self.stderr_limit)?;
        if let Some((writer, bytes)) = &mut self.stdin {
            match writer.write(&bytes[..bytes.len().min(BLOCK)]) {
                Ok(0) => anyhow::bail!("Child stopped accepting input"),
                Ok(n) => {
                    *bytes = &bytes[n..];
                    changed = true;
                    if bytes.is_empty() {
                        self.stdin = None;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        StdErrorKind::Interrupted | StdErrorKind::WouldBlock
                    ) => {}
                Err(e) => return Err(e).context("Deliver command input"),
            }
        }
        Ok(changed)
    }

    /// Sleep only until the first ready descriptor or the next supervision deadline.
    pub(super) fn ready(&mut self, duration: Duration) -> AnyhowResult<()> {
        let mut fds = Vec::with_capacity(3);
        for output in [&self.stdout, &self.stderr] {
            if !output.closed {
                fds.push(PollFd::new(&output.reader, PollFlags::IN));
            }
        }
        if let Some((writer, _)) = &self.stdin {
            fds.push(PollFd::new(writer, PollFlags::OUT));
        }
        // With all streams gone, poll cannot wake on a child exit. Give a
        // retiring leader another check promptly, then back off for programs
        // that deliberately close their descriptors before exiting.
        let duration = if fds.is_empty() {
            let wait = duration.min(self.after_eof);
            self.after_eof = (self.after_eof * 2).min(super::POLL);
            wait
        } else {
            duration
        };
        match poll(&mut fds, Some(&Timespec::try_from(duration)?)) {
            Ok(_) | Err(Errno::INTR) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Once the group has retired, outstanding bytes are finite. A remaining
    /// writer outside that group is an error, never a reason to wait forever.
    pub(super) fn drain(&mut self) -> AnyhowResult<()> {
        while self.pump()? {}
        ensure!(
            self.stdout.closed && self.stderr.closed,
            "Output pipe still held after group retirement"
        );
        ensure!(
            self.stdin.is_none(),
            "Command retired before reading its input"
        );
        Ok(())
    }

    /// Report both stream failures even if the first readback fails.
    pub(super) fn finish(self) -> [AnyhowResult<Option<Log>>; 2] {
        [self.stdout.finish(), self.stderr.finish()]
    }
}

#[cfg(test)]
mod tests {
    use super::{AnyhowResult, Command, Duration, Output, Streams};

    #[test]
    fn final_pipe_closure_is_progress_before_waiting_for_the_leader() -> AnyhowResult<()> {
        let dir = tempfile::tempdir()?;
        let mut cmd = Command::new("/usr/bin/true");
        let mut streams =
            Streams::attach(&mut cmd, &dir.path().join("empty"), &[], Output::Logs(4096))?;
        let mut child = cmd.spawn()?;
        drop(cmd);
        assert!(child.wait()?.success());
        // Neither pipe ever produced a byte. Closing them must wake the
        // owner's waitid check once, without turning EOF into a busy loop.
        assert!(streams.pump()?, "missed both EOF notifications");
        assert!(streams.stdout.closed && streams.stderr.closed);
        assert!(!streams.pump()?);
        streams.ready(Duration::ZERO)?;
        assert_eq!(streams.after_eof, Duration::from_millis(2));
        for _ in 0..12 {
            streams.ready(Duration::ZERO)?;
        }
        assert_eq!(streams.after_eof, super::super::POLL);
        streams.drain()?;
        for log in streams.finish() {
            assert_eq!(log?.map(|l| l.bytes), Some(0));
        }
        Ok(())
    }
}
