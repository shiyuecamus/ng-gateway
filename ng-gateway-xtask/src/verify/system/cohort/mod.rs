//! Build one host and all native modules in a temporary Cargo product directory.
use super::{DRIVERS, PLUGINS};
use crate::{
    build_artifacts::BuildManifest,
    build_cohort::{sdk_context, CohortKind, PublishedBuild},
    discover_packages,
    package::{
        native::{ImageKind, Target},
        stage::Kind,
    },
    sdk::contract,
    verify::{
        abi::digest,
        execution::{build_jobs, storage::CargoRoots, CommandSpec, RunContext},
        receipts,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

/// A hash does not assign a role. Match the original ordered manifest, the
/// validated platform loader and each independently opened installed file.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Opened {
    device: u64,
    inode: u64,
    length: u64,
    sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::verify) struct Proof {
    platform: String,
    pub(in crate::verify) manifest: BuildManifest,
    files: BTreeMap<String, Opened>,
}

impl Proof {
    pub(in crate::verify) fn verify(
        &self,
        root: &Path,
        files: &BTreeMap<String, String>,
        build: &str,
        ui: Option<&str>,
    ) -> AnyhowResult<()> {
        let target = Target::host()?;
        let manifest = &self.manifest;
        manifest.validate()?;
        let names = if let Some(tree) = ui {
            let expected = Kind::Full.files(manifest, target)?;
            let package = manifest
                .package
                .as_ref()
                .context("Missing selected package")?;
            ensure!(
                package.target.is_none()
                    && package.ui_tree == tree
                    && package.cargo_lock_sha256 == digest(&root.join("Cargo.lock"))?
                    && package.gateway_version
                        == crate::package::version::GatewayVersion::declared(root)?
                    && package.sdk_version == contract::Contract::read(root)?.version,
                "Different native build inputs"
            );
            expected
        } else {
            ensure!(
                manifest.package.is_none(),
                "Selected package has no registered UI owner"
            );
            Kind::Full.members(target)?.0
        };
        let checksum = hex::encode(Sha256::digest(serde_json::to_vec_pretty(manifest)?));
        ensure!(
            self.platform == target.triple()
                && manifest.build_id == build
                && manifest.artifacts.len() == names.len()
                && self.files.len() == names.len()
                && files.len() == names.len() + 1
                && files.get(BuildManifest::FILENAME) == Some(&checksum),
            "Different native manifest, target or membership"
        );
        let mut opened = BTreeSet::new();
        let host = manifest.host_filename()?;
        for item in &manifest.artifacts {
            let file = &item.filename;
            let actual = self
                .files
                .get(file)
                .context("Missing independent native file")?;
            ensure!(
                names.contains_key(file)
                    && files.get(file) == Some(&item.sha256)
                    && item.sha256 == actual.sha256
                    && actual.inode > 0
                    && actual.length >= 64
                    && opened.insert((actual.device, actual.inode))
                    && actual.sha256 != checksum
                    && (file == host || files.get(host) != Some(&actual.sha256)),
                "Unbound, hard-linked or foreign native product {file}"
            );
        }
        Ok(())
    }
}

pub(in crate::verify) fn review(
    root: &Path,
    record: &Value,
    build: &Value,
    ui: Option<&str>,
) -> AnyhowResult<()> {
    let proof = Proof::deserialize(&record["native_manifest"])?;
    let files = BTreeMap::deserialize(&record["cohort"])?;
    proof.verify(
        root,
        &files,
        build.as_str().context("No native build identity")?,
        ui,
    )
}

pub(in crate::verify) struct Native {
    pub(in crate::verify) proof: Proof,
    pub(in crate::verify) directory: PathBuf,
    pub(in crate::verify) files: BTreeMap<String, String>,
    pub(in crate::verify) context: String,
    pub(in crate::verify) build_id: String,
}

impl Native {
    pub(in crate::verify) fn build(
        root: &Path,
        cache: &Path,
        dir: &Path,
        ui: Option<(&Path, &str)>,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        fs::create_dir(dir)?;
        // The collection and browser jobs select the same immutable published package.
        // Standalone IEC controls own temporary products and keep only compiler intermediates.
        let products = if ui.is_some() {
            ensure!(
                cache == root.join("target") && cache.canonicalize()? == cache,
                "Unexpected shared native cache"
            );
            cache.to_owned()
        } else {
            let out = dir.join("products");
            fs::create_dir(&out)?;
            out
        };
        let receipt = dir.join("cohort");
        let mut command = CommandSpec::new(
            &env::current_exe()?.canonicalize()?,
            root,
            Duration::from_secs(1800),
        )?;
        command.inherit(&[
            "HOME",
            "RUSTUP_HOME",
            "RUSTUP_TOOLCHAIN",
            "CARGO_HOME",
            "CARGO_NET_OFFLINE",
            "PKG_CONFIG_PATH",
            "PKG_CONFIG_LIBDIR",
            "PROTOC",
            "CC",
            "CXX",
            "CFLAGS",
            "CXXFLAGS",
            "AR",
            "SDKROOT",
            "LDFLAGS",
        ]);
        if ui.is_some() {
            command.command().env("CARGO_TARGET_DIR", &products);
        } else {
            CargoRoots::select(products.clone(), cache.to_owned())?.configure(&mut command);
        }
        let empty = dir.join("ui-disabled");
        let store = ui.map_or(empty.as_path(), |pair| pair.0);
        command
            .command()
            .env("CARGO_BUILD_JOBS", build_jobs())
            .args([
                "build",
                "--profile",
                "release",
                "--without-ui",
                "--no-deploy",
                "--ui-out-dir",
            ])
            .arg(store)
            .arg("--cohort-path-file")
            .arg(&receipt)
            .args(["--", "--locked"]);
        let result = command.run(run, &dir.join("native"), &[])?;
        receipts::terminal(
            &dir.join("build-terminal.json"),
            &serde_json::to_value(&result)?,
        )?;
        result.require_success()?;
        let publication = PublishedBuild::current(&products, "release", None, CohortKind::Full)?;
        let recorded = fs::read_to_string(receipt)?;
        ensure!(
            recorded.trim_end()
                == publication
                    .directory
                    .to_str()
                    .context("Invalid native path")?,
            "Another native build replaced the selected cohort"
        );
        Self::inspect(root, publication, ui.map(|(_, id)| id))
    }

    pub(in crate::verify) fn current(root: &Path, ui_tree: &str) -> AnyhowResult<Self> {
        let published =
            PublishedBuild::current(&root.join("target"), "release", None, CohortKind::Full)?;
        let package = published
            .manifest
            .package
            .as_ref()
            .context("Missing published qualification identity")?;
        ensure!(
            package.cargo_lock_sha256 == digest(&root.join("Cargo.lock"))?
                && package.target.is_none(),
            "Mismatched native platform or lock"
        );
        Self::inspect(root, published, Some(ui_tree))
    }

    fn inspect(
        root: &Path,
        publication: PublishedBuild,
        selected_ui: Option<&str>,
    ) -> AnyhowResult<Self> {
        let mut packages = discover_packages(&root.join("ng-gateway-southward"))?;
        packages.extend(discover_packages(&root.join("ng-gateway-northward"))?);
        packages.push("ng-gateway-bin".to_owned());
        packages.sort();
        let manifest = publication.manifest;
        ensure!(
            packages.len() == 1 + DRIVERS.len() + PLUGINS.len()
                && manifest.package.as_ref().map(|p| p.ui_tree.as_str()) == selected_ui
                && manifest
                    .package
                    .as_ref()
                    .is_none_or(|p| p.packages == packages),
            "Different native package or UI selection"
        );
        let mut files = manifest
            .artifacts
            .iter()
            .map(|item| (item.filename.clone(), item.sha256.clone()))
            .collect::<BTreeMap<_, _>>();
        ensure!(
            files.len() == packages.len(),
            "Incomplete native product set"
        );
        files.insert(
            BuildManifest::FILENAME.into(),
            digest(&publication.directory.join(BuildManifest::FILENAME))?,
        );
        let target = Target::host()?;
        let mut opened = BTreeMap::new();
        for item in &manifest.artifacts {
            let path = publication.directory.join(&item.filename);
            ensure!(
                path.canonicalize()? == path && path.is_file(),
                "Redirected native image"
            );
            let mut source = fs::File::open(&path)?;
            let physical = source.metadata()?;
            let kind = if item.filename == manifest.host_filename()? {
                ImageKind::Program
            } else {
                ImageKind::Library
            };
            target.verify(&mut source, kind)?;
            let sha256 =
                crate::build_artifacts::checksum(&mut source, None, Some(&manifest.build_id))?;
            opened.insert(
                item.filename.clone(),
                Opened {
                    device: physical.dev(),
                    inode: physical.ino(),
                    length: physical.len(),
                    sha256,
                },
            );
        }
        let proof = Proof {
            platform: target.triple().to_owned(),
            manifest,
            files: opened,
        };
        proof.verify(root, &files, &proof.manifest.build_id, selected_ui)?;
        let observed = Self {
            directory: publication.directory,
            files,
            context: sdk_context(&packages, "release", &["--locked".into()], selected_ui)?,
            build_id: proof.manifest.build_id.clone(),
            proof,
        };
        observed.verify()?;
        Ok(observed)
    }

    pub(in crate::verify) fn verify(&self) -> AnyhowResult<()> {
        ensure!(
            self.directory.canonicalize()? == self.directory
                && self.directory.read_dir()?.count() == self.files.len(),
            "Foreign native cohort contents"
        );
        for (name, hash) in &self.files {
            let file = self.directory.join(name);
            if let Some(original) = self.proof.files.get(name) {
                let meta = file.symlink_metadata()?;
                ensure!(
                    (meta.dev(), meta.ino(), meta.len())
                        == (original.device, original.inode, original.length),
                    "Native product replaced while installed: {name}"
                );
            }
            ensure!(
                file.canonicalize()? == file && file.is_file() && digest(&file)? == *hash,
                "Changed native image {name}"
            );
        }
        Ok(())
    }

    pub(in crate::verify) fn iec_filename() -> String {
        format!("libng_driver_iec61850.{}", env::consts::DLL_EXTENSION)
    }

    pub(in crate::verify) fn iec_library(&self) -> AnyhowResult<PathBuf> {
        let name = Self::iec_filename();
        let path = self.directory.join(&name);
        ensure!(
            path.canonicalize()? == path
                && digest(&path)? == *self.files.get(&name).context("Missing IEC image")?,
            "Changed native IEC library"
        );
        Ok(path)
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/native_inventory.rs"]
mod tests;
