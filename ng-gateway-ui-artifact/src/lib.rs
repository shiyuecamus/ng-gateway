//! Immutable, content-identified public UI trees for build-time producers and consumers.
#![forbid(unsafe_code)]

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
#[cfg(unix)]
use cap_std::fs::OpenOptionsExt;
use cap_std::{
    ambient_authority,
    fs::{Dir, File as CapFile, OpenOptions as CapOpenOptions},
};
use ng_gateway_ui_manifest::{
    UiContentHash, UiManifestDecoder, UiManifestEntry, UiManifestError, UiManifestHeader,
    UiManifestLimits, UiTreeAccumulator, UiTreeId, UiTreeSummary, HEADER_LINE_BYTES, STORE_OWNER,
};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    path::Component,
    path::{Path, PathBuf},
};
use thiserror::Error;

/// Host-side resource policy shared by staging and complete verification.
#[derive(Clone, Copy, Debug)]
pub struct UiBuildLimits {
    /// Includes files and directories visited, including excluded hidden entries.
    pub max_entries: usize,
    /// Maximum bytes in one regular public file.
    pub max_asset_bytes: u64,
    /// Maximum aggregate public content bytes.
    pub max_content_bytes: u64,
    /// Maximum UTF-8 relative key bytes.
    pub max_path_bytes: usize,
    /// Maximum directory nesting below the configured root.
    pub max_depth: usize,
    /// Maximum complete encoded manifest bytes.
    pub max_manifest_bytes: usize,
}

impl Default for UiBuildLimits {
    fn default() -> Self {
        Self {
            max_entries: 20_000,
            max_asset_bytes: 32 * 1024 * 1024,
            max_content_bytes: 256 * 1024 * 1024,
            max_path_bytes: 1024,
            max_depth: 32,
            max_manifest_bytes: 32 * 1024 * 1024,
        }
    }
}

impl UiBuildLimits {
    /// Read the documented build policy without changing runtime gateway configuration.
    pub fn from_environment() -> Result<Self, UiArtifactError> {
        let defaults = Self::default();
        let read = |key: &'static str, fallback: u64| -> Result<u64, UiArtifactError> {
            match env::var(key) {
                Ok(value) => value
                    .parse()
                    .map_err(|_| UiArtifactError::InvalidLimit(key)),
                Err(env::VarError::NotPresent) => Ok(fallback),
                Err(env::VarError::NotUnicode(_)) => Err(UiArtifactError::InvalidLimit(key)),
            }
        };
        let policy = Self {
            max_entries: usize::try_from(read(
                "NG_UI_BUILD_MAX_ENTRIES",
                defaults.max_entries as u64,
            )?)
            .map_err(|_| UiArtifactError::InvalidLimit("NG_UI_BUILD_MAX_ENTRIES"))?,
            max_asset_bytes: read("NG_UI_BUILD_MAX_ASSET_BYTES", defaults.max_asset_bytes)?,
            max_content_bytes: read("NG_UI_BUILD_MAX_CONTENT_BYTES", defaults.max_content_bytes)?,
            max_path_bytes: usize::try_from(read(
                "NG_UI_BUILD_MAX_PATH_BYTES",
                defaults.max_path_bytes as u64,
            )?)
            .map_err(|_| UiArtifactError::InvalidLimit("NG_UI_BUILD_MAX_PATH_BYTES"))?,
            max_depth: usize::try_from(read("NG_UI_BUILD_MAX_DEPTH", defaults.max_depth as u64)?)
                .map_err(|_| UiArtifactError::InvalidLimit("NG_UI_BUILD_MAX_DEPTH"))?,
            max_manifest_bytes: usize::try_from(read(
                "NG_UI_BUILD_MAX_MANIFEST_BYTES",
                defaults.max_manifest_bytes as u64,
            )?)
            .map_err(|_| UiArtifactError::InvalidLimit("NG_UI_BUILD_MAX_MANIFEST_BYTES"))?,
        };
        policy.validate()?;
        Ok(policy)
    }

    fn validate(self) -> Result<(), UiArtifactError> {
        UiManifestLimits::from(self)
            .validate()
            .map_err(|_| UiArtifactError::InvalidLimit("UI build policy"))
    }
}

