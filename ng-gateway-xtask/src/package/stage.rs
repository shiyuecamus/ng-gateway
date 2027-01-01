//! Stage precisely the images selected by one completed release build.
use super::{
    directory,
    native::{ImageKind, Target},
    regular, retired,
    version::GatewayVersion,
    write_file, HOST,
};
use crate::{
    build_artifacts::{is_sha256, open_regular, read_options, BuildManifest},
    build_cohort::{CohortKind, PackageCohort},
    build_inputs::BuildInputs,
    sdk::contract::{Contract, SdkVersion},
    verify::{
        abi::digest,
        execution::RunContext,
        schema_probe::SchemaProbe,
        system::{DRIVERS, PLUGINS},
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::{Args, ValueEnum};
use ng_gateway_ui_artifact::{UiArtifactStore, UiBuildLimits};
use rustix::fs::{renameat_with, RenameFlags};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File, OpenOptions, Permissions},
    io::ErrorKind as StdErrorKind,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{self, Path, PathBuf},
};
use tempfile::Builder;

const CHECKSUMS: &str = "ng-plugin-build-payload.sha256";

/// Host-only builds have no packaging representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Kind {
    Full,
    SdkReference,
}

impl From<Kind> for CohortKind {
    fn from(value: Kind) -> Self {
        match value {
            Kind::Full => Self::Full,
            Kind::SdkReference => Self::SdkReference,
        }
    }
}

/// All inputs are explicit. The current selection pointer has no role in staging.
#[derive(Args)]
pub(crate) struct Stage {
    #[arg(long)]
    cohort: PathBuf,
    #[arg(long, value_enum)]
    kind: Kind,
    #[arg(long, value_enum)]
    target: Target,
    #[arg(long)]
    output: PathBuf,
    #[arg(long, required_if_eq("kind", "sdk-reference"))]
    sdk_version: Option<SdkVersion>,
}

impl Kind {
    /// Cross-check actual package names with the independent system catalogue.
    pub(crate) fn files(
        self,
        manifest: &BuildManifest,
        target: Target,
    ) -> AnyhowResult<BTreeMap<String, PathBuf>> {
        manifest.validate()?;
        let delivery = manifest
            .package
            .as_ref()
            .context("Missing package selection")?;
        let (names, packages) = self.members(target)?;
        ensure!(
            packages.iter().eq(delivery.packages.iter()),
            "Product selection differs from registered packages"
        );
        ensure!(
            manifest.artifacts.len() == names.len()
                && manifest
                    .artifacts
                    .iter()
                    .all(|f| names.contains_key(&f.filename)),
            "Incomplete or unregistered package member"
        );
        ensure!(
            is_sha256(&delivery.ui_tree) && (self != Self::SdkReference || delivery.ui_embedded),
            "Missing package UI binding"
        );
        Ok(names)
    }

    /// These are also the installed image names when the standalone IEC lab has no UI.
    pub(crate) fn members(
        self,
        target: Target,
    ) -> AnyhowResult<(BTreeMap<String, PathBuf>, BTreeSet<String>)> {
        let suffix = if target.linux() { "so" } else { "dylib" };
        let mut names = BTreeMap::from([(HOST.to_owned(), Path::new("bin").join(HOST))]);
        let mut packages = BTreeSet::from([HOST.to_owned()]);
        let (drivers, plugins): (&[&str], &[&str]) = match self {
            Self::Full => (&DRIVERS, &PLUGINS),
            Self::SdkReference => (&["modbus"], &["thingsboard"]),
        };
        for (role, selected) in [("driver", drivers), ("plugin", plugins)] {
            for protocol in selected {
                let package = format!("ng-{role}-{}", protocol.replace('_', "-"));
                let filename = format!("lib{}.{suffix}", package.replace('-', "_"));
                let path = PathBuf::from(format!("{role}s/builtin")).join(&filename);
                ensure!(
                    packages.insert(package) && names.insert(filename, path).is_none(),
                    "Duplicated registered module"
                );
            }
        }
        Ok((names, packages))
    }
}

