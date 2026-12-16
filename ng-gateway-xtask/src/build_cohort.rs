//! Publish Cargo images as an immutable, selected gateway build.

use crate::{
    build_artifacts::{is_sha256, open_regular, read_options, BuildManifest, BuildOutput},
    package::native::Target,
    verify::evidence::decode,
};
use anyhow::{bail, ensure, Context, Result as AnyhowResult};
use cap_fs_ext::DirExt;
use cap_std::{
    ambient_authority,
    fs::{Dir, MetadataExt},
};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::BTreeSet,
    fs::{self, File, Permissions, TryLockError},
    io::{self, ErrorKind as StdErrorKind, Read, Write},
    path::{Component, Path, PathBuf},
};
use tempfile::{Builder, NamedTempFile};

const STORE: &str = "ng-gateway-cohorts";
const OBJECTS: &str = "objects";
const CURRENT: &str = "CURRENT";
const MANIFEST_LIMIT: usize = 64 * 1024;

/// Keep the product and each independent native test on one serialized SDK build context.
pub(super) fn sdk_context(
    packages: &[String],
    profile: &str,
    args: &[String],
    ui_tree: Option<&str>,
) -> AnyhowResult<String> {
    ensure!(
        !packages.is_empty()
            && packages.windows(2).all(|pair| pair[0] < pair[1])
            && packages.iter().any(|name| name == "ng-gateway-bin"),
        "Invalid native cohort selection"
    );
    Ok(serde_json::to_string(&serde_json::json!({
        "schema":1,"packages":packages,"profile":profile,"cargo_args":args,"ui_tree":ui_tree
    }))?)
}

/// Each payload has an independent immutable selection within a Cargo profile.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CohortKind {
    Full,
    Host,
    SdkReference,
}

impl CohortKind {
    pub(super) const fn from_flags(host_only: bool, sdk_reference: bool) -> Self {
        if sdk_reference {
            Self::SdkReference
        } else if host_only {
            Self::Host
        } else {
            Self::Full
        }
    }

    fn directory(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Host => "bin-only",
            Self::SdkReference => "sdk-reference",
        }
    }

    fn validate(self, manifest: &BuildManifest) -> AnyhowResult<()> {
        let matches = match self {
            Self::Full => manifest.artifacts.len() > 1,
            Self::Host => manifest.artifacts.len() == 1,
            Self::SdkReference => sdk_reference_images(manifest),
        };
        if !matches {
            bail!(
                "Build cohort contains the wrong host/module selection for {}",
                self.directory()
            );
        }
        Ok(())
    }
}

fn sdk_reference_images(manifest: &BuildManifest) -> bool {
    manifest.artifacts.len() == 3
        && manifest
            .host_filename()
            .is_ok_and(|name| name == "ng-gateway-bin")
        && [".so", ".dylib"].into_iter().any(|suffix| {
            ["libng_driver_modbus", "libng_plugin_thingsboard"]
                .into_iter()
                .all(|stem| {
                    manifest
                        .artifacts
                        .iter()
                        .any(|artifact| artifact.filename.strip_suffix(suffix) == Some(stem))
                })
        })
}

/// The only producer allowed to use one Cargo target root through build and capture.
pub(super) struct BuildPublication {
    target: PathBuf,
    store: Dir,
    lock: File,
}

/// A verified cohort outside Cargo's mutable profile directory.
pub(super) struct PublishedBuild {
    /// Immutable directory containing the manifest and its payloads.
    pub(super) directory: PathBuf,
    /// The verified manifest for this exact object.
    pub(super) manifest: BuildManifest,
}

/// An immutable release slot selected by this invocation, independent of CURRENT.
pub(super) struct PackageCohort {
    pub(super) directory: Dir,
    pub(super) manifest: BuildManifest,
    pub(super) raw: Vec<u8>,
    objects: Dir,
    id: String,
}

