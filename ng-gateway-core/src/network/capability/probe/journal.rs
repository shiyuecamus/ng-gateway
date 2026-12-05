//! A fixed durable intent fences uncertain create/cleanup outcomes across process restarts.

use super::identity::Identity;
use ng_gateway_domain::error::network::{ProbeFailure, ProbeFault, ProbeReason, ProbeStage};
use nix::libc;
use std::{
    fs::{self, File, OpenOptions},
    io::{
        Error as IoError, ErrorKind as StdErrorKind, Read, Result as StdResult, Seek, SeekFrom,
        Write,
    },
    num::{NonZeroU32, NonZeroU64},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    process,
};

/// A deliberately fixed record requires no DOM or variable-length recovery allocation.
const RECORD_BYTES: usize = 40;
/// The versioned magic and exact file length fence partial or unrelated files.
const MAGIC: &[u8; 8] = b"NGAP001\n";

/// The open file and original inode remain owned until confirmed durable retirement.
pub(super) struct Journal<'a> {
    /// Configured runtime path is retained by the actual platform owner.
    path: &'a Path,
    /// Parent directory is synced before effects and after removal.
    parent: File,
    /// Only this exclusively created inode may be removed by this operation.
    file: File,
    /// Original filesystem identity prevents retiring a replacement intent.
    inode: (u64, u64),
    /// Numeric probe identity survives cancellation without allocating text.
    identity: u64,
}

impl<'a> Journal<'a> {
    /// Exclusive creation prevents concurrent or restarted probes from bypassing uncertainty.
    pub fn start(path: &'a Path, identity: u64) -> Result<Self, ProbeFailure> {
        let failure = |reason, error: Option<IoError>, recovery_pending| ProbeFailure {
            identity: Some(identity),
            ifindex: None,
            wdev: None,
            stage: ProbeStage::Intent,
            primary: ProbeFault::new(reason, error.and_then(|error| error.raw_os_error())),
            cleanup: None,
            intent_error: None,
            recovery_pending,
        };
        let parent = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(
                path.parent()
                    .filter(|path| !path.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
            )
            .map_err(|error| failure(ProbeReason::Journal, Some(error), false))?;
        let file = match OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == StdErrorKind::AlreadyExists => {
                let mut pending = failure(ProbeReason::PendingRecovery, None, true);
                pending.stage = ProbeStage::Recovery;
                pending.identity = None;
                let mut bytes = [0u8; RECORD_BYTES];
                if let Ok(mut old) = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(path)
                {
                    let mut extra = [0u8; 1];
                    if old.metadata().is_ok_and(|metadata| metadata.is_file())
                        && old.read_exact(&mut bytes).is_ok()
                        && old.read(&mut extra).ok() == Some(0)
                        && &bytes[..8] == MAGIC
                        && bytes[36..40] == [0; 4]
                    {
                        let id = u64::from_le_bytes(bytes[8..16].try_into().map_err(|_| pending)?);
                        let phase =
                            u32::from_le_bytes(bytes[16..20].try_into().map_err(|_| pending)?);
                        let index =
                            u32::from_le_bytes(bytes[20..24].try_into().map_err(|_| pending)?);
                        let wdev =
                            u64::from_le_bytes(bytes[24..32].try_into().map_err(|_| pending)?);
                        if id <= 0xffff_ffff_ffff
                            && ((phase == 1 && index == 0 && wdev == 0)
                                || (phase == 2
                                    && index != 0
                                    && index <= i32::MAX as u32
                                    && wdev != 0
                                    && wdev <= i64::MAX as u64))
                        {
                            pending.identity = Some(id);
                            pending.ifindex = NonZeroU32::new(index);
                            pending.wdev = NonZeroU64::new(wdev);
                        }
                    }
                }
                return Err(pending);
            }
            Err(error) => return Err(failure(ProbeReason::Journal, Some(error), false)),
        };
        let metadata = file
            .metadata()
            .map_err(|error| failure(ProbeReason::Journal, Some(error), true))?;
        let mut journal = Self {
            path,
            parent,
            file,
            inode: (metadata.dev(), metadata.ino()),
            identity,
        };
        journal
            .record(None)
            .and_then(|()| journal.parent.sync_all())
            .map_err(|error| failure(ProbeReason::Journal, Some(error), true))?;
        Ok(journal)
    }

    /// Persist confirmed native identity before activation; a torn update remains fail-closed.
    pub fn record(&mut self, confirmed: Option<Identity>) -> StdResult<()> {
        let mut bytes = [0u8; RECORD_BYTES];
        bytes[..8].copy_from_slice(MAGIC);
        bytes[8..16].copy_from_slice(&self.identity.to_le_bytes());
        bytes[16..20].copy_from_slice(&(if confirmed.is_some() { 2u32 } else { 1 }).to_le_bytes());
        if let Some(confirmed) = confirmed {
            bytes[20..24].copy_from_slice(&confirmed.ifindex.to_le_bytes());
            bytes[24..32].copy_from_slice(&confirmed.wdev.to_le_bytes());
        }
        bytes[32..36].copy_from_slice(&process::id().to_le_bytes());
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&bytes)?;
        self.file.set_len(RECORD_BYTES as u64)?;
        self.file.sync_all()
    }

    /// Retire only this exact intent after confirmed absence/deletion, then sync the directory.
    pub fn finish(self) -> Result<(), ProbeFault> {
        let completed = (|| {
            let current = fs::symlink_metadata(self.path)?;
            if !current.is_file() || (current.dev(), current.ino()) != self.inode {
                return Err(StdErrorKind::InvalidData.into());
            }
            fs::remove_file(self.path)?;
            self.parent.sync_all()
        })();
        completed
            .map_err(|error: IoError| ProbeFault::new(ProbeReason::Journal, error.raw_os_error()))
    }
}
