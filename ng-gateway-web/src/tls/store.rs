//! Private self-contained identity records with predecessor-bound atomic publication.

use super::{Context, Error, Result};
use nix::{
    dir::Dir,
    errno::Errno,
    fcntl::{openat, renameat, AtFlags, OFlag},
    sys::stat::{fstatat, mkdirat, Mode},
    unistd::{geteuid, linkat, unlinkat, UnlinkatFlags},
};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs::{File, Metadata, TryLockError},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{FileExt, MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};
use zeroize::{Zeroize, Zeroizing};

const OWNER: &[u8] = b"NG-GATEWAY-PRIVATE-WEB-PKI-1\n";
const HEADER: usize = 160;
const MAGIC: &[u8; 8] = b"NGPKI001";
const WITNESS_MAGIC: &[u8] = b"NG-WEB-PKI-AUTHORITY-1\n";
const WITNESS_SIZE: usize = WITNESS_MAGIC.len() + 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AuthorityWitness(RecordId);
impl From<AuthorityWitness> for [u8; WITNESS_SIZE] {
    fn from(value: AuthorityWitness) -> Self {
        let mut bytes = [0; WITNESS_SIZE];
        bytes[..WITNESS_MAGIC.len()].copy_from_slice(WITNESS_MAGIC);
        bytes[WITNESS_MAGIC.len()..].copy_from_slice(&value.0 .0);
        bytes
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AuthorityState {
    Opening,
    Unsealed,
    Sealed(AuthorityWitness),
}
impl AuthorityState {
    fn admit(self, purpose: Purpose, id: RecordId) -> Result<()> {
        if let Self::Sealed(witness) = self {
            if purpose == Purpose::Authority && witness.0 != id {
                return Err(Error::Invalid(
                    "authority does not match its original witness",
                ));
            }
        }
        Ok(())
    }
}

/// One immutable record identity, including its selection metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RecordId(pub(super) [u8; 32]);
impl RecordId {
    pub(super) const ZERO: Self = Self([0; 32]);
}

/// Committed authority is write-once; leaf identity has explicit predecessor transitions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Purpose {
    Authority,
    Identity,
}
impl Purpose {
    fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::Authority => ("authority.record", "authority.pending"),
            Self::Identity => ("identity.record", "identity.pending"),
        }
    }
    fn code(self) -> u8 {
        match self {
            Self::Authority => 1,
            Self::Identity => 2,
        }
    }
}

/// Original source/policy and predecessor survive staging and publication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Stamp {
    pub(super) purpose: Purpose,
    pub(super) generation: u64,
    pub(super) previous: RecordId,
    pub(super) authority: RecordId,
    pub(super) policy: RecordId,
}
impl Stamp {
    pub(super) const fn authority() -> Self {
        Self {
            purpose: Purpose::Authority,
            generation: 1,
            previous: RecordId::ZERO,
            authority: RecordId::ZERO,
            policy: RecordId::ZERO,
        }
    }
    fn header(self, payload: &[u8]) -> Result<[u8; HEADER]> {
        let mut out = [0; HEADER];
        out[..8].copy_from_slice(MAGIC);
        out[8] = self.purpose.code();
        out[16..24].copy_from_slice(&self.generation.to_be_bytes());
        out[24..56].copy_from_slice(&self.previous.0);
        out[56..88].copy_from_slice(&self.authority.0);
        out[88..120].copy_from_slice(&self.policy.0);
        let len =
            u64::try_from(payload.len()).map_err(|_| Error::Invalid("record payload length"))?;
        out[120..128].copy_from_slice(&len.to_be_bytes());
        let mut integrity = Sha256::new();
        integrity.update(&out[..128]);
        integrity.update(payload);
        out[128..].copy_from_slice(&integrity.finalize());
        Ok(out)
    }
    fn parse(header: &[u8; HEADER], purpose: Purpose) -> Result<(Self, usize)> {
        if &header[..8] != MAGIC || header[8] != purpose.code() || header[9..16] != [0; 7] {
            return Err(Error::Invalid("record format or purpose"));
        }
        let integer = |data: &[u8]| -> Result<u64> {
            Ok(u64::from_be_bytes(
                data.try_into()
                    .map_err(|_| Error::Invalid("record integer"))?,
            ))
        };
        let id = |data: &[u8]| -> Result<RecordId> {
            Ok(RecordId(
                data.try_into()
                    .map_err(|_| Error::Invalid("record fingerprint"))?,
            ))
        };
        let stamp = Self {
            purpose,
            generation: integer(&header[16..24])?,
            previous: id(&header[24..56])?,
            authority: id(&header[56..88])?,
            policy: id(&header[88..120])?,
        };
        if stamp.generation == 0 {
            return Err(Error::Invalid("record generation"));
        }
        if purpose == Purpose::Authority && stamp != Self::authority() {
            return Err(Error::Invalid("authority transition"));
        }
        if purpose == Purpose::Identity
            && (stamp.authority == RecordId::ZERO
                || stamp.policy == RecordId::ZERO
                || (stamp.generation == 1) != (stamp.previous == RecordId::ZERO))
        {
            return Err(Error::Invalid("identity transition"));
        }
        let len = usize::try_from(integer(&header[120..128])?)
            .map_err(|_| Error::Invalid("record length"))?;
        if len == 0 {
            return Err(Error::Invalid("empty record"));
        }
        Ok((stamp, len))
    }
}