impl PackageCohort {
    /// Resolve each component from Cargo's allowed root, with no symlink traversal.
    pub(super) fn open(
        target_root: &Path,
        source: &Path,
        target: Target,
        kind: CohortKind,
    ) -> AnyhowResult<Self> {
        ensure!(
            kind != CohortKind::Host,
            "Host-only builds cannot be packaged"
        );
        let root = target_root.canonicalize()?;
        let id = source
            .file_name()
            .and_then(|v| v.to_str())
            .filter(|v| is_sha256(v))
            .context("Missing immutable object id")?;
        let native = Path::new("release").join(kind.directory()).join(OBJECTS);
        let explicit = Path::new(target.triple()).join(&native);
        let slot = if source == root.join(STORE).join(&explicit).join(id) {
            explicit
        } else {
            ensure!(
                target.native() && source == root.join(STORE).join(&native).join(id),
                "Wrong package target, profile, or build slot"
            );
            native
        };
        let base = Dir::open_ambient_dir(&root, ambient_authority())?;
        let store = base.open_dir_nofollow(STORE)?;
        let objects = open_slot(&store, &slot, false)?;
        let directory = objects.open_dir_nofollow(id)?;
        let (manifest, raw) = read_manifest(&directory, id, kind)?;
        let origin = manifest
            .package
            .as_ref()
            .context("Missing locked package handoff")?;
        let expected = (slot.starts_with(target.triple())).then(|| target.triple());
        ensure!(
            origin.target.as_deref() == expected,
            "Build selection disagrees with object slot"
        );
        let pinned = Self {
            directory,
            manifest,
            raw,
            objects,
            id: id.to_owned(),
        };
        pinned.verify_selection()?;
        Ok(pinned)
    }

    /// Require the same open object and the exact original set, even after copying.
    pub(super) fn verify_selection(&self) -> AnyhowResult<()> {
        let before = self.directory.dir_metadata()?;
        let after = self.objects.open_dir_nofollow(&self.id)?.dir_metadata()?;
        ensure!(
            (before.dev(), before.ino()) == (after.dev(), after.ino())
                && control_bytes(&self.directory, BuildManifest::FILENAME, MANIFEST_LIMIT)?
                    == self.raw,
            "Selected cohort was replaced"
        );
        let mut names: BTreeSet<_> = self
            .manifest
            .artifacts
            .iter()
            .map(|r| r.filename.as_str())
            .collect();
        names.insert(BuildManifest::FILENAME);
        for member in self.directory.entries()? {
            let entry = member?;
            let file = entry.file_name();
            let name = file.to_str().context("Invalid cohort filename")?;
            ensure!(
                entry.file_type()?.is_file() && names.remove(name),
                "Unexpected or redirected cohort member: {name}"
            );
        }
        ensure!(names.is_empty(), "Missing cohort members: {names:?}");
        Ok(())
    }
}

impl BuildPublication {
    /// Hold the producer lock before running Cargo, including for Cross builds.
    pub(super) fn begin(target: &Path) -> AnyhowResult<Self> {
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
            lock,
        })
    }

    /// Install the complete object before changing the selected identity.
    pub(super) fn publish(
        self,
        output: BuildOutput,
        kind: CohortKind,
    ) -> AnyhowResult<PublishedBuild> {
        let BuildOutput {
            directory,
            manifest,
            images,
            embedded_ui: _,
        } = output;
        kind.validate(&manifest)?;
        let profile = directory
            .strip_prefix(&self.target)
            .context("Completed build lies outside its locked Cargo target")?;
        let slot_path = profile.join(kind.directory());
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
                read_object(&object, &id, kind)?;
                sync_directory(&object)?;
            }
            Err(error) if error.kind() == StdErrorKind::NotFound => {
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
                    artifact.copy(
                        image,
                        &mut file,
                        manifest
                            .package
                            .as_ref()
                            .map(|_| manifest.build_id.as_str()),
                    )?;
                    seal_file(&file, 0o755)?;
                }
                let mut file = open_regular(&stage, BuildManifest::FILENAME, &options)?.into_std();
                file.write_all(&bytes)?;
                seal_file(&file, 0o644)?;
                drop(file);
                #[cfg(unix)]
                {
                    let stage_file = stage
                        .open(".")
                        .context("Cannot reopen the staged build cohort directory")?
                        .into_std();
                    seal_file(&stage_file, 0o755)
                        .context("Cannot seal the staged build cohort directory")?;
                }
                drop(stage);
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