/// Failures retain native causes and never admit a partial public tree.
#[derive(Debug, Error)]
pub enum UiArtifactError {
    /// A native filesystem operation failed.
    #[error("UI artifact I/O failed: {0}")]
    Io(#[from] io::Error),
    /// A named policy value is malformed or contradictory.
    #[error("invalid UI build limit: {0}")]
    InvalidLimit(&'static str),
    /// The shared bounded format or content identity validation failed.
    #[error("UI manifest validation failed: {0}")]
    Manifest(#[from] UiManifestError),
    /// A trusted manifest encoder encountered an original writer error.
    #[error("UI manifest serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
    /// Fallible bounded host workspace allocation failed.
    #[error("UI manifest workspace allocation failed: {0}")]
    Allocation(#[from] std::collections::TryReserveError),
    /// The publication pointer has no canonical identity.
    #[error("UI CURRENT must contain exactly one lowercase 64-hex identity")]
    InvalidPointer,
    /// A path or object violates the public artifact contract.
    #[error("invalid UI artifact {path:?}: {reason}")]
    Invalid { path: PathBuf, reason: &'static str },
    /// A declared work or content bound denied the operation.
    #[error("UI {resource} exceeds {limit}")]
    Limit { resource: &'static str, limit: u64 },
    /// Another publisher owns the store.
    #[error("UI artifact store has an active publisher")]
    Busy,
    /// The sealed bytes do not match their content identity.
    #[error("immutable UI object {0} does not match its content identity")]
    Corrupt(UiTreeId),
    /// Selection is visible but its final directory synchronization failed.
    #[error("UI selection {id} is visible but durability is uncertain: {source}")]
    CommitUncertain {
        /// The visible selection; retry verifies and synchronizes it again.
        id: UiTreeId,
        /// Original failure after the atomic pointer replacement.
        #[source]
        source: io::Error,
    },
}

/// A completely verified immutable input directory, suitable for a compile-time macro.
#[derive(Debug)]
pub struct UiArtifact {
    /// Canonical framed identity, not a path hash or timestamp.
    pub id: UiTreeId,
    /// Absolute immutable object directory.
    pub directory: PathBuf,
    /// Complete regular public file count.
    pub files: usize,
    /// Complete original public content bytes.
    pub content_bytes: u64,
}

/// Append-only objects with a single atomically published selection pointer.
pub struct UiArtifactStore {
    root: PathBuf,
    limits: UiBuildLimits,
}

#[derive(Clone, Copy)]
enum TreeScope {
    Input,
    Sealed,
}

struct FileRecord {
    path: String,
    length: u64,
    digest: [u8; 32],
}

impl UiArtifactStore {
    /// Construct the publication authority; no filesystem access happens here.
    pub fn new(root: PathBuf, limits: UiBuildLimits) -> Result<Self, UiArtifactError> {
        limits.validate()?;
        Ok(Self { root, limits })
    }

    /// Publish a complete source snapshot from a quiescent producer output.
    ///
    /// Failures before selection preserve the previous pointer. A failure after
    /// replacement returns `CommitUncertain`; retry verifies and synchronizes
    /// the selected object again without rewriting its immutable bytes.
    pub fn publish(&self, input: &Path) -> Result<UiArtifact, UiArtifactError> {
        if fs::symlink_metadata(input)?.file_type().is_symlink() {
            return Err(UiArtifactError::invalid(
                input,
                "source root must not be a symlink",
            ));
        }
        let source_path = fs::canonicalize(input)?;
        let parent = self
            .root
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let target =
            fs::canonicalize(parent)?.join(self.root.file_name().ok_or_else(|| {
                UiArtifactError::invalid(&self.root, "store needs a directory name")
            })?);
        if target.starts_with(&source_path) || source_path.starts_with(&target) {
            return Err(UiArtifactError::invalid(
                &self.root,
                "source and store must not overlap",
            ));
        }
        self.initialize()?;
        let root = self.validate_store()?;
        let mut options = Self::read_options();
        options.write(true).create(true).truncate(false);
        let lock = Self::open_regular(&root, Path::new(".publish.lock"), &options)?;
        let lock = lock.into_std();
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(UiArtifactError::Busy),
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        let previous = self.pointer()?;
        // Candidates live outside watched source parents. A no-op publication
        // must not create entries in the store or invalidate a Cargo input root.
        let candidate = tempfile::tempdir()?;
        let source = Self::open_directory(&source_path)?;
        let records = self.capture(&source, TreeScope::Input, Some(candidate.path()))?;
        let id = records.summary.id;
        let destination = self.root.join("objects").join(id.to_string());
        if !destination.try_exists()? {
            let local = tempfile::Builder::new()
                .prefix(".pending-")
                .tempdir_in(self.root.join("objects"))?;
            for record in &records.records {
                let output = local.path().join(&record.path);
                if let Some(parent) = output.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(candidate.path().join(&record.path), &output)?;
                File::open(&output)?.sync_all()?;
            }
            let pending = Self::open_directory(local.path())?;
            self.sync_tree(&pending, 0, &mut 0)?;
            fs::rename(local.path(), &destination)?;
            #[cfg(test)]
            faults::check(faults::Point::ObjectInstalled)?;
        }
        self.publish_manifest(&records)?;
        let verified = self.object(id)?;
        // Re-sync existing objects too: an earlier process may have returned
        // CommitUncertain after making exactly this identity visible.
        let object = root.open_dir_nofollow(format!("objects/{id}"))?;
        self.sync_tree(&object, 0, &mut 0)?;
        Self::sync_directory(&root.open_dir_nofollow("objects")?)?;
        Self::sync_directory(&root.open_dir_nofollow("manifests")?)?;
        if previous != Some(id) {
            let mut pointer = tempfile::NamedTempFile::new_in(&self.root)?;
            writeln!(pointer, "{id}")?;
            pointer.as_file().sync_all()?;
            pointer
                .persist(self.root.join("CURRENT"))
                .map_err(|error| error.error)?;
        }
        #[cfg(test)]
        let completion = faults::check(faults::Point::SelectionReplaced)
            .and_then(|()| Self::sync_directory(&root));
        #[cfg(not(test))]
        let completion = Self::sync_directory(&root);
        completion.map_err(|source| UiArtifactError::CommitUncertain { id, source })?;
        Ok(verified)
    }

    /// Resolve once and verify the complete selected object before compilation.
    pub fn current(&self) -> Result<Option<UiArtifact>, UiArtifactError> {
        match fs::symlink_metadata(&self.root) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        self.validate_store()?;
        self.pointer()?.map(|id| self.object(id)).transpose()
    }

    fn initialize(&self) -> Result<(), UiArtifactError> {
        match fs::symlink_metadata(&self.root) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(&self.root)?,
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        let root = Self::open_directory(&self.root)?;
        match root.symlink_metadata("OWNER") {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if root.entries()?.next().is_some() {
                    return Err(UiArtifactError::invalid(
                        &self.root,
                        "refusing to adopt an unowned nonempty directory",
                    ));
                }
            }
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        let mut options = Self::read_options();
        options.write(true).create_new(true);
        match root.open_with("OWNER", &options) {
            Ok(mut file) => {
                file.write_all(STORE_OWNER)?;
                file.sync_all()?;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        match root.symlink_metadata("objects") {
            Err(error) if error.kind() == io::ErrorKind::NotFound => root.create_dir("objects")?,
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        match root.symlink_metadata("manifests") {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                root.create_dir("manifests")?
            }
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        Self::sync_directory(&self.validate_store()?)?;
        let parent = self
            .root
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        Self::sync_directory(&Self::open_directory(parent)?)?;
        Ok(())
    }

    fn validate_store(&self) -> Result<Dir, UiArtifactError> {
        for path in [
            &self.root,
            &self.root.join("objects"),
            &self.root.join("manifests"),
        ] {
            let metadata = fs::symlink_metadata(path)?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(UiArtifactError::invalid(
                    path,
                    "store directory is not a physical directory",
                ));
            }
        }
        let root = Self::open_directory(&self.root)?;
        let (owner, count) = Self::read_control::<{ STORE_OWNER.len() + 1 }>(&root, "OWNER")?;
        if &owner[..count] != STORE_OWNER {
            return Err(UiArtifactError::invalid(
                &self.root.join("OWNER"),
                "store ownership marker differs",
            ));
        }
        root.open_dir_nofollow("objects")?;
        root.open_dir_nofollow("manifests")?;
        Ok(root)
    }

    fn pointer(&self) -> Result<Option<UiTreeId>, UiArtifactError> {
        let root = self.validate_store()?;
        let result = Self::read_control::<66>(&root, "CURRENT");
        let (value, count) = match result {
            Ok(value) => value,
            Err(UiArtifactError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None)
            }
            Err(error) => return Err(error),
        };
        if count > 65 {
            return Err(UiArtifactError::InvalidPointer);
        }
        let value =
            std::str::from_utf8(&value[..count]).map_err(|_| UiArtifactError::InvalidPointer)?;
        value
            .strip_suffix('\n')
            .unwrap_or(value)
            .parse::<UiTreeId>()
            .map(Some)
            .map_err(|_| UiArtifactError::InvalidPointer)
    }

    fn read_options() -> CapOpenOptions {
        let mut options = CapOpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        // A regular entry can be replaced with a FIFO before open. Inspect the
        // opened descriptor without waiting for a peer that will never arrive.
        #[cfg(unix)]
        options.custom_flags(libc::O_NONBLOCK);
        options
    }

    fn open_directory(path: &Path) -> Result<Dir, UiArtifactError> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let Some(name) = path.file_name() else {
            if path.components().all(|part| {
                matches!(
                    part,
                    Component::RootDir | Component::Prefix(_) | Component::CurDir
                )
            }) && !path.as_os_str().is_empty()
            {
                return Ok(Dir::open_ambient_dir(path, ambient_authority())?);
            }
            return Err(UiArtifactError::invalid(
                path,
                "directory needs a final component",
            ));
        };
        Ok(Dir::open_ambient_dir(parent, ambient_authority())?.open_dir_nofollow(name)?)
    }

    fn open_regular(
        root: &Dir,
        path: &Path,
        options: &CapOpenOptions,
    ) -> Result<CapFile, UiArtifactError> {
        let mut directory = root.try_clone()?;
        let mut components = path.components().peekable();
        while let Some(component) = components.next() {
            let Component::Normal(name) = component else {
                return Err(UiArtifactError::invalid(
                    path,
                    "file key must remain relative",
                ));
            };
            if components.peek().is_some() {
                directory = directory.open_dir_nofollow(name)?;
            } else {
                let file = directory.open_with(name, options)?;
                if !file.metadata()?.is_file() {
                    return Err(UiArtifactError::invalid(
                        path,
                        "opened entry is not a regular file",
                    ));
                }
                return Ok(file);
            }
        }
        Err(UiArtifactError::invalid(path, "file key is empty"))
    }

    fn read_control<const N: usize>(
        root: &Dir,
        name: &str,
    ) -> Result<([u8; N], usize), UiArtifactError> {
        let mut file = Self::open_regular(root, Path::new(name), &Self::read_options())?;
        let mut bytes = [0; N];
        let mut count = 0;
        while count < N {
            let read = file.read(&mut bytes[count..])?;
            if read == 0 {
                break;
            }
            count += read;
        }
        Ok((bytes, count))
    }

    fn sync_tree(
        &self,
        directory: &Dir,
        depth: usize,
        count: &mut usize,
    ) -> Result<(), UiArtifactError> {
        if depth > self.limits.max_depth {
            return Err(UiArtifactError::Limit {
                resource: "directory depth",
                limit: self.limits.max_depth as u64,
            });
        }
        for entry in directory.entries()? {
            let entry = entry?;
            *count = count
                .checked_add(1)
                .filter(|n| *n <= self.limits.max_entries)
                .ok_or(UiArtifactError::Limit {
                    resource: "tree entries",
                    limit: self.limits.max_entries as u64,
                })?;
            let name = entry.file_name();
            if entry.file_type()?.is_dir() {
                self.sync_tree(&directory.open_dir_nofollow(&name)?, depth + 1, count)?;
            } else {
                Self::open_regular(directory, Path::new(&name), &Self::read_options())?
                    .sync_all()?;
            }
        }
        Self::sync_directory(directory)?;
        Ok(())
    }

    fn sync_directory(directory: &Dir) -> io::Result<()> {
        // Reopen the retained directory with a descriptor that supports syncing.
        #[cfg(unix)]
        {
            directory.open(".")?.sync_all()
        }
        #[cfg(not(unix))]
        {
            directory.try_clone()?.into_std_file().sync_all()
        }
    }

    /// Completely verify an immutable object independently of CURRENT.
    ///
    /// A build keeps its original identity even if another publisher selects
    /// a later generation before the compiler reads the embedded files.
    pub fn object(&self, id: UiTreeId) -> Result<UiArtifact, UiArtifactError> {
        self.validate_store()?;
        let directory = self.root.join("objects").join(id.to_string());
        if fs::symlink_metadata(&directory)?.file_type().is_symlink() {
            return Err(UiArtifactError::invalid(&directory, "object is a symlink"));
        }
        let root = Self::open_directory(&directory)?;
        let records = self.capture(&root, TreeScope::Sealed, None)?;
        if records.summary.id != id {
            return Err(UiArtifactError::Corrupt(id));
        }
        self.verify_manifest(&records)?;
        let content_bytes = records.summary.bytes;
        Ok(UiArtifact {
            id,
            directory: fs::canonicalize(directory)?,
            files: records.records.len(),
            content_bytes,
        })
    }

    fn verify_manifest(&self, expected: &CapturedTree) -> Result<(), UiArtifactError> {
        let root = self.validate_store()?;
        let name = format!("manifests/{}.jsonl", expected.summary.id);
        let file = Self::open_regular(&root, Path::new(&name), &Self::read_options())?;
        let before = file.metadata()?;
        if before.len() > self.limits.max_manifest_bytes as u64 {
            return Err(UiArtifactError::Limit {
                resource: "manifest bytes",
                limit: self.limits.max_manifest_bytes as u64,
            });
        }
        let limits = UiManifestLimits::from(self.limits);
        let mut input = ManifestReader::new(
            BufReader::with_capacity(64 * 1024, file),
            limits.entry_line_bytes()?,
        )?;
        let mut decoder =
            UiManifestDecoder::new(input.line(HEADER_LINE_BYTES)?, expected.summary.id, limits)?;
        if decoder.header() != UiManifestHeader::from(expected.summary) {
            return Err(UiManifestError::IdentityMismatch.into());
        }
        for record in &expected.records {
            let actual = decoder.entry(input.line(limits.entry_line_bytes()?)?)?;
            if actual != UiManifestEntry::from(record) {
                return Err(UiManifestError::IdentityMismatch.into());
            }
        }
        if !input.line(limits.entry_line_bytes()?)?.is_empty() {
            return Err(UiManifestError::Count.into());
        }
        if decoder.finish()? != expected.summary {
            return Err(UiManifestError::IdentityMismatch.into());
        }
        let after = input.reader.get_ref().metadata()?;
        if before.len() != after.len() || before.modified()? != after.modified()? {
            return Err(UiArtifactError::invalid(
                Path::new(&name),
                "manifest changed during verification",
            ));
        }
        Ok(())
    }

    fn publish_manifest(&self, tree: &CapturedTree) -> Result<(), UiArtifactError> {
        let destination = self
            .root
            .join("manifests")
            .join(format!("{}.jsonl", tree.summary.id));
        match fs::symlink_metadata(&destination) {
            Ok(_) => {
                self.verify_manifest(tree)?;
                #[cfg(test)]
                faults::check(faults::Point::ManifestResync)?;
                let root = self.validate_store()?;
                let name = format!("manifests/{}.jsonl", tree.summary.id);
                Self::open_regular(&root, Path::new(&name), &Self::read_options())?.sync_all()?;
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut count = ManifestCounter {
            written: 0,
            limit: self.limits.max_manifest_bytes,
            exceeded: false,
        };
        let result = tree.encode(&mut count);
        if count.exceeded {
            return Err(UiArtifactError::Limit {
                resource: "manifest bytes",
                limit: self.limits.max_manifest_bytes as u64,
            });
        }
        result?;
        let mut temporary = tempfile::NamedTempFile::new_in(self.root.join("manifests"))?;
        {
            let mut output = BufWriter::with_capacity(64 * 1024, temporary.as_file_mut());
            tree.encode(&mut output)?;
            output.flush()?;
        }
        temporary.as_file().sync_all()?;
        temporary
            .persist_noclobber(destination)
            .map_err(|error| error.error)?;
        #[cfg(test)]
        faults::check(faults::Point::ManifestInstalled)?;
        Self::sync_directory(&Self::open_directory(&self.root.join("manifests"))?)?;
        Ok(())
    }

    fn capture(
        &self,
        root: &Dir,
        scope: TreeScope,
        output: Option<&Path>,
    ) -> Result<CapturedTree, UiArtifactError> {
        let mut paths = Vec::new();
        let mut entries = 0;
        self.collect(root, "", 0, scope, &mut entries, &mut paths)?;
        paths.sort_unstable();
        if !paths.iter().any(|path| path == "index.html") {
            return Err(UiArtifactError::invalid(
                Path::new("index.html"),
                "complete public tree requires index.html",
            ));
        }
        let mut records = Vec::new();
        let mut total = 0_u64;
        for path in paths {
            let mut file = Self::open_regular(root, Path::new(&path), &Self::read_options())?;
            let before = file.metadata()?;
            if !before.is_file() {
                return Err(UiArtifactError::invalid(
                    Path::new(&path),
                    "entry changed to a nonregular file",
                ));
            }
            if before.len() > self.limits.max_asset_bytes {
                return Err(UiArtifactError::Limit {
                    resource: "asset bytes",
                    limit: self.limits.max_asset_bytes,
                });
            }
            total = total
                .checked_add(before.len())
                .filter(|n| *n <= self.limits.max_content_bytes)
                .ok_or(UiArtifactError::Limit {
                    resource: "content bytes",
                    limit: self.limits.max_content_bytes,
                })?;
            let mut destination = if let Some(output) = output {
                let path = output.join(&path);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                Some(OpenOptions::new().write(true).create_new(true).open(path)?)
            } else {
                None
            };
            let mut hasher = Sha256::new();
            let mut actual = 0_u64;
            let mut buffer = [0_u8; 64 * 1024];
            loop {
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                actual = actual
                    .checked_add(count as u64)
                    .filter(|n| *n <= before.len())
                    .ok_or_else(|| {
                        UiArtifactError::invalid(Path::new(&path), "file grew during snapshot")
                    })?;
                hasher.update(&buffer[..count]);
                if let Some(output) = &mut destination {
                    output.write_all(&buffer[..count])?;
                }
            }
            let after = file.metadata()?;
            if actual != before.len()
                || after.len() != before.len()
                || before.modified()? != after.modified()?
            {
                return Err(UiArtifactError::invalid(
                    Path::new(&path),
                    "file changed during snapshot",
                ));
            }
            if let Some(output) = destination {
                output.sync_all()?;
            }
            records.push(FileRecord {
                path,
                length: actual,
                digest: hasher.finalize().into(),
            });
        }
        CapturedTree::try_from(records)
    }

    fn collect(
        &self,
        directory: &Dir,
        prefix: &str,
        depth: usize,
        scope: TreeScope,
        entries: &mut usize,
        paths: &mut Vec<String>,
    ) -> Result<(), UiArtifactError> {
        if depth > self.limits.max_depth {
            return Err(UiArtifactError::Limit {
                resource: "directory depth",
                limit: self.limits.max_depth as u64,
            });
        }
        for entry in directory.entries()? {
            let entry = entry?;
            *entries = entries
                .checked_add(1)
                .filter(|n| *n <= self.limits.max_entries)
                .ok_or(UiArtifactError::Limit {
                    resource: "tree entries",
                    limit: self.limits.max_entries as u64,
                })?;
            let name = entry.file_name().into_string().map_err(|_| {
                UiArtifactError::invalid(Path::new(prefix), "entry name is not UTF-8")
            })?;
            if name.starts_with('.') {
                if matches!(scope, TreeScope::Input) {
                    continue;
                }
                return Err(UiArtifactError::invalid(
                    Path::new(&name),
                    "hidden entries are forbidden in a sealed object",
                ));
            }
            if name.contains(['\\', '/', ':']) || name.chars().any(char::is_control) {
                return Err(UiArtifactError::invalid(
                    Path::new(&name),
                    "invalid public path component",
                ));
            }
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if path.len() > self.limits.max_path_bytes {
                return Err(UiArtifactError::Limit {
                    resource: "path bytes",
                    limit: self.limits.max_path_bytes as u64,
                });
            }
            UiManifestLimits::from(self.limits).validate_path(&path)?;
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                return Err(UiArtifactError::invalid(
                    Path::new(&path),
                    "symlinks are forbidden",
                ));
            }
            if kind.is_dir() {
                self.collect(
                    &directory.open_dir_nofollow(entry.file_name())?,
                    &path,
                    depth + 1,
                    scope,
                    entries,
                    paths,
                )?;
            } else if kind.is_file() {
                paths.push(path);
            } else {
                return Err(UiArtifactError::invalid(
                    Path::new(&path),
                    "nonregular entry is forbidden",
                ));
            }
        }
        Ok(())
    }
}

impl UiArtifactError {
    fn invalid(path: &Path, reason: &'static str) -> Self {
        Self::Invalid {
            path: path.to_path_buf(),
            reason,
        }
    }
}

impl From<UiBuildLimits> for UiManifestLimits {
    fn from(policy: UiBuildLimits) -> Self {
        Self {
            max_files: policy.max_entries,
            max_asset_bytes: policy.max_asset_bytes,
            max_content_bytes: policy.max_content_bytes,
            max_path_bytes: policy.max_path_bytes,
            max_depth: policy.max_depth,
            max_manifest_bytes: policy.max_manifest_bytes,
        }
    }
}

impl<'a> From<&'a FileRecord> for UiManifestEntry<'a> {
    fn from(record: &'a FileRecord) -> Self {
        Self {
            path: &record.path,
            bytes: record.length,
            sha256: UiContentHash::from(record.digest),
        }
    }
}

struct CapturedTree {
    records: Vec<FileRecord>,
    summary: UiTreeSummary,
}

impl TryFrom<Vec<FileRecord>> for CapturedTree {
    type Error = UiArtifactError;
    fn try_from(records: Vec<FileRecord>) -> Result<Self, Self::Error> {
        let mut identity = UiTreeAccumulator::default();
        for record in &records {
            identity.push(UiManifestEntry::from(record))?;
        }
        Ok(Self {
            records,
            summary: identity.finish(),
        })
    }
}

impl CapturedTree {
    fn encode<W: Write>(&self, writer: &mut W) -> Result<(), UiArtifactError> {
        serde_json::to_writer(&mut *writer, &UiManifestHeader::from(self.summary))?;
        writer.write_all(b"\n")?;
        for record in &self.records {
            serde_json::to_writer(&mut *writer, &UiManifestEntry::from(record))?;
            writer.write_all(b"\n")?;
        }
        Ok(())
    }
}

struct ManifestCounter {
    written: usize,
    limit: usize,
    exceeded: bool,
}
impl Write for ManifestCounter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self
            .written
            .checked_add(bytes.len())
            .filter(|n| *n <= self.limit)
        {
            Some(total) => {
                self.written = total;
                Ok(bytes.len())
            }
            None => {
                self.exceeded = true;
                Err(io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    "UI manifest encoded bytes limit",
                ))
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ManifestReader<R> {
    reader: R,
    buffer: Vec<u8>,
}
impl<R: BufRead> ManifestReader<R> {
    fn new(reader: R, maximum: usize) -> Result<Self, UiArtifactError> {
        let capacity = maximum.checked_add(1).ok_or(UiManifestError::Overflow)?;
        let mut buffer = Vec::new();
        buffer.try_reserve_exact(capacity)?;
        Ok(Self { reader, buffer })
    }
    fn line(&mut self, maximum: usize) -> Result<&[u8], UiArtifactError> {
        self.buffer.clear();
        let limit = u64::try_from(maximum.checked_add(1).ok_or(UiManifestError::Overflow)?)
            .map_err(|_| UiManifestError::Overflow)?;
        Read::by_ref(&mut self.reader)
            .take(limit)
            .read_until(b'\n', &mut self.buffer)?;
        if self.buffer.len() > maximum {
            return Err(UiManifestError::Limit("record bytes").into());
        }
        Ok(&self.buffer)
    }
}

#[cfg(test)]
mod faults {
    use std::{cell::Cell, io};

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum Point {
        ObjectInstalled,
        ManifestInstalled,
        ManifestResync,
        SelectionReplaced,
    }
    thread_local! { static NEXT: Cell<Option<Point>> = const { Cell::new(None) }; }

    pub(super) fn inject(point: Point) {
        NEXT.set(Some(point));
    }

    pub(super) fn check(point: Point) -> io::Result<()> {
        if NEXT.get() == Some(point) {
            NEXT.set(None);
            return Err(io::Error::other(
                "injected publication synchronization failure",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/unit/artifact.rs"]
mod artifact_tests;
