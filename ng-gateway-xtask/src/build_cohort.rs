//! Publish Cargo images as an immutable, selected gateway build.

use crate::build_artifacts::{is_sha256, open_regular, read_options, BuildManifest, BuildOutput};
use anyhow::{bail, Context, Result};
use cap_fs_ext::DirExt;
use cap_std::{ambient_authority, fs::Dir};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs::{self, File, TryLockError},
    io::{ErrorKind, Read, Write},
    path::{Component, Path, PathBuf},
};
use tempfile::{Builder, NamedTempFile};

const STORE: &str = "ng-gateway-cohorts";
const OBJECTS: &str = "objects";
const CURRENT: &str = "CURRENT";
const MANIFEST_LIMIT: usize = 64 * 1024;

/// The only producer allowed to use one Cargo target root through build and capture.
pub(super) struct BuildPublication {
    target: PathBuf,
    store: Dir,
    _lock: File,
}

/// A verified cohort outside Cargo's mutable profile directory.
pub(super) struct PublishedBuild {
    /// Immutable directory containing the manifest and its payloads.
    pub(super) directory: PathBuf,
    /// The verified manifest for this exact object.
    pub(super) manifest: BuildManifest,
}

impl BuildPublication {
    /// Hold the producer lock before running Cargo, including for Cross builds.
    pub(super) fn begin(target: &Path) -> Result<Self> {
        fs::create_dir_all(target)?;
        let target = target.canonicalize()?;
        let root = Dir::open_ambient_dir(&target, ambient_authority())?;
        let store = child_dir(&root, Path::new(STORE), true)?;
        let mut options = read_options();
        options.write(true).create(true).truncate(false);
        let lock = open_regular(&store, ".build.lock", &options)?.into_std();
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => bail!("Another xtask build owns {}", target.display()),
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        Ok(Self {
            target,
            store,
            _lock: lock,
        })
    }

    /// Install the complete object before changing the selected identity.
    pub(super) fn publish(self, output: BuildOutput, bin_only: bool) -> Result<PublishedBuild> {
        let BuildOutput {
            directory,
            manifest,
            images,
        } = output;
        validate_variant(&manifest, bin_only)?;
        let profile = directory
            .strip_prefix(&self.target)
            .context("Completed build lies outside its locked Cargo target")?;
        let slot_path = slot_path(profile, bin_only);
        let slot = open_slot(&self.store, &slot_path, true)?;
        let objects = child_dir(&slot, Path::new(OBJECTS), true)?;
        let previous = selection(&slot)?;
        let bytes = serde_json::to_vec_pretty(&manifest)?;
        if bytes.len() > MANIFEST_LIMIT {
            bail!("Build cohort manifest exceeds its size limit");
        }
        let id = hex::encode(Sha256::digest(&bytes));
        let slot_base = self.target.join(STORE).join(slot_path);
        let directory = slot_base.join(OBJECTS).join(&id);
        match objects.open_dir_nofollow(&id) {
            Ok(object) => {
                read_object(&object, &id, bin_only)?;
                sync_directory(&object)?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let pending = Builder::new()
                    .prefix(".pending-")
                    .tempdir_in(slot_base.join(OBJECTS))?;
                let name = pending
                    .path()
                    .file_name()
                    .context("Missing staged cohort name")?;
                let stage = objects.open_dir_nofollow(name)?;
                let mut options = read_options();
                options.write(true).create_new(true);
                for (artifact, image) in manifest.artifacts.iter().zip(images) {
                    let mut file = open_regular(&stage, &artifact.filename, &options)?.into_std();
                    artifact.copy(image, &mut file)?;
                    seal_file(&file, 0o755)?;
                }
                let mut file = open_regular(&stage, BuildManifest::FILENAME, &options)?.into_std();
                file.write_all(&bytes)?;
                seal_file(&file, 0o644)?;
                drop(file);
                let stage_file = stage.into_std_file();
                #[cfg(unix)]
                stage_file.set_permissions(fs::Permissions::from_mode(0o755))?;
                #[cfg(unix)]
                stage_file.sync_all()?;
                drop(stage_file);
                objects.rename(name, &objects, &id)?;
            }
            Err(error) => return Err(error).context("Cannot open the build cohort object"),
        }
        sync_directory(&objects)?;
        if previous.as_deref() != Some(&id) {
            let mut pointer = NamedTempFile::with_prefix_in(".pending-current-", &slot_base)?;
            writeln!(pointer, "{id}")?;
            seal_file(pointer.as_file(), 0o644)?;
            let name = pointer
                .path()
                .file_name()
                .context("Missing staged selection name")?;
            slot.rename(name, &slot, CURRENT)?;
        }
        // A retry can validate and synchronize a previously visible selection without rewriting it.
        sync_directory(&slot).with_context(|| {
            format!("Build cohort {id} is selected but its persistence is uncertain")
        })?;
        Ok(PublishedBuild {
            directory,
            manifest,
        })
    }
}

