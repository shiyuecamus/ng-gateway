//! Build the exact production graph under the separate measurement profile.
//! The editable checkout receives a local measurement, never a release signature.
pub(super) mod frozen;
use super::super::staging::{catalog, mms::Staged};
use crate::{
    package::native::Target,
    verify::{
        cargo, checkout,
        evidence::{bounded_bytes, regular_digest, UiManifest},
        execution::{CommandSpec, RunContext},
        native_build,
        peer::Peer,
        peers::prepare,
        schema_probe::SchemaProbe,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use ng_gateway_ui_artifact::{UiArtifactStore, UiBuildLimits};
use ng_gateway_ui_manifest::UiTreeId;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    env::{self, consts},
    path::{Path, PathBuf},
    time::Duration,
};

/// All observed paths are physical originals, never values taken from a prior report.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::verify) struct Inputs {
    root: PathBuf,
    peers: PathBuf,
    host_checkout: Checkout,
    ui_checkout: Checkout,
    cargo_lock: String,
    ui_lock: String,
    verifier: PathBuf,
    verifier_sha256: String,
    compiler: String,
    cargo: String,
    pub station: PathBuf,
    station_sha256: String,
    station_index: String,
    pub(super) polling: Option<PollingStation>,
    pub store: PathBuf,
    pub ui: UiTreeId,
    ui_manifest: String,
    registry: String,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PollingStation {
    pub file: PathBuf,
    sha256: String,
    index_sha256: String,
}

/// Unlike a release, this local comparison describes an editable source tree.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkout {
    head: String,
    dirty: bool,
    index: String,
    materialized: String,
}

impl Checkout {
    fn capture(root: &Path, ui: bool) -> AnyhowResult<Self> {
        let head = checkout::git(root, &["rev-parse", "--verify", "HEAD"])?;
        let index = checkout::git(root, &["ls-files", "--stage", "-z"])?;
        let changes = checkout::git(
            root,
            &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
        )?;
        Ok(Self {
            head: head.trim().to_owned(),
            dirty: !changes.is_empty(),
            index: catalog::hash(index.as_bytes()),
            materialized: checkout::working_manifest(root, ui)?,
        })
    }
}

fn variable(name: &str) -> AnyhowResult<PathBuf> {
    Ok(
        PathBuf::from(env::var_os(name).with_context(|| format!("Missing {name}"))?)
            .canonicalize()?,
    )
}

fn version(mut tool: CommandSpec, run: &RunContext) -> AnyhowResult<String> {
    let scratch = tempfile::tempdir()?;
    tool.command().arg("-vV");
    let compiler = tool.run(run, &scratch.path().join("version"), &[])?;
    compiler.require_success()?;
    let version = String::from_utf8(bounded_bytes(
        &compiler.log.context("No toolchain identity")?.path,
        8192,
    )?)?;
    scratch.close()?;
    ensure!(!version.trim().is_empty(), "Empty toolchain identity");
    Ok(version)
}

fn selected_ui(store: &Path, tree: UiTreeId) -> AnyhowResult<String> {
    let files = UiArtifactStore::new(store.to_owned(), UiBuildLimits::from_environment()?)?
        .current()?
        .context("No selected UI artifact")?;
    let manifest = UiManifest::read(store, tree)?.verify(tree)?;
    ensure!(
        files.id == tree
            && u64::try_from(files.files)? == manifest.files
            && files.content_bytes == manifest.bytes,
        "Selected UI differs from the verified manifest"
    );
    regular_digest(&store.join(format!("manifests/{tree}.jsonl")), u64::MAX)
}

impl Inputs {
    /// Take the first snapshot before *either* Cargo graph is constructed.
    pub(in crate::verify) fn capture(
        root: &Path,
        peers: &Path,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        run.check_active()?;
        let host_checkout = Checkout::capture(root, false)?;
        let ui_checkout = Checkout::capture(&root.join("ng-gateway-ui"), true)?;
        let verifier = env::current_exe()?.canonicalize()?;
        let verifier_sha256 = regular_digest(&verifier, u64::MAX)?;
        let (station, station_index) = prepare::cadence(root, peers)?;
        let station_sha256 = regular_digest(&station, u64::MAX)?;
        let polling = match prepare::polling(root, peers)? {
            Some((file, index_sha256)) => Some(PollingStation {
                sha256: regular_digest(&file, u64::MAX)?,
                file,
                index_sha256,
            }),
            None => None,
        };
        let store = variable("NG_UI_ARTIFACT_STORE")?;
        let ui = env::var("NG_UI_ARTIFACT_TREE")?.parse()?;
        let ui_manifest = selected_ui(&store, ui)?;
        let deadline = Duration::from_secs(10);
        let mut rustc = CommandSpec::tool("rustc", root, deadline)?;
        rustc.inherit(&["HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"]);
        let compiler = version(rustc, run)?;
        let cargo = version(CommandSpec::cargo(root, deadline)?, run)?;
        Ok(Self {
            root: root.to_owned(),
            peers: peers.to_owned(),
            host_checkout,
            ui_checkout,
            cargo_lock: regular_digest(&root.join("Cargo.lock"), u64::MAX)?,
            ui_lock: regular_digest(&root.join("ng-gateway-ui/pnpm-lock.yaml"), u64::MAX)?,
            verifier,
            verifier_sha256,
            compiler,
            cargo,
            station,
            station_sha256,
            station_index,
            polling,
            store,
            ui,
            ui_manifest,
            registry: regular_digest(&root.join(super::REGISTRY), 8192)?,
        })
    }

