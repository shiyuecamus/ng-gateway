//! Compile one coherent selection and publish its verified native artifacts.
pub(crate) mod artifacts;
pub(crate) mod cohort;
#[path = "../../../ng-gateway-sdk/build_environment.rs"]
mod environment;
pub(crate) mod inputs;
mod json;

use self::{
    artifacts::{BuildOutput, PackageInputs},
    cohort::{sdk_context, BuildPublication, CohortKind, PublishedBuild},
    inputs::BuildInputs,
};
use crate::{
    package::{
        digest,
        native::Target,
        stage::Kind,
        version::{sdk_version, GatewayVersion},
    },
    ui,
};
use anyhow::{ensure, Context};
use clap::{Args, ValueEnum};
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::NamedTempFile;

const HOST: &str = "ng-gateway-bin";

/// Until the static composition root lands, presets select actual workspace packages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
enum Preset {
    Minimal,
    #[default]
    Standard,
    Power,
    Full,
}

impl Preset {
    fn packages(self, target: Target, features: &[String]) -> anyhow::Result<Vec<String>> {
        let (_, all) = Kind::Full.members(target)?;
        let mut packages = BTreeSet::new();
        for name in &all {
            let minimal = matches!(
                name.as_str(),
                HOST | "ng-driver-modbus" | "ng-plugin-thingsboard"
            );
            let selected = match self {
                Self::Minimal => false,
                Self::Standard => matches!(
                    name.as_str(),
                    "ng-driver-s7"
                        | "ng-driver-opcua"
                        | "ng-driver-mc"
                        | "ng-driver-ethernet-ip"
                        | "ng-plugin-kafka"
                        | "ng-plugin-opcua-server"
                ),
                Self::Power => matches!(
                    name.as_str(),
                    "ng-driver-iec104"
                        | "ng-driver-iec61850"
                        | "ng-driver-dnp3"
                        | "ng-driver-dlt645"
                        | "ng-driver-cjt188"
                ),
                Self::Full => true,
            };
            if minimal || selected {
                packages.insert(name.clone());
            }
        }
        for feature in features.iter().filter(|f| *f != "ui-embedded") {
            let package = format!("ng-{feature}");
            ensure!(all.contains(&package), "Unknown connector {feature}");
            packages.insert(package);
        }
        Ok(packages.into_iter().collect())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Profile {
    Dev,
    Release,
}

#[derive(Args)]
pub(super) struct Build {
    /// Default to standard for development and full for release packaging.
    #[arg(long, value_enum, conflicts_with_all = ["sdk_reference", "bin_only"])]
    preset: Option<Preset>,
    /// Extra connector names or ui-embedded.
    #[arg(long, value_delimiter = ',', conflicts_with_all = ["sdk_reference", "bin_only"])]
    features: Vec<String>,
    /// Select the Cargo build profile.
    #[arg(long, short, value_enum, default_value = "dev")]
    profile: Profile,
    /// Compile for a supported package target.
    #[arg(long, value_enum)]
    target: Option<Target>,
    /// Compile only the host executable.
    #[arg(long, conflicts_with = "sdk_reference")]
    bin_only: bool,
    /// Select only the embedded host, Modbus and ThingsBoard for the reference image.
    #[arg(long)]
    sdk_reference: bool,
    /// Build web-antd before compiling the host.
    #[arg(long, conflicts_with = "without_ui")]
    with_ui: bool,
    /// Reuse the selected UI tree if present.
    #[arg(long)]
    without_ui: bool,
    /// Use a prebuilt web-antd bundle, including isolated E2E builds.
    #[arg(long, conflicts_with_all = ["with_ui", "without_ui"])]
    ui_dist_dir: Option<PathBuf>,
    /// Isolate the UI store used for this build from other consumers.
    #[arg(long, default_value = ui::STORE)]
    ui_out_dir: PathBuf,
    /// Leave the local runtime's builtin module directories untouched.
    #[arg(long)]
    no_deploy: bool,
    /// Write the immutable build directory to a new file.
    #[arg(long)]
    cohort_path_file: Option<PathBuf>,
    /// Cargo arguments used by existing target packagers.
    #[arg(last = true)]
    cargo_args: Vec<String>,
}

impl Build {
    pub(super) fn run(self, root: &Path) -> anyhow::Result<()> {
        let is_release = self.profile == Profile::Release;
        let profile = if is_release { "release" } else { "debug" };
        let kind = CohortKind::from_flags(self.bin_only, self.sdk_reference);
        let mut args = self.cargo_args;
        let mut target = self.target;
        let mut iter = args.iter();
        while let Some(value) = iter.next() {
            let triple = match value.as_str() {
                "--target" => iter.next().context("Missing target")?.as_str(),
                "--features" | "-F" | "--config" | "--target-dir" => {
                    iter.next().context("Missing Cargo option argument")?;
                    continue;
                }
                "--locked"
                | "--frozen"
                | "--offline"
                | "--no-default-features"
                | "--all-features" => continue,
                arg if arg.starts_with("--features=")
                    || arg.starts_with("--config=")
                    || arg.starts_with("--target-dir=") =>
                {
                    continue
                }
                arg => arg
                    .strip_prefix("--target=")
                    .with_context(|| format!("Unsupported Cargo option {arg}"))?,
            };
            ensure!(target.is_none(), "Multiple target selections");
            target = Some(Target::from_str(triple, false).map_err(anyhow::Error::msg)?);
        }
        if let Some(selected) = self.target {
            args.extend(["--target".to_owned(), selected.triple().to_owned()]);
        }
        if !args
            .iter()
            .any(|s| matches!(s.as_str(), "--locked" | "--frozen"))
        {
            args.push("--locked".to_owned());
        }
        if self.sdk_reference || self.features.iter().any(|f| f == "ui-embedded") {
            args.extend([
                "--features".to_owned(),
                "ng-gateway-bin/ui-embedded".to_owned(),
            ]);
        }
        let platform = target.unwrap_or(Target::host()?);
        let preset = self
            .preset
            .unwrap_or(if self.cohort_path_file.is_some() && is_release {
                Preset::Full
            } else {
                Preset::Standard
            });
        let packages = match kind {
            CohortKind::Host => vec![HOST.to_owned()],
            CohortKind::SdkReference => Kind::SdkReference
                .members(platform)?
                .1
                .into_iter()
                .collect(),
            CohortKind::Full => preset.packages(platform, &self.features)?,
        };
        let inputs = BuildInputs::inspect(root, &args)?;
        let publication = BuildPublication::begin(&inputs.target_directory)?;
        let store_path = self.ui_out_dir.as_path();
        let store = ui::store(root, store_path)?;
        let ui = if let Some(dist) = self.ui_dist_dir {
            Some(store.publish(&root.join(dist))?)
        } else if self.with_ui || (is_release && !self.without_ui) {
            Some(ui::build(root, &store)?)
        } else {
            store.current()?
        };
        let tree = ui.map(|artifact| artifact.id.to_string());
        let packaging = is_release && self.cohort_path_file.is_some() && kind != CohortKind::Host;
        if self.sdk_reference || packaging {
            ensure!(
                tree.is_some(),
                "A selected UI tree is required for packaging"
            );
        }
        let tool = env::var_os("XTASK_CARGO")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "cargo".into());
        let cross = Path::new(&tool).file_stem().is_some_and(|v| v == "cross");
        let mut command = Command::new(tool);
        command
            .current_dir(root)
            .env(
                "NG_UI_ARTIFACT_STORE",
                if cross {
                    root.join(store_path)
                        .strip_prefix(root)
                        .context("Cross UI store must be inside the workspace")?
                        .to_owned()
                } else {
                    root.join(store_path)
                },
            )
            .env(
                "NG_UI_ARTIFACT_TREE",
                tree.as_deref().unwrap_or("unavailable"),
            )
            .env(
                "NG_GATEWAY_BUILD_CONTEXT",
                sdk_context(&packages, profile, &args, tree.as_deref())?,
            )
            .args([
                "build",
                "--message-format=json-render-diagnostics",
                "-j",
                "2",
            ]);
        if cross && target == Some(Target::LinuxArm) {
            for (key, tool) in [
                ("CC", "gcc"),
                ("CXX", "g++"),
                ("AR", "ar"),
                ("RANLIB", "ranlib"),
                ("STRIP", "strip"),
            ] {
                command.env(key, format!("aarch64-linux-gnu-{tool}"));
            }
        }
        if is_release {
            command.arg("--release");
        }
        for package in &packages {
            command.arg("-p").arg(package);
        }
        command.args(&args);
        let mut output = BuildOutput::run(&mut command, &inputs, &packages, cross)?;
        if packaging {
            let verified = store.object(tree.context("Missing UI object")?.parse()?)?;
            output.manifest.package = Some(PackageInputs {
                target: target.map(|value| value.triple().to_owned()),
                packages,
                ui_tree: verified.id.to_string(),
                ui_embedded: output.embedded_ui,
                cargo_lock_sha256: digest(&root.join("Cargo.lock"))?,
                gateway_version: GatewayVersion::declared(root)?,
                sdk_version: sdk_version(root)?,
            });
        }
        let cohort = publication.publish(output, kind)?;
        if kind == CohortKind::Full && !self.no_deploy {
            cohort.install_modules(root, platform)?;
        }
        if let Some(file) = self.cohort_path_file {
            cohort.write_path(&file)?;
        }
        println!("{}", cohort.directory.display());
        Ok(())
    }
}

impl PublishedBuild {
    /// Replace each library atomically so a running process keeps its mapped inode.
    fn install_modules(&self, root: &Path, target: Target) -> anyhow::Result<()> {
        let (paths, _) = Kind::Full.members(target)?;
        for item in self
            .manifest
            .artifacts
            .iter()
            .filter(|item| item.filename != HOST)
        {
            let file = paths
                .get(&item.filename)
                .context("Unknown module in selection")?;
            let destination = root.join(file);
            let parent = destination.parent().context("Missing builtin directory")?;
            fs::create_dir_all(parent)?;
            ensure!(
                parent.canonicalize()? == parent,
                "Redirected builtin directory"
            );
            let tmp = NamedTempFile::new_in(parent)?;
            fs::copy(self.directory.join(&item.filename), tmp.path())?;
            ensure!(
                digest(tmp.path())? == item.sha256,
                "Changed module {}",
                item.filename
            );
            tmp.persist(destination)?;
        }
        for (name, path) in paths {
            if name != HOST
                && !self
                    .manifest
                    .artifacts
                    .iter()
                    .any(|item| item.filename == name)
            {
                let file = root.join(path);
                if file.try_exists()? {
                    ensure!(file.canonicalize()? == file, "Redirected stale module");
                    fs::remove_file(file)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_selection_is_unique_and_matches_packaging() -> anyhow::Result<()> {
        let target = Target::LinuxArm;
        let minimal = Preset::Minimal.packages(target, &[])?;
        assert_eq!(
            minimal,
            Kind::SdkReference
                .members(target)?
                .1
                .into_iter()
                .collect::<Vec<_>>()
        );
        let standard = Preset::Standard.packages(target, &[])?;
        let power = Preset::Power.packages(target, &[])?;
        assert_eq!((standard.len(), power.len()), (9, 8));
        assert!(standard.contains(&"ng-driver-s7".to_owned()));
        assert!(power.contains(&"ng-driver-dnp3".to_owned()));
        assert_eq!(Preset::Full.packages(target, &[])?.len(), 15);
        assert_eq!(
            Preset::Standard.packages(target, &["driver-s7".into()])?,
            standard
        );
        assert!(Preset::Power
            .packages(target, &["driver-missing".into()])
            .is_err());
        Ok(())
    }
}