/// Borrowed payload remains inside the caller's original zeroizing admitted destination.
pub(super) struct Record<'a> {
    pub(super) stamp: Stamp,
    pub(super) id: RecordId,
    pub(super) payload: &'a [u8],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileId {
    device: u64,
    inode: u64,
}
impl From<&Metadata> for FileId {
    fn from(m: &Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
        }
    }
}

/// Directory capabilities and the real exclusive File remain owned until retirement.
pub(super) struct Store {
    parent: File,
    root: File,
    name: OsString,
    path: PathBuf,
    root_id: FileId,
    lock: File,
    lock_id: FileId,
    authority: AuthorityState,
    owner: Option<(File, FileId)>,
    max_payload: usize,
    #[cfg(test)]
    pub(super) fault: Option<Step>,
    #[cfg(test)]
    pub(super) crash: Option<Step>,
}

/// Each irreversible boundary can be independently failed or process-crashed in tests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Step {
    Opened,
    HeaderWritten,
    PayloadWritten,
    FileSynced,
    WitnessWritten,
    WitnessSynced,
    Admitted,
    Published,
    DirectorySynced,
}

impl Drop for Store {
    fn drop(&mut self) {
        // A fork may retain a descriptor through exec after this owner retires.
        if let Err(error) = self.lock.unlock() {
            tracing::warn!(error = %error, "TLS store unlock failed during retirement");
        }
    }
}

impl Store {
    /// Report explicit retirement failures before the supervisor publishes success.
    pub(super) fn retire(self) -> Result<()> {
        self.lock.unlock().map_err(Error::Io)
    }

