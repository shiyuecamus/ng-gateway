//! Platform package qualification. This module has no remote release operation.
use self::payload::Payload;
use super::{
    abi::digest,
    ci::{self, Toolchain},
    evidence::{read_json, valid_hash, Fingerprint, Transcript},
    execution::{self, storage::Scratch, CommandSpec, RunContext},
    receipts,
};
use crate::{
    build_artifacts::is_sha256,
    package::{native::Target, version::GatewayVersion},
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use linux::GuestWorker;
use ng_gateway_ui_artifact::{UiArtifactStore, UiBuildLimits};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{self, Path, PathBuf},
    time::Duration,
};

mod homebrew;
mod linux;
mod payload;

/// Platform reports bind embedded schema observations to the actual Gateway binary.
const REPORT_VERSION: u32 = 2;
// The aggregate owns the product commitment. Per-platform reports retain
// their own validation evidence and can only enter through the full replay.
const MATRIX_VERSION: u32 = 3;

#[cfg(test)]
#[path = "../../../tests/unit/platform_delivery.rs"]
mod tests;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Ord, PartialOrd, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Artifact {
    Homebrew,
    Deb,
    Rpm,
    Runtime,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Package {
    format: Artifact,
    filename: String,
    sha256: String,
    bytes: u64,
    payload: Payload,
    validation: Value,
}

impl Package {
    /// The validated manifest binds the SDK ID and each executable. Separate
    /// the actual delivered bytes from validation results and execution times.
    fn product(&self, target: Target, ui: &str) -> AnyhowResult<String> {
        Transcript::compact(&(
            "installed-product-v1",
            target.triple(),
            self.format,
            &self.filename,
            self.bytes,
            &self.sha256,
            ui,
            &self.payload.build_manifest,
            &self.payload.files,
        ))
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Report {
    schema_version: u32,
    identity: Value,
    target: Target,
    gateway_version: GatewayVersion,
    uname: String,
    execution: String,
    verifier_sha256: String,
    ui_tree: String,
    ui_index_sha256: String,
    packages: Vec<Package>,
    resources_retired: bool,
}

fn packager(root: &Path, work: &Path) -> AnyhowResult<CommandSpec> {
    let mut cmd = CommandSpec::tool("bash", root, Duration::from_secs(7200))?;
    cmd.inherit(&[
        "HOME",
        "CARGO_HOME",
        "CARGO_TARGET_DIR",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "CARGO_NET_OFFLINE",
        "NFPM_SOURCE_ARCHIVE",
        "PROTOC",
        "PKG_CONFIG_PATH",
        "SDKROOT",
    ]);
    cmd.command()
        .env("TMPDIR", work)
        .env("CARGO_BUILD_JOBS", execution::build_jobs());
    Ok(cmd)
}

/// Independently check distribution filenames against the selected product.
fn filenames(target: Target, release: &GatewayVersion) -> BTreeMap<Artifact, String> {
    let arch = target.package_arch();
    if target.linux() {
        let version = release.linux();
        let rpm = target.machine();
        BTreeMap::from([
            (Artifact::Deb, format!("ng-gateway_{version}_{arch}.deb")),
            (Artifact::Rpm, format!("ng-gateway-{version}-1.{rpm}.rpm")),
            (
                Artifact::Runtime,
                format!("ng-gateway-{release}-linux-{arch}.oci.tar"),
            ),
        ])
    } else {
        BTreeMap::from([(
            Artifact::Homebrew,
            format!("ng-gateway-{release}-darwin-{arch}.tar.gz"),
        )])
    }
}

fn host_name(target: Target) -> String {
    let os = if target.linux() { "Linux" } else { "Darwin" };
    format!("{os} {}", target.machine())
}

fn checked_command(
    root: &Path,
    dir: &Path,
    run: &RunContext,
    command: &str,
    args: &[&str],
) -> AnyhowResult<String> {
    let mut spec = CommandSpec::tool(command, root, Duration::from_secs(10))?;
    spec.command().args(args);
    let raw = spec.run(run, &dir.join(command), &[])?;
    raw.require_success()?;
    Ok(
        fs::read_to_string(raw.log.context("Missing platform output")?.path)?
            .trim()
            .to_owned(),
    )
}

/// A target may have a different host compiler binary. Source, locks, UI and attempt must coincide.
fn same_checkout(current: &Value, other: &Value, target: Target) -> AnyhowResult<()> {
    for field in [
        "head",
        "gitlink",
        "checkout",
        "tree",
        "ui_tree",
        "cargo_lock",
        "semantic_lock",
        "ui_lock",
        "workflow",
        "release_workflow",
        "run",
        "attempt",
    ] {
        ensure!(
            !current[field].is_null() && other[field] == current[field],
            "Different package source or run for {field}"
        );
    }
    let (_, expected) = Toolchain::read(current)?;
    let (host, observed) = Toolchain::read(other)?;
    ensure!(
        host == target && observed == expected,
        "Wrong target compiler or Cargo build identity"
    );
    Ok(())
}

#[derive(Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum Boot {
    Installed,
    Reopened,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Session<'a> {
    role: Boot,
    #[serde(borrow)]
    container: Option<Fingerprint<'a>>,
    ready: u16,
    exit_code: i32,
    database: [u64; 2],
    #[serde(borrow)]
    index_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    configuration_sha256: Fingerprint<'a>,
    #[serde(borrow, rename = "log_sha256")]
    _log: Fingerprint<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Startup<'a> {
    #[serde(borrow)]
    sessions: [Session<'a>; 2],
    #[serde(borrow)]
    peer_sha256: Option<Fingerprint<'a>>,
    binary_version: &'a str,
    guest_worker: Option<GuestWorker>,
}

fn check_startup(
    value: &Value,
    index: &str,
    version: &GatewayVersion,
    kind: Artifact,
    host_sha256: &str,
) -> AnyhowResult<()> {
    let observed = Startup::deserialize(value).context("Missing private startup evidence")?;
    ensure!(
        observed.binary_version == format!("ng-gateway {version}")
            && observed.peer_sha256.is_some() == (kind == Artifact::Homebrew),
        "Different installed Gateway --version or startup peer"
    );
    match (kind, &observed.guest_worker) {
        (Artifact::Homebrew, None) => {}
        (_, Some(worker)) => worker.verify(kind, host_sha256)?,
        _ => anyhow::bail!("Missing guest IEC execution"),
    }
    for (session, role) in observed
        .sessions
        .iter()
        .zip([Boot::Installed, Boot::Reopened])
    {
        ensure!(
            session.role == role
                && session.container.map(<&str>::from)
                    == observed
                        .guest_worker
                        .as_ref()
                        .map(|worker| worker.container.as_str())
                && session.ready == 200
                && session.exit_code == 0
                && <&str>::from(session.index_sha256) == index
                && session.database.iter().all(|&v| v > 0),
            "Missing private startup evidence for {role:?}"
        );
    }
    let [before, after] = observed.sessions;
    ensure!(
        before.database == after.database
            && before.configuration_sha256 == after.configuration_sha256,
        "Restart selected a different installed database or configuration"
    );
    Ok(())
}

impl Report {
    fn verify(&self, root: &Path, identity: &Value, target: Target) -> AnyhowResult<()> {
        same_checkout(identity, &self.identity, target)?;
        ensure!(
            self.schema_version == REPORT_VERSION
                && self.target == target
                && self.gateway_version == GatewayVersion::declared(root)?
                && self.uname == host_name(target)
                && matches!(self.execution.as_str(), "native" | "translated")
                && is_sha256(&self.verifier_sha256)
                && is_sha256(&self.ui_tree)
                && is_sha256(&self.ui_index_sha256)
                && self.resources_retired,
            "Incomplete platform verification"
        );
        let mut remaining = filenames(target, &self.gateway_version);
        let mut hashes = BTreeSet::new();
        let mut guests = BTreeSet::new();
        let mut shared: Option<&Payload> = None;
        for package in &self.packages {
            ensure!(
                remaining.remove(&package.format).as_ref() == Some(&package.filename)
                    && package.bytes > 0
                    && is_sha256(&package.sha256)
                    && hashes.insert(&package.sha256),
                "Missing, repeated or incorrectly named platform deliverable"
            );
            package
                .payload
                .verify(root, package.format, target, &self.ui_tree)?;
            let proof = &package.validation;
            check_startup(
                &proof["startup"],
                &self.ui_index_sha256,
                &self.gateway_version,
                package.format,
                &package
                    .payload
                    .files
                    .get(payload::BOOT)
                    .context("Missing installed host")?
                    .sha256,
            )?;
            if target.linux() {
                let id = proof["startup"]["guest_worker"]["container"]
                    .as_str()
                    .context("Missing packaging container")?;
                ensure!(
                    guests.insert(id),
                    "Reused guest across distinct installed formats"
                );
            }
            match package.format {
                Artifact::Homebrew => {
                    ensure!(
                        proof["checksum_sha256"]
                            == hex::encode(Sha256::digest(format!("{}\n", package.sha256)))
                            && valid_hash(&proof["startup"]["peer_sha256"]),
                        "Invalid Homebrew or readiness digest"
                    );
                }
                Artifact::Deb | Artifact::Rpm => {
                    if let Some(previous) = shared {
                        ensure!(
                            package.payload.files == previous.files,
                            "DEB and RPM do not use the same immutable input"
                        );
                    } else {
                        shared = Some(&package.payload);
                    }
                    linux::verify_package(root, package, target, &self.gateway_version)?;
                }
                Artifact::Runtime => {
                    ensure!(proof["ui_tree"] == self.ui_tree, "Runtime UI mismatch");
                    linux::verify_runtime(package, target, &self.gateway_version)?;
                }
            }
        }
        ensure!(
            remaining.is_empty(),
            "Missing platform deliverables {remaining:?}"
        );
        Ok(())
    }
}

/// The input tree has one direct directory per target and no supplementary files.
pub(super) fn aggregate(root: &Path, identity: &Value, directory: &Path) -> AnyhowResult<Value> {
    ensure!(
        directory.is_absolute() && directory.canonicalize()? == directory && directory.is_dir(),
        "Non-canonical package input directory"
    );
    let mut records = BTreeMap::new();
    for item in fs::read_dir(directory)? {
        let item = item?;
        let path = item.path();
        ensure!(
            item.file_type()?.is_dir() && path.canonicalize()? == path,
            "Unexpected file in package input root"
        );
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("Invalid target name"))?;
        ensure!(
            Target::ALL.iter().any(|t| t.triple() == name) && path.read_dir()?.count() == 1,
            "Unexpected or incomplete platform input {name}"
        );
        let raw = path.join(receipts::PLATFORM_RESULT);
        let meta = raw.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= receipts::SUMMARY_LIMIT && raw.canonicalize()? == raw,
            "Redirected or oversized platform result"
        );
        let hash = digest(&raw)?;
        let report: Value = read_json(&raw)?;
        ensure!(
            digest(&raw)? == hash
                && records
                    .insert(name, json!({"input_sha256":hash,"report":report}))
                    .is_none(),
            "Repeated or replaced package result"
        );
    }
    let mut report = json!({"schema_version":MATRIX_VERSION,"targets":records});
    report["production_sha256"] = Value::String(review_products(root, identity, &report)?);
    Ok(report)
}

/// Replay the inner platform evidence even if every outer hash has been recomputed.
pub(super) fn verify(root: &Path, identity: &Value, value: &Value) -> AnyhowResult<()> {
    let verified = review_products(root, identity, value)?;
    ensure!(
        value.as_object().is_some_and(|fields| fields.len() == 3)
            && value["production_sha256"] == verified,
        "Different installed product identities"
    );
    Ok(())
}

fn review_products(root: &Path, identity: &Value, value: &Value) -> AnyhowResult<String> {
    let targets = value["targets"].as_object().context("No platform data")?;
    ensure!(
        value["schema_version"] == MATRIX_VERSION && targets.len() == Target::ALL.len(),
        "All four platform results are required"
    );
    let mut archives = BTreeSet::new();
    let mut products = BTreeMap::new();
    let mut ui = None;
    for target in Target::ALL {
        let entry = targets
            .get(target.triple())
            .context("Missing target report")?;
        let raw = &entry["report"];
        let report = Report::deserialize(raw)?;
        ensure!(
            entry["input_sha256"] == hex::encode(Sha256::digest(serde_json::to_vec(raw)?)),
            "Platform source bytes changed"
        );
        report.verify(root, identity, target)?;
        for package in &report.packages {
            let product = package.product(target, &report.ui_tree)?;
            ensure!(
                products.insert(package.filename.clone(), product).is_none(),
                "Repeated product filename across platforms"
            );
        }
        let binding = (report.ui_tree, report.ui_index_sha256);
        if let Some(expected) = &ui {
            ensure!(expected == &binding, "Platforms used different UI assets");
        } else {
            ui = Some(binding);
        }
        for package in report.packages {
            ensure!(
                archives.insert(package.sha256),
                "Reused package across targets or formats"
            );
        }
    }
    ensure!(archives.len() == 8, "Incomplete installation matrix");
    Transcript::compact(&("installed-products-v1", products))
}

/// A build cannot self-certify cross execution. Each native worker uses an empty receipt directory.
pub(super) fn run(target: Target, output: PathBuf) -> AnyhowResult<()> {
    ensure!(
        target.native(),
        "Package qualification requires the actual target platform"
    );
    let root = workspace_root()?;
    let run = RunContext::install()?;
    let identity = ci::identity(&root)?;
    let report = receipts::single_result(&path::absolute(output)?, || {
        capture(&root, &run, &identity, target)
    })?;
    report.verify(&root, &identity, target)?;
    println!(
        "{} verified: {} deliverables",
        target.triple(),
        report.packages.len()
    );
    Ok(())
}

fn capture(
    root: &Path,
    run: &RunContext,
    identity: &Value,
    target: Target,
) -> AnyhowResult<Report> {
    let product = GatewayVersion::resolve(root, run)?;
    let current = env::current_exe()?;
    let verifier = digest(&current)?;
    let store = root.join("ng-gateway-web/ui-dist");
    let ui = UiArtifactStore::new(store.clone(), UiBuildLimits::from_environment()?)?
        .current()?
        .context("Missing package UI")?;
    let tree = ui.id.to_string();
    let index = digest(&store.join("objects").join(&tree).join("index.html"))?;
    let target_dir =
        env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let scratch = Scratch::new(&target_dir)?;
    let inspected = (|| -> AnyhowResult<Report> {
        let work = scratch.capture("package")?;
        let uname = checked_command(root, &work, run, "uname", &["-sm"])?;
        ensure!(
            uname == host_name(target),
            "Different target execution architecture: {uname}"
        );
        let translated = if target.linux() {
            let arch = env::var("RUNNER_ARCH").ok();
            arch.is_some_and(|name| {
                !matches!(
                    (target, name.as_str()),
                    (Target::LinuxArm, "ARM64") | (Target::LinuxIntel, "X64")
                )
            })
        } else {
            let state = checked_command(
                root,
                &work,
                run,
                "sysctl",
                &["-in", "sysctl.proc_translated"],
            )?;
            ensure!(
                matches!(state.as_str(), "" | "0" | "1"),
                "Unknown process translation mode"
            );
            state == "1"
        };
        let packages = if target.linux() {
            linux::capture(root, &work, target, &tree, &index, run, &product)?
        } else {
            vec![homebrew::capture(
                root, &work, target, &tree, &index, run, &product,
            )?]
        };
        Ok(Report {
            schema_version: REPORT_VERSION,
            identity: identity.clone(),
            target,
            gateway_version: product,
            uname,
            execution: if translated {
                "translated".into()
            } else {
                "native".into()
            },
            verifier_sha256: verifier.clone(),
            ui_tree: tree.clone(),
            ui_index_sha256: index,
            packages,
            resources_retired: false,
        })
    })();
    let mut report = match (inspected, scratch.close()) {
        (Ok(report), Ok(())) => report,
        (Err(error), Err(cleanup)) => {
            return Err(error).context(format!("Package cleanup failed: {cleanup:#}"))
        }
        (Err(error), _) | (_, Err(error)) => return Err(error),
    };
    report.resources_retired = true;
    ensure!(
        digest(&current)? == verifier && ci::identity(root)? == *identity,
        "Platform sources or verifier changed"
    );
    report.verify(root, identity, target)?;
    run.check_active()?;
    Ok(report)
}