    pub(in crate::verify) fn recheck(&self, run: &RunContext) -> AnyhowResult<()> {
        let observed = Self::capture(&self.root, &self.peers, run)?;
        if *self != observed {
            let expected = serde_json::to_value(self)?;
            let actual = serde_json::to_value(&observed)?;
            let changed = expected
                .as_object()
                .context("Invalid input identity")?
                .keys()
                .filter(|k| expected[*k] != actual[*k])
                .collect::<Vec<_>>();
            anyhow::bail!("Changed measurement inputs: {changed:?}");
        }
        Ok(())
    }
}

pub(super) struct Images<'a> {
    pub host: PathBuf,
    pub driver: PathBuf,
    pub inputs: &'a Inputs,
    pub identity: Value,
    pub(super) products: BTreeMap<&'static str, (PathBuf, String)>,
}

const BUILD_ARGS: &[&str] = &[
    "build",
    "--locked",
    "--profile",
    "measurement",
    "-j",
    "2",
    "-p",
    "ng-gateway-bin",
    "-p",
    "ng-driver-iec104",
    "-p",
    "ng-driver-opcua",
    "-p",
    "ng-driver-iec61850",
    "-p",
    "ng-driver-modbus",
    "-p",
    "ng-plugin-thingsboard",
];

/// Only report measurements require a separate IEC receive witness. Every
/// workload still binds the complete product set, SDK and original checkout.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum DriverInput {
    Workspace,
    MmsReceipts,
}

impl DriverInput {
    fn arguments(self) -> impl Iterator<Item = &'static str> {
        let observer: &[&str] = match self {
            Self::Workspace => &[],
            Self::MmsReceipts => &["--features", "nix/time"],
        };
        BUILD_ARGS
            .iter()
            .chain(observer)
            .copied()
            .chain(["--message-format=json-render-diagnostics"])
    }

    fn verify_command(self, argv: &[String], has_receipts: bool) -> AnyhowResult<()> {
        ensure!(
            argv.first()
                .and_then(|program| Path::new(program).file_name())
                .is_some_and(|name| name == "cargo")
                && argv.iter().skip(1).map(String::as_str).eq(self.arguments())
                && has_receipts == (self == Self::MmsReceipts),
            "Measurement driver source, compiler arguments and receipt disagree"
        );
        Ok(())
    }
}

const LIBRARIES: [&str; 5] = [
    "ng_driver_iec104",
    "ng_driver_opcua",
    "ng_driver_iec61850",
    "ng_driver_modbus",
    "ng_plugin_thingsboard",
];