    pub(super) fn open(path: &Path, max_payload: usize, context: &Context) -> Result<Self> {
        context.check()?;
        if max_payload == 0
            || max_payload.checked_add(HEADER).is_none()
            || path.as_os_str().len() > 4096
        {
            return Err(Error::Invalid("store input bounds"));
        }
        let full = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        let name = full
            .file_name()
            .ok_or(Error::Invalid("store final component"))?
            .to_owned();
        let parent_path = full.parent().ok_or(Error::Invalid("store parent"))?;
        let mut parent = File::open("/")?;
        for part in parent_path.components() {
            context.check()?;
            match part {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(name) => {
                    parent = Self::directory(&parent, name, true, context)?;
                }
                _ => return Err(Error::Invalid("store path escapes its declared root")),
            }
        }
        let root = Self::directory(&parent, &name, true, context)?;
        Self::private_directory(&root, &full)?;
        let root_id = FileId::from(&root.metadata()?);
        Self::namespace(&root)?;
        let lock = Self::open_file(&root, "store.lock", OFlag::O_RDWR | OFlag::O_CREAT, 1)?;
        Self::private_file(&lock, &full.join("store.lock"), 1)?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => Error::Busy,
            TryLockError::Error(error) => Error::Io(error),
        })?;
        let lock_id = FileId::from(&lock.metadata()?);
        let mut store = Self {
            parent,
            root,
            name,
            path: full,
            root_id,
            lock,
            lock_id,
            authority: AuthorityState::Opening,
            owner: None,
            max_payload,
            #[cfg(test)]
            fault: None,
            #[cfg(test)]
            crash: None,
        };
        store.verify(context)?;
        store.owner(context)?;
        let owner = Self::open_file(&store.root, "OWNER", OFlag::O_RDONLY, 1)?;
        let owner_id = FileId::from(&owner.metadata()?);
        store.owner = Some((owner, owner_id));
        store.verify(context)?;
        store.recover_staging(context)?;
        store.recover_authority_witness(context)?;
        store.namespace_checked(context)?;
        Ok(store)
    }

    fn directory(
        parent: &File,
        name: &std::ffi::OsStr,
        create: bool,
        context: &Context,
    ) -> Result<File> {
        let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        match openat(parent, name, flags, Mode::empty()) {
            Ok(fd) => Ok(File::from(fd)),
            Err(Errno::ENOENT) if create => {
                context.check()?;
                match mkdirat(parent, name, Mode::from_bits_truncate(0o700)) {
                    Ok(()) => parent.sync_all()?,
                    Err(Errno::EEXIST) => {}
                    Err(e) => return Err(Error::Io(e.into())),
                }
                Ok(File::from(
                    openat(parent, name, flags, Mode::empty()).map_err(io::Error::from)?,
                ))
            }
            Err(error) => Err(Error::Io(error.into())),
        }
    }
    fn open_file(root: &File, name: &str, flags: OFlag, links: u64) -> Result<File> {
        let file = File::from(
            openat(
                root,
                name,
                flags | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
                Mode::from_bits_truncate(0o600),
            )
            .map_err(io::Error::from)?,
        );
        let m = file.metadata()?;
        if !m.is_file()
            || m.uid() != geteuid().as_raw()
            || m.permissions().mode() & 0o077 != 0
            || m.nlink() > links
            || m.nlink() == 0
        {
            return Err(Error::Invalid("private regular record ownership"));
        }
        Ok(file)
    }
    fn private_directory(file: &File, path: &Path) -> Result<()> {
        let m = file.metadata()?;
        if !m.is_dir() || m.uid() != geteuid().as_raw() || m.permissions().mode() & 0o077 != 0 {
            return Err(Error::Invalid("private store directory ownership"));
        }
        Self::acl(path)
    }
    fn private_file(file: &File, path: &Path, links: u64) -> Result<()> {
        let m = file.metadata()?;
        if !m.is_file()
            || m.uid() != geteuid().as_raw()
            || m.permissions().mode() & 0o077 != 0
            || m.nlink() == 0
            || m.nlink() > links
        {
            return Err(Error::Invalid("private file ownership"));
        }
        Self::acl(path)
    }
    #[cfg(target_os = "macos")]
    fn acl(path: &Path) -> Result<()> {
        if !exacl::getfacl(path, None).map_err(Error::Io)?.is_empty() {
            return Err(Error::Invalid("private material has extended ACL"));
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    fn acl(_path: &Path) -> Result<()> {
        // Linux group mode bits represent the POSIX ACL mask. The private_file /
        // private_directory checks deny all named-user/group and other access.
        Ok(())
    }
    fn at_id(&self, name: &str) -> Result<FileId> {
        let m = fstatat(&self.root, name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
        Ok(FileId {
            device: stat_device(m.st_dev),
            inode: m.st_ino,
        })
    }
    fn verify(&self, context: &Context) -> Result<()> {
        context.check()?;
        let m = fstatat(
            &self.parent,
            self.name.as_os_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )
        .map_err(io::Error::from)?;
        if (FileId {
            device: stat_device(m.st_dev),
            inode: m.st_ino,
        }) != self.root_id
            || FileId::from(&self.root.metadata()?) != self.root_id
        {
            return Err(Error::Invalid("store directory identity changed"));
        }
        Self::private_directory(&self.root, &self.path)?;
        Self::private_file(&self.lock, &self.path.join("store.lock"), 1)?;
        if self.at_id("store.lock")? != self.lock_id {
            return Err(Error::Invalid("store ownership lock changed"));
        }
        match self.authority {
            AuthorityState::Opening => {}
            AuthorityState::Unsealed => {
                if self.lock.metadata()?.len() != 0 {
                    return Err(Error::Invalid("unsealed authority witness changed"));
                }
            }
            AuthorityState::Sealed(witness) => {
                let expected: [u8; WITNESS_SIZE] = witness.into();
                let mut bytes = [0; WITNESS_SIZE];
                if self.lock.metadata()?.len() != WITNESS_SIZE as u64 {
                    return Err(Error::Invalid("original authority witness extent changed"));
                }
                self.lock.read_exact_at(&mut bytes, 0)?;
                if bytes != expected {
                    return Err(Error::Invalid("original authority witness changed"));
                }
            }
        }
        if let Some((owner, expected)) = &self.owner {
            Self::private_file(owner, &self.path.join("OWNER"), 1)?;
            if self.at_id("OWNER")? != *expected
                || FileId::from(&owner.metadata()?) != *expected
                || owner.metadata()?.len() != OWNER.len() as u64
            {
                return Err(Error::Invalid("store ownership marker changed"));
            }
            let mut bytes = [0; OWNER.len()];
            owner.read_exact_at(&mut bytes, 0)?;
            if bytes != OWNER {
                return Err(Error::Invalid("store ownership marker changed"));
            }
        }
        context.check()
    }
    fn namespace(root: &File) -> Result<()> {
        let mut dir = Dir::openat(
            root,
            ".",
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        let mut count = 0;
        for entry in dir.iter() {
            let entry = entry.map_err(io::Error::from)?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            count += 1;
            if count > 7
                || !matches!(
                    name,
                    b"OWNER"
                        | b"owner.pending"
                        | b"store.lock"
                        | b"authority.record"
                        | b"authority.pending"
                        | b"identity.record"
                        | b"identity.pending"
                )
            {
                return Err(Error::Invalid("unknown or excess store entry"));
            }
        }
        Ok(())
    }
    fn namespace_checked(&self, context: &Context) -> Result<()> {
        self.verify(context)?;
        Self::namespace(&self.root)?;
        Ok(())
    }
    fn owner(&mut self, context: &Context) -> Result<()> {
        match Self::open_file(&self.root, "OWNER", OFlag::O_RDONLY, 2) {
            Ok(mut file) => {
                let mut bytes = [0; 64];
                let count = file.read(&mut bytes)?;
                if &bytes[..count] != OWNER {
                    return Err(Error::Invalid("store ownership marker"));
                }
                if file.metadata()?.nlink() == 2 {
                    let pending = Self::open_file(&self.root, "owner.pending", OFlag::O_RDONLY, 2)?;
                    if FileId::from(&pending.metadata()?) != FileId::from(&file.metadata()?) {
                        return Err(Error::Invalid("ownership marker hard link"));
                    }
                    unlinkat(&self.root, "owner.pending", UnlinkatFlags::NoRemoveDir)
                        .map_err(io::Error::from)?;
                    self.root.sync_all()?;
                }
                Ok(())
            }
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                for purpose in [Purpose::Authority, Purpose::Identity] {
                    if self.present(purpose.names().0)? || self.present(purpose.names().1)? {
                        return Err(Error::Invalid("unowned material directory"));
                    }
                }
                self.verify(context)?;
                let mut file = match Self::open_file(
                    &self.root,
                    "owner.pending",
                    OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL,
                    1,
                ) {
                    Ok(file) => file,
                    Err(Error::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                        let mut file =
                            Self::open_file(&self.root, "owner.pending", OFlag::O_RDWR, 1)?;
                        let mut b = [0; 64];
                        let len = file.read(&mut b)?;
                        if !OWNER.starts_with(&b[..len]) {
                            return Err(Error::Invalid("unowned marker staging"));
                        }
                        file.set_len(0)?;
                        file.seek(SeekFrom::Start(0))?;
                        file
                    }
                    Err(error) => return Err(error),
                };
                file.write_all(OWNER)?;
                file.sync_all()?;
                self.verify(context)?;
                linkat(
                    &self.root,
                    "owner.pending",
                    &self.root,
                    "OWNER",
                    AtFlags::empty(),
                )
                .map_err(io::Error::from)?;
                unlinkat(&self.root, "owner.pending", UnlinkatFlags::NoRemoveDir)
                    .map_err(io::Error::from)?;
                self.root.sync_all()?;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
    fn recover_staging(&self, context: &Context) -> Result<()> {
        for purpose in [Purpose::Authority, Purpose::Identity] {
            self.verify(context)?;
            let (target, pending) = purpose.names();
            if !self.present(pending)? {
                continue;
            }
            let mut file = Self::open_file(&self.root, pending, OFlag::O_RDONLY, 2)?;
            Self::private_file(&file, &self.path.join(pending), 2)?;
            if purpose == Purpose::Authority && self.present(target)? {
                let committed = Self::open_file(&self.root, target, OFlag::O_RDONLY, 2)?;
                if FileId::from(&committed.metadata()?) != FileId::from(&file.metadata()?) {
                    return Err(Error::Invalid(
                        "unselected authority staging conflicts with committed identity",
                    ));
                }
                unlinkat(&self.root, pending, UnlinkatFlags::NoRemoveDir)
                    .map_err(io::Error::from)?;
                self.root.sync_all()?;
                continue;
            }
            if file.metadata()?.nlink() != 1 {
                return Err(Error::Invalid("uncommitted staging hard link"));
            }
            let size = usize::try_from(file.metadata()?.len())
                .map_err(|_| Error::Invalid("staging extent"))?;
            let mut header = [0; HEADER];
            let partial = if size < HEADER {
                file.read_exact(&mut header[..size])?;
                if size < 8 && !MAGIC.starts_with(&header[..size]) {
                    return Err(Error::Invalid("foreign staging prefix"));
                }
                if size >= 8 && &header[..8] != MAGIC {
                    return Err(Error::Invalid("foreign staging format"));
                }
                true
            } else {
                file.read_exact(&mut header)?;
                let (_, length) = Stamp::parse(&header, purpose)?;
                if length > self.max_payload {
                    return Err(Error::Invalid("staging admission"));
                }
                size < HEADER
                    .checked_add(length)
                    .ok_or(Error::Invalid("staging extent"))?
            };
            if partial {
                // Only this owned, unpublished, incomplete draft is removed. A committed
                // record is never rewritten or replaced by recovery.
                self.verify(context)?;
                unlinkat(&self.root, pending, UnlinkatFlags::NoRemoveDir)
                    .map_err(io::Error::from)?;
                self.root.sync_all()?;
            }
        }
        Ok(())
    }
    fn recover_authority_witness(&mut self, context: &Context) -> Result<()> {
        self.verify(context)?;
        let length = usize::try_from(self.lock.metadata()?.len())
            .map_err(|_| Error::Invalid("authority witness extent"))?;
        if length > WITNESS_SIZE {
            return Err(Error::Invalid("authority witness extent"));
        }
        let committed = self.snapshot(Purpose::Authority, false, context)?;
        let pending = self.snapshot(Purpose::Authority, true, context)?;
        if length == 0 {
            if committed.is_some()
                || self.present("identity.record")?
                || self.present("identity.pending")?
            {
                return Err(Error::Invalid("original authority witness missing"));
            }
            self.authority = AuthorityState::Unsealed;
            return self.verify(context);
        }
        let original = committed
            .or(pending)
            .ok_or(Error::Invalid(
                "original authority and complete draft missing",
            ))?
            .1;
        if pending.is_some_and(|(_, id)| id != original) {
            return Err(Error::Invalid(
                "authority draft conflicts with original witness",
            ));
        }
        let witness = AuthorityWitness(original);
        let expected: [u8; WITNESS_SIZE] = witness.into();
        let mut actual = [0; WITNESS_SIZE];
        self.lock.read_exact_at(&mut actual[..length], 0)?;
        if actual[..length] != expected[..length] {
            return Err(Error::Invalid(
                "original authority witness or prefix mismatch",
            ));
        }
        context.check()?;
        if length != WITNESS_SIZE {
            self.lock.write_all_at(&expected, 0)?;
        }
        self.lock.sync_all()?;
        self.authority = AuthorityState::Sealed(witness);
        self.verify(context)
    }

    fn seal_authority(&mut self, id: RecordId, context: &Context) -> Result<()> {
        self.verify(context)?;
        let witness = AuthorityWitness(id);
        match self.authority {
            AuthorityState::Opening => {
                return Err(Error::Invalid("authority witness not initialized"))
            }
            AuthorityState::Sealed(original) if original != witness => return Err(Error::Conflict),
            AuthorityState::Sealed(_) => {}
            AuthorityState::Unsealed => {
                let bytes: [u8; WITNESS_SIZE] = witness.into();
                context.check()?;
                self.lock.write_all_at(&bytes, 0)?;
                self.step(Step::WitnessWritten)?;
            }
        }
        self.lock.sync_all()?;
        self.authority = AuthorityState::Sealed(witness);
        self.step(Step::WitnessSynced)?;
        self.verify(context)
    }

    fn present(&self, name: &str) -> Result<bool> {
        match fstatat(&self.root, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(Errno::ENOENT) => Ok(false),
            Err(e) => Err(Error::Io(e.into())),
        }
    }

    fn file(&self, purpose: Purpose, pending: bool, context: &Context) -> Result<Option<File>> {
        self.namespace_checked(context)?;
        let names = purpose.names();
        let name = if pending { names.1 } else { names.0 };
        match Self::open_file(&self.root, name, OFlag::O_RDONLY, 1) {
            Ok(file) => {
                Self::private_file(&file, &self.path.join(name), 1)?;
                Ok(Some(file))
            }
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    pub(super) fn read_into<'a>(
        &self,
        purpose: Purpose,
        pending: bool,
        output: &'a mut [u8],
        context: &Context,
    ) -> Result<Option<Record<'a>>> {
        let Some(mut file) = self.file(purpose, pending, context)? else {
            return Ok(None);
        };
        let result = (|| -> Result<(Stamp, RecordId, usize)> {
            let size = usize::try_from(file.metadata()?.len())
                .map_err(|_| Error::Invalid("record size"))?;
            if size
                > HEADER
                    .checked_add(self.max_payload)
                    .ok_or(Error::Invalid("record bound"))?
            {
                return Err(Error::PemEncodedLimit);
            }
            if size < HEADER || output.len() <= size {
                return Err(Error::Invalid("record destination admission"));
            }
            let mut read = 0;
            while read <= size {
                context.check()?;
                let n = file.read(&mut output[read..=size])?;
                if n == 0 {
                    break;
                }
                read += n;
            }
            if read != size {
                return Err(Error::Invalid("record extent changed"));
            }
            let header: &[u8; HEADER] = output[..HEADER]
                .try_into()
                .map_err(|_| Error::Invalid("record header"))?;
            let (stamp, len) = Stamp::parse(header, purpose)?;
            let mut integrity = Sha256::new();
            integrity.update(&header[..128]);
            integrity.update(&output[HEADER..size]);
            if len != size - HEADER || integrity.finalize().as_slice() != &header[128..] {
                return Err(Error::Invalid("record digest or length"));
            }
            let id = RecordId(
                header[128..]
                    .try_into()
                    .map_err(|_| Error::Invalid("record digest"))?,
            );
            self.authority.admit(purpose, id)?;
            self.verify(context)?;
            Ok((stamp, id, size))
        })();
        match result {
            Ok((stamp, id, size)) => Ok(Some(Record {
                stamp,
                id,
                payload: &output[HEADER..size],
            })),
            Err(error) => {
                output.zeroize();
                Err(error)
            }
        }
    }
    fn snapshot(
        &self,
        purpose: Purpose,
        pending: bool,
        context: &Context,
    ) -> Result<Option<(Stamp, RecordId)>> {
        let Some(mut file) = self.file(purpose, pending, context)? else {
            return Ok(None);
        };
        let mut header = [0; HEADER];
        file.read_exact(&mut header)?;
        let (stamp, len) = Stamp::parse(&header, purpose)?;
        if len > self.max_payload
            || file.metadata()?.len()
                != u64::try_from(HEADER + len).map_err(|_| Error::Invalid("record size"))?
        {
            return Err(Error::Invalid("record extent"));
        }
        let mut payload = Sha256::new();
        payload.update(&header[..128]);
        let mut block = Zeroizing::new([0u8; 8192]);
        let mut remaining = len;
        while remaining != 0 {
            context.check()?;
            let n = file.read(&mut block[..remaining.min(8192)])?;
            if n == 0 {
                return Err(Error::Invalid("record truncated"));
            }
            payload.update(&block[..n]);
            remaining -= n;
        }
        let mut extra = [0];
        if file.read(&mut extra)? != 0 || payload.finalize().as_slice() != &header[128..] {
            return Err(Error::Invalid("record digest changed"));
        }
        let id = RecordId(
            header[128..]
                .try_into()
                .map_err(|_| Error::Invalid("record digest"))?,
        );
        self.authority.admit(purpose, id)?;
        self.verify(context)?;
        Ok(Some((stamp, id)))
    }

    pub(super) fn confirm_current(
        &self,
        purpose: Purpose,
        id: RecordId,
        context: &Context,
    ) -> Result<()> {
        self.verify(context)?;
        if self
            .snapshot(purpose, false, context)?
            .map(|(_, current)| current)
            != Some(id)
        {
            return Err(Error::Conflict);
        }
        self.root
            .sync_all()
            .map_err(|source| Error::CommitUncertain {
                id,
                source: Box::new(Error::Io(source)),
            })?;
        self.verify(context)
            .map_err(|source| Error::CommitUncertain {
                id,
                source: Box::new(source),
            })
    }

    pub(super) fn publish(
        &mut self,
        stamp: Stamp,
        payload: &[u8],
        context: &Context,
    ) -> Result<RecordId> {
        self.verify(context)?;
        if payload.is_empty() || payload.len() > self.max_payload {
            return Err(Error::Invalid("record payload admission"));
        }
        let header = stamp.header(payload)?;
        let id = RecordId(
            header[128..]
                .try_into()
                .map_err(|_| Error::Invalid("record digest"))?,
        );
        if let AuthorityState::Sealed(original) = self.authority {
            if stamp.purpose == Purpose::Authority && original.0 != id {
                return Err(Error::Conflict);
            }
        }
        let current = self.snapshot(stamp.purpose, false, context)?;
        if let Some((_, actual)) = current {
            if actual == id {
                self.root
                    .sync_all()
                    .map_err(|source| Error::CommitUncertain {
                        id,
                        source: Box::new(Error::Io(source)),
                    })?;
                return Ok(id);
            }
        }
        match stamp.purpose {
            Purpose::Authority => {
                if current.is_some() || stamp != Stamp::authority() {
                    return Err(Error::Conflict);
                }
            }
            Purpose::Identity => {
                let authority = self
                    .snapshot(Purpose::Authority, false, context)?
                    .ok_or(Error::Invalid("identity authority missing"))?
                    .1;
                let expected_generation = match current {
                    Some((old, _)) => old
                        .generation
                        .checked_add(1)
                        .ok_or(Error::Invalid("identity generation overflow"))?,
                    None => 1,
                };
                if stamp.authority != authority
                    || stamp.generation != expected_generation
                    || stamp.previous != current.map_or(RecordId::ZERO, |(_, id)| id)
                    || stamp.policy == RecordId::ZERO
                {
                    return Err(Error::Conflict);
                }
            }
        }
        let (target, pending) = stamp.purpose.names();
        if self.present(pending)? {
            let file = Self::open_file(&self.root, pending, OFlag::O_RDWR, 1)?;
            if stamp.purpose == Purpose::Authority && current.is_none() {
                // A complete earlier authority must be recovered with its exact bytes.
                let same = file.metadata()?.len()
                    == u64::try_from(HEADER + payload.len())
                        .map_err(|_| Error::Invalid("record size"))?;
                if !same {
                    return Err(Error::Invalid("existing authority draft requires recovery"));
                }
                let mut existing = file;
                let mut hash = Sha256::new();
                let mut block = Zeroizing::new([0; 8192]);
                loop {
                    let n = existing.read(&mut block[..])?;
                    if n == 0 {
                        break;
                    }
                    hash.update(&block[..n]);
                }
                let mut expected = Sha256::new();
                expected.update(header);
                expected.update(payload);
                if hash.finalize() != expected.finalize() {
                    return Err(Error::Invalid("existing authority draft differs"));
                }
            } else {
                unlinkat(&self.root, pending, UnlinkatFlags::NoRemoveDir)
                    .map_err(io::Error::from)?;
            }
        }
        let reusing = self.present(pending)?;
        let mut file = match Self::open_file(
            &self.root,
            pending,
            OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL,
            1,
        ) {
            Ok(file) => file,
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists => {
                Self::open_file(&self.root, pending, OFlag::O_RDWR, 1)?
            }
            Err(e) => return Err(e),
        };
        self.step(Step::Opened)?;
        context.check()?;
        if !reusing {
            file.write_all(&header)?;
            self.step(Step::HeaderWritten)?;
            file.write_all(payload)?;
            self.step(Step::PayloadWritten)?;
        }
        file.sync_all()?;
        self.step(Step::FileSynced)?;
        self.verify(context)?;
        if stamp.purpose == Purpose::Authority {
            self.seal_authority(id, context)?;
        }
        if self.snapshot(stamp.purpose, false, context)? != current {
            return Err(Error::Conflict);
        }
        self.step(Step::Admitted)?;
        context.check()?;
        let publish = match stamp.purpose {
            Purpose::Authority => linkat(&self.root, pending, &self.root, target, AtFlags::empty())
                .map_err(io::Error::from),
            Purpose::Identity => {
                renameat(&self.root, pending, &self.root, target).map_err(io::Error::from)
            }
        };
        publish?;
        let finish = (|| -> Result<()> {
            self.step(Step::Published)?;
            if stamp.purpose == Purpose::Authority {
                unlinkat(&self.root, pending, UnlinkatFlags::NoRemoveDir)
                    .map_err(io::Error::from)?;
            }
            self.root.sync_all()?;
            self.step(Step::DirectorySynced)?;
            self.verify(context)?;
            Ok(())
        })();
        finish.map_err(|source| Error::CommitUncertain {
            id,
            source: Box::new(source),
        })?;
        Ok(id)
    }
    fn step(&self, step: Step) -> Result<()> {
        #[cfg(test)]
        if self.crash == Some(step) {
            std::process::exit(77);
        }
        #[cfg(test)]
        if self.fault == Some(step) {
            return Err(Error::Io(io::Error::other(
                "injected private-store IO failure",
            )));
        }
        let _ = step;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn stat_device(value: nix::libc::dev_t) -> u64 {
    value as u64
}
#[cfg(not(target_os = "macos"))]
fn stat_device(value: nix::libc::dev_t) -> u64 {
    value
}

/// Read an original descriptor once; no filename is reopened by the crypto compiler.
pub(super) fn read_original<'a>(
    path: &Path,
    secret: bool,
    output: &'a mut [u8],
    maximum: usize,
    context: &Context,
) -> Result<&'a [u8]> {
    context.check()?;
    if path.as_os_str().len() > 4096 {
        return Err(Error::Invalid("original path bound"));
    }
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let parent_path = full.parent().ok_or(Error::Invalid("original parent"))?;
    let name = full
        .file_name()
        .ok_or(Error::Invalid("original final component"))?;
    let mut parent = File::open("/")?;
    for part in parent_path.components() {
        context.check()?;
        match part {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => parent = Store::directory(&parent, name, false, context)?,
            _ => return Err(Error::Invalid("original path escape")),
        }
    }
    if secret {
        Store::private_directory(&parent, parent_path)?;
    }
    let mut file = File::from(
        openat(
            &parent,
            name,
            OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?,
    );
    let before = file.metadata()?;
    if !before.is_file() || before.nlink() != 1 || before.permissions().mode() & 0o022 != 0 {
        return Err(Error::Invalid("original regular file admission"));
    }
    if secret {
        Store::private_file(&file, &full, 1)?;
    }
    let size = usize::try_from(before.len()).map_err(|_| Error::Invalid("original extent"))?;
    if size > maximum {
        return Err(Error::PemEncodedLimit);
    }
    if size == 0 || output.len() <= size {
        return Err(Error::Invalid("original bytes admission"));
    }
    let read = (|| -> Result<()> {
        let mut offset = 0;
        while offset <= size {
            context.check()?;
            let n = file.read(&mut output[offset..=size])?;
            if n == 0 {
                break;
            }
            offset += n;
        }
        let after = file.metadata()?;
        let located =
            fstatat(&parent, name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
        if offset != size
            || FileId::from(&before) != FileId::from(&after)
            || before.len() != after.len()
            || before.mtime() != after.mtime()
            || before.mtime_nsec() != after.mtime_nsec()
            || (FileId {
                device: stat_device(located.st_dev),
                inode: located.st_ino,
            }) != FileId::from(&before)
        {
            return Err(Error::Invalid("original identity or bytes changed"));
        }
        if secret {
            Store::private_file(&file, &full, 1)?;
        }
        context.check()
    })();
    if let Err(error) = read {
        output.zeroize();
        return Err(error);
    }
    Ok(&output[..size])
}

#[cfg(test)]
mod retirement_tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    #[test]
    fn retirement_unlocks_before_inherited_file_aliases_close(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().canonicalize()?.join("pki");
        let ctx = Context {
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: CancellationToken::new().into(),
            process: CancellationToken::new().into(),
        };
        let mut owner = Store::open(&path, 4096, &ctx)?;
        owner.publish(Stamp::authority(), b"original-authority", &ctx)?;
        let original = std::fs::read(path.join("authority.record"))?;
        let inherited = owner.lock.try_clone()?;
        assert!(matches!(Store::open(&path, 4096, &ctx), Err(Error::Busy)));
        owner.retire()?;
        let reopened = Store::open(&path, 4096, &ctx)?;
        assert_eq!(std::fs::read(path.join("authority.record"))?, original);
        let second_alias = reopened.lock.try_clone()?;
        assert!(matches!(Store::open(&path, 4096, &ctx), Err(Error::Busy)));
        drop(reopened);
        let _final_owner = Store::open(&path, 4096, &ctx)?;
        assert_eq!(std::fs::read(path.join("authority.record"))?, original);
        drop(second_alias);
        drop(inherited);
        Ok(())
    }
}