impl Drop for BuildPublication {
    /// Release the writer lease when publication ends, even if a spawned process
    /// still holds a duplicate of the open file description.
    fn drop(&mut self) {
        if let Err(error) = self.lock.unlock() {
            // Destructors cannot return diagnostics, and writing one must not unwind.
            drop(writeln!(
                io::stderr().lock(),
                "Failed to release the build publication lock for {} ({error})",
                self.target.display()
            ));
        }
    }
}

impl PublishedBuild {
    /// Resolve selection once, then verify and return the immutable object.
    pub(super) fn current(
        target_dir: &Path,
        profile: &str,
        target: Option<&str>,
        kind: CohortKind,
    ) -> AnyhowResult<Self> {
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
        let slot_path = relative.join(kind.directory());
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
        let manifest = read_object(&object, &id, kind)?;
        Ok(Self {
            directory: target.join(STORE).join(slot_path).join(OBJECTS).join(id),
            manifest,
        })
    }

    /// Offer an invocation-specific path to the caller without overwriting an earlier result.
    pub(super) fn write_path(&self, path: &Path) -> AnyhowResult<()> {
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

/// Resolve each store component without following symlinks.
fn open_slot(store: &Dir, path: &Path, create: bool) -> AnyhowResult<Dir> {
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
fn child_dir(parent: &Dir, name: &Path, create: bool) -> AnyhowResult<Dir> {
    match parent.open_dir_nofollow(name) {
        Ok(directory) => Ok(directory),
        Err(error) if create && error.kind() == StdErrorKind::NotFound => {
            match parent.create_dir(name) {
                Ok(()) => sync_directory(parent)?,
                Err(error) if error.kind() == StdErrorKind::AlreadyExists => {}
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
fn control_bytes(directory: &Dir, name: &str, limit: usize) -> AnyhowResult<Vec<u8>> {
    let file = open_regular(directory, name, &read_options())?;
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        bail!("Build cohort metadata exceeds its size limit: {name}");
    }
    Ok(bytes)
}

/// Select only a complete cohort under this slot.
fn selection(slot: &Dir) -> AnyhowResult<Option<String>> {
    match slot.symlink_metadata(CURRENT) {
        Err(error) if error.kind() == StdErrorKind::NotFound => return Ok(None),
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
fn read_object(object: &Dir, id: &str, kind: CohortKind) -> AnyhowResult<BuildManifest> {
    let (manifest, _) = read_manifest(object, id, kind)?;
    manifest.verify_payloads(object)?;
    Ok(manifest)
}

/// Authenticate the original manifest before any manifest-supplied paths are opened.
fn read_manifest(
    object: &Dir,
    id: &str,
    kind: CohortKind,
) -> AnyhowResult<(BuildManifest, Vec<u8>)> {
    let bytes = control_bytes(object, BuildManifest::FILENAME, MANIFEST_LIMIT)?;
    if hex::encode(Sha256::digest(&bytes)) != id {
        bail!("Build cohort manifest does not match object {id}");
    }
    let manifest: BuildManifest = decode(bytes.as_slice())?;
    manifest.validate()?;
    kind.validate(&manifest)?;
    Ok((manifest, bytes))
}

/// Persist a newly staged file before its directory becomes visible.
fn seal_file(file: &File, mode: u32) -> AnyhowResult<()> {
    #[cfg(unix)]
    file.set_permissions(Permissions::from_mode(mode))?;
    #[cfg(not(unix))]
    let _ = mode;
    file.sync_all()?;
    Ok(())
}

/// Flush directory entries through the retained capability.
fn sync_directory(directory: &Dir) -> AnyhowResult<()> {
    #[cfg(unix)]
    directory.open(".")?.sync_all()?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::{BuildManifest, BuildOutput, BuildPublication, CohortKind, PublishedBuild};
    use crate::build_artifacts::ArtifactReceipt;
    use anyhow::{Context, Result as AnyhowResult};
    use cap_std::{ambient_authority, fs::Dir};
    use std::{ffi::OsStr, fs};

    /// A duplicated OS handle must not extend the lifetime of a retired publisher.
    #[test]
    fn retires_publication_lock_despite_duplicated_handle() -> AnyhowResult<()> {
        let target = tempfile::tempdir()?;
        let publisher = BuildPublication::begin(target.path())?;
        let inherited = publisher.lock.try_clone()?;
        let conflict = BuildPublication::begin(target.path())
            .err()
            .context("An active publisher admitted a second writer")?;
        assert!(conflict.to_string().contains("Another xtask build owns"));
        drop(publisher);
        let successor = BuildPublication::begin(target.path())?;
        drop(inherited);
        assert!(BuildPublication::begin(target.path()).is_err());
        drop(successor);
        Ok(())
    }

    /// Only the two published reference module roles may enter this payload.
    #[test]
    fn sdk_reference_selects_modbus_and_thingsboard() -> AnyhowResult<()> {
        let receipt = |name: &str| ArtifactReceipt {
            filename: name.into(),
            sha256: "a".repeat(64),
        };
        let mut manifest = BuildManifest {
            package: None,
            build_id: "b".repeat(64),
            artifacts: vec![
                receipt("ng-gateway-bin"),
                receipt("libng_driver_modbus.so"),
                receipt("libng_plugin_thingsboard.so"),
            ],
        };
        CohortKind::SdkReference.validate(&manifest)?;
        assert!(CohortKind::Host.validate(&manifest).is_err());
        manifest.artifacts[1] = receipt("libng_driver_dnp3.so");
        assert!(CohortKind::SdkReference.validate(&manifest).is_err());
        manifest.artifacts[1] = receipt("libng_driver_modbus.dylib");
        assert!(CohortKind::SdkReference.validate(&manifest).is_err());
        Ok(())
    }

    #[test]
    fn publishes_sdk_reference_cohort() -> AnyhowResult<()> {
        let workspace = tempfile::tempdir()?;
        let target = workspace.path().canonicalize()?;
        let release = target.join("release");
        fs::create_dir(&release)?;
        let inputs = Dir::open_ambient_dir(&release, ambient_authority())?;
        let names = [
            "ng-gateway-bin",
            "libng_driver_modbus.so",
            "libng_plugin_thingsboard.so",
        ];
        for name in names {
            fs::write(release.join(name), name.as_bytes())?;
        }
        let publish = || -> AnyhowResult<PublishedBuild> {
            let captured = names
                .iter()
                .map(|name| ArtifactReceipt::capture(&inputs, OsStr::new(name)))
                .collect::<AnyhowResult<Vec<_>>>()?;
            let (artifacts, images) = captured.into_iter().unzip();
            BuildPublication::begin(&target)?.publish(
                BuildOutput {
                    embedded_ui: false,
                    directory: release.clone(),
                    manifest: BuildManifest {
                        package: None,
                        build_id: "a".repeat(64),
                        artifacts,
                    },
                    images,
                },
                CohortKind::SdkReference,
            )
        };

        let initial = publish()?;
        let selected = PublishedBuild::current(&target, "release", None, CohortKind::SdkReference)?;
        assert_eq!(selected.directory, initial.directory);
        for name in names {
            assert_eq!(fs::read(selected.directory.join(name))?, name.as_bytes());
        }
        assert_eq!(publish()?.directory, initial.directory);
        Ok(())
    }
}