impl<'a> Images<'a> {
    fn paths(root: &Path) -> BTreeMap<&'static str, PathBuf> {
        let destination = root.join("target/measurement");
        let mut artifacts =
            BTreeMap::from([("ng-gateway-bin", destination.join("ng-gateway-bin"))]);
        for name in LIBRARIES {
            artifacts.insert(
                name,
                destination.join(format!("lib{name}{}", consts::DLL_SUFFIX)),
            );
        }
        artifacts
    }

    pub(super) fn build(
        inputs: &'a Inputs,
        work: &Path,
        run: &RunContext,
        driver_input: DriverInput,
    ) -> AnyhowResult<Self> {
        let root = &inputs.root;
        let artifacts = Self::paths(root);
        let host = artifacts["ng-gateway-bin"].clone();
        let driver = artifacts["ng_driver_iec104"].clone();
        let mut spec = CommandSpec::cargo(root, Duration::from_secs(3600))?;
        spec.command()
            .env("RUSTFLAGS", "--cfg ng_measurement")
            .args(driver_input.arguments());
        let observer = match driver_input {
            DriverInput::Workspace => None,
            DriverInput::MmsReceipts => Some(Staged::prepare(
                root,
                &inputs.verifier,
                &inputs.verifier_sha256,
                run,
                &mut spec,
            )?),
        };
        let output = spec.run(run, &work.join("assembly"), &[])?;
        output.require_success()?;
        let mms_receipts = observer
            .map(|stage| stage.finish(root, &inputs.verifier_sha256))
            .transpose()?;
        driver_input.verify_command(&output.argv, mms_receipts.is_some())?;
        let rows = cargo::events(&output.log.context("Missing compiler events")?.path)?;
        let mut products = BTreeMap::new();
        for (name, file) in artifacts {
            let count = rows
                .iter()
                .filter(|row| {
                    row["reason"] == "compiler-artifact"
                        && row["target"]["name"] == name
                        && row["profile"]["test"] == false
                        && row["profile"]["opt_level"] == "s"
                        && row["profile"]["debug_assertions"] == false
                        && row["features"] == json!([])
                        && row["filenames"]
                            .as_array()
                            .is_some_and(|paths| paths.contains(&json!(file)))
                })
                .count();
            ensure!(
                count == 1 && file.canonicalize()? == file,
                "Missing exact measured product {name}"
            );
            let hash = regular_digest(&file, u64::MAX)?;
            products.insert(name, (file, hash));
        }
        let sdk = native_build::measurement_identity(root, &rows)?;
        let target = Target::host()?;
        let probe = SchemaProbe::capture(run, &work.join("iec-probe"), &host, target)?;
        probe.verify(&products["ng-gateway-bin"].1, target)?;
        let identity = json!({
            "host":products["ng-gateway-bin"].1,"driver":products["ng_driver_iec104"].1,
            "native":products,"sdk_build":sdk,"ui":inputs.ui,
            "driver_input":driver_input,"mms_receipts":mms_receipts,
            "iec_schema_probe":probe,"station":inputs.station_sha256,
            "station_index":inputs.station_index,"polling_station":inputs.polling,"cargo_lock":inputs.cargo_lock,
            "ui_lock":inputs.ui_lock,"compiler":inputs.compiler,
            "host_checkout":inputs.host_checkout,"ui_checkout":inputs.ui_checkout,
            "command":output.argv,"build_process":output.facts,"target":Target::host()?.triple()
        });
        Ok(Self {
            host,
            driver,
            inputs,
            identity,
            products,
        })
    }

    pub(super) fn recheck(&self, run: &RunContext, client: &Peer) -> AnyhowResult<()> {
        self.inputs.recheck(run)?;
        client.verified()?;
        for (name, (path, sha)) in &self.products {
            ensure!(
                path.canonicalize()? == *path && regular_digest(path, u64::MAX)? == *sha,
                "Changed measured product {name}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, iter};

    #[test]
    fn only_report_workloads_can_select_the_measured_driver() -> AnyhowResult<()> {
        let command = |driver: DriverInput| {
            iter::once("/toolchain/cargo")
                .chain(driver.arguments())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let original = DriverInput::Workspace;
        let reports = DriverInput::MmsReceipts;
        let plain = command(original);
        let measured = command(reports);
        assert!(!plain
            .iter()
            .any(|arg| arg == "--features" || arg == "nix/time"));
        assert!(measured
            .windows(2)
            .any(|args| args == ["--features", "nix/time"]));
        original.verify_command(&plain, false)?;
        reports.verify_command(&measured, true)?;
        for proof in [false, true] {
            assert!(original.verify_command(&measured, proof).is_err());
            assert!(reports.verify_command(&plain, proof).is_err());
        }
        assert!(original.verify_command(&plain, true).is_err());
        assert!(reports.verify_command(&measured, false).is_err());
        for (source, mut args, proof) in [(original, plain, false), (reports, measured, true)] {
            args.extend(["--", "--cfg", "ng_abort_test"].map(str::to_owned));
            assert!(source.verify_command(&args, proof).is_err());
        }
        Ok(())
    }

    #[test]
    fn unchanged_ui_pointer_and_manifest_cannot_mask_substituted_payload() -> AnyhowResult<()> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().canonicalize()?;
        let dist = root.join("dist");
        fs::create_dir(&dist)?;
        fs::write(dist.join("index.html"), b"cohort-A")?;
        let store = root.join("artifacts");
        let selected =
            UiArtifactStore::new(store.clone(), UiBuildLimits::default())?.publish(&dist)?;
        let manifest = selected_ui(&store, selected.id)?;
        let file = selected.directory.join("index.html");
        fs::write(&file, b"cohort-B")?;
        assert!(selected_ui(&store, selected.id).is_err());
        fs::write(&file, b"cohort-A")?;
        assert_eq!(selected_ui(&store, selected.id)?, manifest);
        scratch.close()?;
        Ok(())
    }
}