impl Stage {
    /// Bind the release to its source lock, UI object, selected target and SDK version.
    fn inputs(&self, root: &Path) -> AnyhowResult<(PathBuf, PackageCohort)> {
        ensure!(
            (self.kind == Kind::SdkReference) == self.sdk_version.is_some(),
            "--sdk-version is required only for sdk-reference"
        );
        let sdk = Contract::read(root)?;
        if let Some(expected) = &self.sdk_version {
            ensure!(
                sdk.version == *expected,
                "SDK version does not match the release manifest"
            );
        }
        let inputs = BuildInputs::inspect(root, &[])?;
        let cohort = PackageCohort::open(
            &inputs.target_directory,
            &self.cohort,
            self.target,
            self.kind.into(),
        )?;
        let delivery = cohort
            .manifest
            .package
            .as_ref()
            .context("Missing package origin")?;
        ensure!(
            sdk.version == delivery.sdk_version
                && delivery.gateway_version == GatewayVersion::declared(root)?
                && delivery.cargo_lock_sha256 == digest(&root.join("Cargo.lock"))?,
            "Changed product, SDK or Cargo lock since cohort publication"
        );
        ensure!(
            delivery
                .packages
                .iter()
                .all(|name| inputs.package_ids.contains_key(name)),
            "Release package missing from workspace"
        );
        let ui = env::var_os("NG_UI_ARTIFACT_STORE")
            .map_or_else(|| root.join("ng-gateway-web/ui-dist"), PathBuf::from);
        let verified = UiArtifactStore::new(ui, UiBuildLimits::from_environment()?)?
            .object(delivery.ui_tree.parse()?)?;
        if let Some(requested) = env::var_os("NG_UI_ARTIFACT_TREE") {
            ensure!(
                requested.to_str() == Some(&verified.id.to_string()),
                "UI selection changed before staging"
            );
        }
        Ok((inputs.target_directory, cohort))
    }

