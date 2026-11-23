//! A durable fixed AP job intent precedes native control and survives unknown remote outcomes.

use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

/// One unit retains original and compensation job identity independently.
#[derive(Clone, Copy, Default)]
pub(super) struct JobSlot {
    /// Positively acknowledged business job, or zero while its birth is unknown.
    pub original: u32,
    /// Positively acknowledged compensation job, or zero before its acknowledgement.
    pub cleanup: u32,
    /// Last requested native action, stored without textual service names.
    pub action: u8,
    /// Last confirmed terminal result, zero while unconfirmed.
    pub result: u8,
}

/// At most three units participate; bitmasks do not allocate during native failure recovery.
#[derive(Default)]
pub(super) struct State {
    /// Preexisting active units are not rollback-owned by a new start operation.
    pub before: u8,
    /// A send attempt might have escaped even when no acknowledgement was received.
    pub attempted: u8,
    /// Positively acknowledged unit/job scope.
    pub accepted: u8,
    /// Every unconfirmed job remains pending, independent of observer cancellation.
    pub pending: u8,
    /// Only units newly started by this operation can be stopped as its compensation.
    pub changed: u8,
    /// Zero/pending, one/committed, two/confirmed rollback.
    pub decision: u8,
    /// Fixed original/cleanup identity for every managed unit.
    pub jobs: [JobSlot; 3],
}

/// Native intent identity never follows a later path replacement.
#[derive(Clone, Copy)]
struct FileId {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl FileId {
    /// Only regular intent files are owned; symbolic-link replacement never grants authority.
    fn of(metadata: &fs::Metadata) -> io::Result<Self> {
        if !metadata.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        #[cfg(unix)]
        {
            Ok(Self {
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    /// Equality compares the actual inode, not only a reusable pathname.
    fn matches(self, metadata: &fs::Metadata) -> bool {
        #[cfg(unix)]
        {
            metadata.is_file() && metadata.dev() == self.device && metadata.ino() == self.inode
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            false
        }
    }
}

/// All path/error/record storage is prepared before the first possible systemd control send.
pub(super) struct Journal {
    /// The real open native file retires before its path and original-domain receipt.
    file: Option<File>,
    /// Unknown file identity remains a fence rather than authorizing path deletion.
    id: Option<FileId>,
    /// The admitted configured path cannot be regenerated from a later environment.
    path: PathBuf,
    /// This operation's copied unique identity.
    nonce: uuid::Uuid,
    /// Set immediately after native create, before metadata/readback can fail.
    active: bool,
    /// Original native path storage remains held until every real file user retires.
    _credit: ByteLease,
}

impl Journal {
    /// Reserve the actual path backing without creating, truncating or claiming an intent.
    pub(super) fn reserve(original: &ByteBudget, path: &str) -> io::Result<Self> {
        let credit = original
            .reserve(path.len())
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let mut value = PathBuf::new();
        value
            .try_reserve_exact(path.len())
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        if value.capacity() != path.len() {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        value.push(path);
        Ok(Self {
            file: None,
            id: None,
            path: value,
            nonce: uuid::Uuid::new_v4(),
            active: false,
            _credit: credit,
        })
    }

    /// A preexisting pending intent is not automatically retried, even after process restart.
    pub(super) fn ensure_clear(&self) -> io::Result<()> {
        match fs::symlink_metadata(&self.path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
            Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        }
    }

    /// A directory sync is part of durable publication/retirement, not a success log.
    fn sync_parent(&self) -> io::Result<()> {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        File::open(parent)?.sync_all()
    }

    /// Create and sync the exclusive intent before a method future can enqueue physical work.
    pub(super) fn begin(&mut self, state: &State) -> io::Result<()> {
        self.ensure_clear()?;
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        #[cfg(unix)]
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&self.path)?;
        #[cfg(not(unix))]
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&self.path)?;
        self.file = Some(file);
        self.active = true;
        self.id = Some(FileId::of(
            &self
                .file
                .as_ref()
                .ok_or(io::ErrorKind::InvalidData)?
                .metadata()?,
        )?);
        self.record(state)?;
        self.sync_parent()
    }

    /// Journal mutations require the same native inode, even if its public path was replaced.
    fn owned(&self) -> io::Result<()> {
        let id = self.id.ok_or(io::ErrorKind::InvalidData)?;
        if !id.matches(&fs::symlink_metadata(&self.path)?) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    /// Fixed records preserve every requested/accepted/pending job without late heap growth.
    pub(super) fn record(&mut self, state: &State) -> io::Result<()> {
        self.owned()?;
        let mut bytes = [0u8; 256];
        bytes[..8].copy_from_slice(b"NGAPSJ01");
        bytes[8..24].copy_from_slice(self.nonce.as_bytes());
        bytes[24] = state.before;
        bytes[25] = state.attempted;
        bytes[26] = state.accepted;
        bytes[27] = state.pending;
        bytes[28] = state.changed;
        bytes[29] = state.decision;
        bytes[32..36].copy_from_slice(&std::process::id().to_le_bytes());
        for (index, job) in state.jobs.iter().enumerate() {
            let offset = 40 + index * 16;
            bytes[offset..offset + 4].copy_from_slice(&job.original.to_le_bytes());
            bytes[offset + 4..offset + 8].copy_from_slice(&job.cleanup.to_le_bytes());
            bytes[offset + 8] = job.action;
            bytes[offset + 9] = job.result;
        }
        let file = self.file.as_mut().ok_or(io::ErrorKind::InvalidData)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&bytes)?;
        file.set_len(bytes.len() as u64)?;
        file.sync_all()
    }

    /// Only a resolved known decision can retire this exact file and its durable directory entry.
    pub(super) fn retire(&mut self, state: &State) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        if state.pending != 0 || state.decision == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.record(state)?;
        self.owned()?;
        fs::remove_file(&self.path)?;
        self.sync_parent()?;
        self.active = false;
        self.file.take();
        Ok(())
    }

    /// Process failure/abandonment closes the descriptor while preserving the actual retry fence.
    pub(super) fn pending(&self) -> bool {
        self.active
    }
}
