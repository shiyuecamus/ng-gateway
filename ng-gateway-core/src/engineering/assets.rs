//! Digest-addressed sources with file-before-catalog durability and owned GC.

use super::{input::Source, validator::Dialect};
use ng_gateway_domain::{
    domain::engineering::AssetInfo,
    error::engineering::EngineeringError,
    settings::{EngineeringAssetQuotaLimits, EngineeringSettings},
};
use ng_gateway_sdk::engineering::AssetDigest;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions, Permissions},
    io::{ErrorKind as StdErrorKind, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::Builder;

/// One installation owner protects quota accounting and startup orphan collection.
pub(super) struct Assets {
    /// Canonical private root; source filenames are derived only from typed digests.
    directory: PathBuf,
    /// Retained exclusive installation lock, released only with this owner.
    lock: File,
}

impl Assets {
    /// Acquire the unique store owner and reconcile only its bounded known file layout.
    pub fn open(
        settings: EngineeringSettings,
        catalog: &[AssetInfo],
    ) -> Result<Self, EngineeringError> {
        fs::create_dir_all(&settings.asset_dir)
            .map_err(|error| EngineeringError::io("create asset directory", error))?;
        #[cfg(unix)]
        fs::set_permissions(&settings.asset_dir, Permissions::from_mode(0o700))
            .map_err(|error| EngineeringError::io("protect asset directory", error))?;
        let directory = settings
            .asset_dir
            .canonicalize()
            .map_err(|error| EngineeringError::io("resolve asset directory", error))?;
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        options.mode(0o600);
        let lock = options
            .open(directory.join(".asset-owner.lock"))
            .map_err(|error| EngineeringError::io("open asset owner", error))?;
        lock.try_lock().map_err(|error| {
            EngineeringError::ValidatorUnavailable(format!(
                "engineering asset store already owned or unavailable: {error}"
            ))
        })?;
        let maximum_entries = settings
            .max_assets
            .max(catalog.len())
            .saturating_mul(2)
            .saturating_add(64);
        let assets = Self { directory, lock };
        assets.recover(catalog, maximum_entries)?;
        Ok(assets)
    }

    /// Borrow the private root for transient trusted schema include graphs.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Durably publish original bytes before the caller opens its catalog transaction.
    pub fn publish(&self, source: &Source) -> Result<(), EngineeringError> {
        let path = self.path(source.digest);
        if path
            .try_exists()
            .map_err(|error| EngineeringError::io("inspect existing source", error))?
        {
            self.verify_checked(source.digest, source.original.len() as u64, &mut || Ok(()))?;
            return self.sync_directory();
        }
        let mut staging = Builder::new()
            .prefix("asset-staging-")
            .tempfile_in(&self.directory)
            .map_err(|error| EngineeringError::io("create source staging file", error))?;
        staging
            .write_all(&source.original)
            .map_err(|error| EngineeringError::io("write source bytes", error))?;
        staging
            .as_file()
            .sync_all()
            .map_err(|error| EngineeringError::io("sync source bytes", error))?;
        match staging.persist_noclobber(&path) {
            Ok(file) => drop(file),
            Err(error) => {
                return Err(EngineeringError::io(
                    "publish immutable source",
                    error.error,
                ))
            }
        }
        self.sync_directory()
    }

    /// Read original bytes only after exact length and SHA-256 verification.
    pub fn read(&self, info: &AssetInfo) -> Result<Vec<u8>, EngineeringError> {
        self.read_checked(info.digest, info.size_bytes)
    }

    /// Source-referencing jobs hash bounded chunks rather than allocate every attachment.
    pub fn verify(
        &self,
        info: &AssetInfo,
        checkpoint: &mut dyn FnMut() -> Result<(), EngineeringError>,
    ) -> Result<(), EngineeringError> {
        self.verify_checked(info.digest, info.size_bytes, checkpoint)
    }

    /// Remove a failed-publication orphan while preserving an existing catalog reference.
    pub fn remove_orphan(&self, digest: AssetDigest) -> Result<(), EngineeringError> {
        match fs::remove_file(self.path(digest)) {
            Ok(()) => self.sync_directory(),
            Err(error) if error.kind() == StdErrorKind::NotFound => Ok(()),
            Err(error) => Err(EngineeringError::io("remove source orphan", error)),
        }
    }

    /// Bound recovery by catalog count, validate references, then reclaim known orphans.
    fn recover(
        &self,
        catalog: &[AssetInfo],
        maximum_entries: usize,
    ) -> Result<(), EngineeringError> {
        let known: BTreeSet<_> = catalog.iter().map(|info| info.digest).collect();
        for info in catalog {
            if info.size_bytes > EngineeringAssetQuotaLimits::MAX_INPUT_BYTES as u64 {
                return Err(EngineeringError::Integrity(
                    "catalog source exceeds its input budget",
                ));
            }
            let metadata = fs::symlink_metadata(self.path(info.digest))
                .map_err(|error| EngineeringError::io("verify catalog source", error))?;
            if !metadata.is_file() || metadata.len() != info.size_bytes {
                return Err(EngineeringError::Integrity(
                    "catalog references absent or changed source bytes",
                ));
            }
        }
        for (index, entry) in fs::read_dir(&self.directory)
            .map_err(|error| EngineeringError::io("scan source directory", error))?
            .enumerate()
        {
            if index >= maximum_entries {
                return Err(EngineeringError::Capacity(
                    "asset recovery directory entries",
                ));
            }
            let entry = entry
                .map_err(|error| EngineeringError::io("read source directory entry", error))?;
            let name = entry.file_name();
            let name = name.to_str().ok_or(EngineeringError::Integrity(
                "unexpected non-UTF-8 asset filename",
            ))?;
            if name == ".asset-owner.lock" {
                continue;
            }
            let digest = name
                .strip_suffix(".source")
                .and_then(|name| name.parse::<AssetDigest>().ok());
            if digest.is_some_and(|digest| known.contains(&digest)) {
                continue;
            }
            if digest.is_some() || name.starts_with("asset-staging-") {
                fs::remove_file(entry.path())
                    .map_err(|error| EngineeringError::io("collect source orphan", error))?;
            } else if name.starts_with("schemas-boot-") {
                let kind = entry
                    .file_type()
                    .map_err(|error| EngineeringError::io("inspect schema orphan", error))?;
                if kind.is_dir() {
                    self.collect_schema_orphan(&entry.path())?;
                } else {
                    fs::remove_file(entry.path())
                        .map_err(|error| EngineeringError::io("collect schema link", error))?;
                }
            } else {
                return Err(EngineeringError::Integrity(
                    "unexpected entry in private engineering directory",
                ));
            }
        }
        self.sync_directory()
    }

    /// Reclaim only the same fixed schema layout that the actual validator materializes.
    fn collect_schema_orphan(&self, root: &Path) -> Result<(), EngineeringError> {
        for (index, profile) in fs::read_dir(root)
            .map_err(|error| EngineeringError::io("scan schema orphan", error))?
            .enumerate()
        {
            if index >= Dialect::ALL.len() {
                return Err(EngineeringError::Integrity(
                    "schema orphan has too many profiles",
                ));
            }
            let profile = profile
                .map_err(|error| EngineeringError::io("read schema orphan profile", error))?;
            let name = profile.file_name();
            let dialect = Dialect::try_from(name.to_str().ok_or(EngineeringError::Integrity(
                "schema orphan profile name is not UTF-8",
            ))?)?;
            if !profile
                .file_type()
                .map_err(|error| EngineeringError::io("inspect schema orphan profile", error))?
                .is_dir()
            {
                return Err(EngineeringError::Integrity(
                    "schema orphan has an unexpected profile entry",
                ));
            }
            for (file_index, file) in fs::read_dir(profile.path())
                .map_err(|error| EngineeringError::io("scan schema orphan files", error))?
                .enumerate()
            {
                if file_index >= dialect.max_files() {
                    return Err(EngineeringError::Integrity(
                        "schema orphan exceeds its file budget",
                    ));
                }
                let file =
                    file.map_err(|error| EngineeringError::io("read schema orphan file", error))?;
                if !file
                    .file_name()
                    .to_str()
                    .is_some_and(|name| dialect.permits_file(name))
                {
                    return Err(EngineeringError::Integrity(
                        "schema orphan contains an unexpected file",
                    ));
                }
                if !file
                    .file_type()
                    .map_err(|error| EngineeringError::io("inspect schema orphan file", error))?
                    .is_file()
                {
                    return Err(EngineeringError::Integrity(
                        "schema orphan contains a non-file",
                    ));
                }
                fs::remove_file(file.path())
                    .map_err(|error| EngineeringError::io("collect schema orphan file", error))?;
            }
            fs::remove_dir(profile.path())
                .map_err(|error| EngineeringError::io("collect schema orphan profile", error))?;
        }
        fs::remove_dir(root)
            .map_err(|error| EngineeringError::io("collect schema orphan root", error))
    }

    /// Hash names never carry client filenames or path separators.
    fn path(&self, digest: AssetDigest) -> PathBuf {
        self.directory.join(format!("{digest}.source"))
    }

    /// Detect corruption before returning any private original bytes to a caller.
    fn read_checked(&self, digest: AssetDigest, length: u64) -> Result<Vec<u8>, EngineeringError> {
        let file = self.checked_file(digest, length)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(length as usize)
            .map_err(|_| EngineeringError::Capacity("original source allocation"))?;
        file.take(length + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| EngineeringError::io("read original source", error))?;
        if bytes.len() as u64 != length
            || AssetDigest::from(<[u8; 32]>::from(Sha256::digest(&bytes))) != digest
        {
            return Err(EngineeringError::Integrity(
                "source SHA-256 differs from catalog",
            ));
        }
        Ok(bytes)
    }

    /// Exact length and a byte cap fence both truncation and concurrent file growth.
    fn verify_checked(
        &self,
        digest: AssetDigest,
        length: u64,
        checkpoint: &mut dyn FnMut() -> Result<(), EngineeringError>,
    ) -> Result<(), EngineeringError> {
        checkpoint()?;
        let mut file = self.checked_file(digest, length)?.take(length + 1);
        let mut buffer = [0; 64 * 1024];
        let mut observed = 0_u64;
        let mut hash = Sha256::new();
        loop {
            checkpoint()?;
            let count = file
                .read(&mut buffer)
                .map_err(|error| EngineeringError::io("verify original source", error))?;
            if count == 0 {
                break;
            }
            observed += count as u64;
            hash.update(&buffer[..count]);
        }
        if observed != length || AssetDigest::from(<[u8; 32]>::from(hash.finalize())) != digest {
            return Err(EngineeringError::Integrity(
                "source SHA-256 differs from catalog",
            ));
        }
        checkpoint()?;
        Ok(())
    }

    /// Validate a regular original file before bounded read or verification.
    fn checked_file(&self, digest: AssetDigest, length: u64) -> Result<File, EngineeringError> {
        if length == 0 || length > EngineeringAssetQuotaLimits::MAX_INPUT_BYTES as u64 {
            return Err(EngineeringError::Integrity(
                "source length is outside its stored budget",
            ));
        }
        let file = File::open(self.path(digest))
            .map_err(|error| EngineeringError::io("open original source", error))?;
        let metadata = file
            .metadata()
            .map_err(|error| EngineeringError::io("inspect original source", error))?;
        if !metadata.is_file() || metadata.len() != length {
            return Err(EngineeringError::Integrity(
                "source length differs from catalog",
            ));
        }
        Ok(file)
    }

    /// Sync the retained directory owner rather than claiming rename implies persistence.
    fn sync_directory(&self) -> Result<(), EngineeringError> {
        File::open(&self.directory)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| EngineeringError::io("sync asset directory", error))
    }
}

impl Drop for Assets {
    fn drop(&mut self) {
        if let Err(error) = self.lock.unlock() {
            tracing::error!(%error, "Engineering asset owner unlock failed");
        }
    }
}