    /// Copy and verify inside a new private directory on the destination volume.
    pub(super) fn publish(self, run: &RunContext) -> AnyhowResult<()> {
        let root = workspace_root()?;
        let output = path::absolute(&self.output)?;
        let name = output.file_name().context("Missing package output name")?;
        let (target, cohort) = self.inputs(&root)?;
        let paths = self.kind.files(&cohort.manifest, self.target)?;
        ensure!(
            !output.starts_with(target.join("ng-gateway-cohorts")),
            "Package output overlaps the cohort store"
        );
        let parent = directory(output.parent().context("Missing package parent")?)?;
        ensure!(
            matches!(output.symlink_metadata(),Err(error) if error.kind()==StdErrorKind::NotFound),
            "Package output already exists or is inaccessible"
        );
        let owner = File::open(&parent)?;
        let work = Builder::new()
            .prefix(".gateway-cohort-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(&parent)?;
        let prepared = work.path().join("payload");
        let result = (|| -> AnyhowResult<()> {
            let mut sums = BTreeMap::new();
            for dir in ["bin", "drivers/builtin", "plugins/builtin", "libexec"] {
                fs::create_dir_all(prepared.join(dir))?;
            }
            for item in &cohort.manifest.artifacts {
                let path = &paths[&item.filename];
                let kind = if item.filename == HOST {
                    ImageKind::Program
                } else {
                    ImageKind::Library
                };
                let mut source = open_regular(&cohort.directory, &item.filename, &read_options())?;
                self.target.verify(&mut source, kind)?;
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(prepared.join(path))?;
                item.copy(source, &mut file, Some(&cohort.manifest.build_id))?;
                file.set_permissions(Permissions::from_mode(0o755))?;
                file.sync_all()?;
                sums.insert(path, item.sha256.as_str());
            }
            let exec = prepared.join("libexec");
            write_file(
                &exec.join(BuildManifest::FILENAME),
                cohort.raw.as_slice(),
                0o644,
            )?;
            let checksums = sums
                .iter()
                .map(|(p, sum)| format!("{sum}  {}\n", p.display()))
                .collect::<String>();
            write_file(&exec.join(CHECKSUMS), checksums.as_bytes(), 0o644)?;
            if self.target.native() {
                let host = Path::new("bin").join(HOST);
                let selected = sums
                    .get(&host)
                    .context("Gateway missing from staged package")?;
                SchemaProbe::capture(
                    run,
                    &work.path().join("schema-probe"),
                    &prepared.join(&host),
                    self.target,
                )?
                .verify(selected, self.target)?;
            }
            cohort.verify_selection()?;
            for (path, sum) in sums {
                let file = prepared.join(path);
                ensure!(
                    regular(&file)?.metadata()?.mode() & 0o777 == 0o755 && digest(&file)? == sum,
                    "Staged package changed at {}",
                    path.display()
                );
            }
            ensure!(
                fs::read(exec.join(BuildManifest::FILENAME))? == cohort.raw
                    && fs::read(exec.join(CHECKSUMS))? == checksums.as_bytes(),
                "Staged build evidence changed"
            );
            for dir in [
                "bin",
                "drivers/builtin",
                "drivers",
                "plugins/builtin",
                "plugins",
                "libexec",
                "",
            ] {
                let at = prepared.join(dir);
                fs::set_permissions(&at, Permissions::from_mode(0o755))?;
                File::open(at)?.sync_all()?;
            }
            let location = parent.symlink_metadata()?;
            let opened = owner.metadata()?;
            ensure!(
                (location.dev(), location.ino()) == (opened.dev(), opened.ino()),
                "Package parent replaced"
            );
            run.check_active()?;
            renameat_with(
                File::open(work.path())?,
                "payload",
                &owner,
                name,
                RenameFlags::NOREPLACE,
            )?;
            owner
                .sync_all()
                .context("Payload visible but directory durability uncertain")?;
            Ok(())
        })();
        retired(result, work.close())?;
        println!(
            "Staged build {} for {}: {} artifacts",
            cohort.manifest.build_id,
            self.target.triple(),
            paths.len()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, Target, HOST};
    use crate::build_artifacts::{ArtifactReceipt, BuildManifest, PackageInputs};
    use anyhow::Result as AnyhowResult;

    /// Independent fixture for the ten drivers and four plugins, including Cargo hyphen conversion.
    fn full() -> BuildManifest {
        let mut packages = vec![HOST.to_owned()];
        let mut names = vec![HOST.to_owned()];
        for (kind, members) in [
            (
                "driver",
                &[
                    "cjt188",
                    "dlt645",
                    "dnp3",
                    "ethernet-ip",
                    "iec104",
                    "iec61850",
                    "mc",
                    "modbus",
                    "opcua",
                    "s7",
                ][..],
            ),
            (
                "plugin",
                &["kafka", "opcua-server", "pulsar", "thingsboard"][..],
            ),
        ] {
            for member in members {
                let package = format!("ng-{kind}-{member}");
                names.push(format!("lib{}.so", package.replace('-', "_")));
                packages.push(package);
            }
        }
        packages.sort();
        let artifacts = names
            .into_iter()
            .map(|filename| ArtifactReceipt {
                filename,
                sha256: "a".repeat(64),
            })
            .collect();
        BuildManifest {
            artifacts,
            build_id: "b".repeat(64),
            package: Some(PackageInputs {
                target: Some("aarch64-unknown-linux-gnu".to_owned()),
                packages,
                ui_tree: "c".repeat(64),
                ui_embedded: true,
                cargo_lock_sha256: "d".repeat(64),
                gateway_version: "1.2.0-rc.1".parse().expect("fixture product"),
                sdk_version: "0.5.0".parse().expect("fixture SDK"),
            }),
        }
    }

    /// Equal counts cannot replace a registered protocol, the host or its handoff.
    #[test]
    fn exact_package_selection_rejects_substitution_and_mixed_roles() -> AnyhowResult<()> {
        let target = Target::LinuxArm;
        let mut manifest = full();
        let files = Kind::Full.files(&manifest, target)?;
        assert_eq!(files.len(), 15);
        assert_eq!(
            files["libng_driver_ethernet_ip.so"].to_str(),
            Some("drivers/builtin/libng_driver_ethernet_ip.so")
        );
        assert!(Kind::Full.files(&manifest, Target::MacArm).is_err());
        assert!(Kind::SdkReference.files(&manifest, target).is_err());
        for wrong in [
            "libng_driver_unknown.so",
            "libng_driver_modbus.so",
            "../ng-gateway-bin",
            "ng-gateway-verification-peer",
        ] {
            let mut changed = full();
            changed.artifacts[1].filename = wrong.to_owned();
            assert!(Kind::Full.files(&changed, target).is_err());
        }
        manifest.artifacts.retain(|item| {
            matches!(
                item.filename.as_str(),
                "ng-gateway-bin" | "libng_driver_modbus.so" | "libng_plugin_thingsboard.so"
            )
        });
        let Some(input) = manifest.package.as_mut() else {
            anyhow::bail!("No package inputs");
        };
        input.packages.retain(|package| {
            matches!(
                package.as_str(),
                "ng-gateway-bin" | "ng-driver-modbus" | "ng-plugin-thingsboard"
            )
        });
        assert_eq!(Kind::SdkReference.files(&manifest, target)?.len(), 3);
        if let Some(input) = manifest.package.as_mut() {
            input.ui_embedded = false;
        }
        assert!(Kind::SdkReference.files(&manifest, target).is_err());
        manifest.package = None;
        assert!(Kind::SdkReference.files(&manifest, target).is_err());
        Ok(())
    }
}