impl PublishedBuild {
    /// Resolve selection once, then verify and return the immutable object.
    pub(super) fn current(
        target_dir: &Path,
        profile: &str,
        target: Option<&str>,
        bin_only: bool,
    ) -> Result<Self> {
        if !matches!(profile, "debug" | "release") {
            bail!("Supported build profiles are debug and release");
        }
        let mut relative = PathBuf::new();
        if let Some(target) = target {
            let mut parts = Path::new(target).components();
            if !matches!((parts.next(), parts.next()), (Some(Component::Normal(name)), None) if name == target)
            {
                bail!("Invalid build target: {target}");
            }
            relative.push(target);
        }
        relative.push(profile);
        let slot_path = slot_path(&relative, bin_only);
        let target = target_dir
            .canonicalize()
            .context("Missing build target directory; run cargo xtask build first")?;
        let root = Dir::open_ambient_dir(&target, ambient_authority())?;
        let store = root
            .open_dir_nofollow(STORE)
            .context("Missing build cohorts; run cargo xtask build first")?;
        let slot = open_slot(&store, &slot_path, false)?;
        let id =
            selection(&slot)?.context("No selected build cohort; run cargo xtask build first")?;
        let objects = slot.open_dir_nofollow(OBJECTS)?;
        let object = objects.open_dir_nofollow(&id)?;
        let manifest = read_object(&object, &id, bin_only)?;
        Ok(Self {
            directory: target.join(STORE).join(slot_path).join(OBJECTS).join(id),
            manifest,
        })
    }

    /// Offer an invocation-specific path to the caller without overwriting an earlier result.
    pub(super) fn write_path(&self, path: &Path) -> Result<()> {
        let value = self
            .directory
            .to_str()
            .context("Build cohort path is not Unicode")?;
        if value.contains(['\r', '\n']) {
            bail!("Build cohort path must fit on one line");
        }
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if parent.canonicalize()?.starts_with(&self.directory) {
            bail!("Build path receipt cannot be written into the immutable cohort");
        }
        let mut result = NamedTempFile::new_in(parent)?;
        writeln!(result, "{value}")?;
        result.as_file().sync_all()?;
        result.persist_noclobber(path).with_context(|| {
            format!(
                "Build cohort is published but its path could not be recorded at {}",
                path.display()
            )
        })?;
        Ok(())
    }
}

/// Keep full and host-only selection independent under Cargo's target/profile key.
fn slot_path(profile: &Path, bin_only: bool) -> PathBuf {
    profile.join(if bin_only { "bin-only" } else { "full" })
}

/// Resolve each store component without following symlinks.
fn open_slot(store: &Dir, path: &Path, create: bool) -> Result<Dir> {
    let mut directory = store.try_clone()?;
    for component in path.components() {
        let Component::Normal(name) = component else {
            bail!("Invalid cohort selection path: {}", path.display());
        };
        directory = child_dir(&directory, Path::new(name), create)?;
    }
    Ok(directory)
}

/// Create a missing owned directory without touching a previously published one.
fn child_dir(parent: &Dir, name: &Path, create: bool) -> Result<Dir> {
    match parent.open_dir_nofollow(name) {
        Ok(directory) => Ok(directory),
        Err(error) if create && error.kind() == ErrorKind::NotFound => {
            match parent.create_dir(name) {
                Ok(()) => sync_directory(parent)?,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            Ok(parent.open_dir_nofollow(name)?)
        }
        Err(error) => {
            Err(error).with_context(|| format!("Cannot open cohort directory {}", name.display()))
        }
    }
}

/// Read one bounded regular metadata file.
fn control_bytes(directory: &Dir, name: &str, limit: usize) -> Result<Vec<u8>> {
    let file = open_regular(directory, name, &read_options())?;
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        bail!("Build cohort metadata exceeds its size limit: {name}");
    }
    Ok(bytes)
}

/// Select only a complete cohort under this slot.
fn selection(slot: &Dir) -> Result<Option<String>> {
    match slot.symlink_metadata(CURRENT) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    let value = String::from_utf8(control_bytes(slot, CURRENT, 65)?)?;
    let id = value
        .strip_suffix('\n')
        .filter(|id| is_sha256(id))
        .context("Invalid build cohort selection")?;
    Ok(Some(id.to_owned()))
}

/// Verify manifest identity, kind and content from an opened immutable object.
fn read_object(object: &Dir, id: &str, bin_only: bool) -> Result<BuildManifest> {
    let bytes = control_bytes(object, BuildManifest::FILENAME, MANIFEST_LIMIT)?;
    if hex::encode(Sha256::digest(&bytes)) != id {
        bail!("Build cohort manifest does not match object {id}");
    }
    let manifest: BuildManifest = serde_json::from_slice(&bytes)?;
    manifest.validate()?;
    validate_variant(&manifest, bin_only)?;
    manifest.verify_payloads(object)?;
    Ok(manifest)
}

/// Refuse a manifest that cannot supply the requested build kind.
fn validate_variant(manifest: &BuildManifest, bin_only: bool) -> Result<()> {
    if (manifest.artifacts.len() == 1) != bin_only {
        bail!("Build cohort contains the wrong host/module selection");
    }
    Ok(())
}

/// Persist a newly staged file before its directory becomes visible.
fn seal_file(file: &File, mode: u32) -> Result<()> {
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    #[cfg(not(unix))]
    let _ = mode;
    file.sync_all()?;
    Ok(())
}

/// Flush directory entries where directory fsync is supported by std.
fn sync_directory(directory: &Dir) -> Result<()> {
    #[cfg(unix)]
    directory.try_clone()?.into_std_file().sync_all()?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}
