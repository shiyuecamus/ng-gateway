//! A read-only historical index can describe a previous experiment. It cannot provide a live window.
use super::{
    assembly::Product,
    attempts,
    ingress::TraceSet,
    pairs::IngressScore,
    resume::Receipt,
    staging::{catalog, tree},
    Role, Window,
};
use crate::verify::{
    abi::digest,
    evidence::{decode, read_json, records, valid_hash, Fingerprint, ObservedInput, MAX_BYTES},
    execution::RunContext,
    peers::modbus::VERSION,
    release::{inputs::Inputs, source_hash},
    terminal::{self, MeasurementEnd, TerminalState},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{de::IgnoredAny, Deserialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

pub(in crate::verify) mod frozen;
mod preparation;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    path: PathBuf,
    sha256: String,
}

/// The diagnostic reader cross-checks the retired role in the sealed recipe,
/// each actual command and its artifact inventory. Its path is never opened.
fn historical_schema_identity(recipe: &Value, schedule: &Value) -> AnyhowResult<()> {
    let selected = &schedule["validator"];
    let archived = File::deserialize(selected)?;
    ensure!(
        *selected == recipe["validator"]
            && archived
                .path
                .to_str()
                .and_then(|path| path.strip_prefix('/'))
                .is_some_and(tree::safe)
            && valid_hash(&selected["sha256"]),
        "Missing, changed or malformed historical schema identity"
    );
    for role in ["peer", "host", "image"] {
        let other = &schedule[role];
        ensure!(
            other["path"] != selected["path"] && other["sha256"] != selected["sha256"],
            "Repeated historical schema identity in {role}"
        );
    }
    Ok(())
}

pub(super) struct Archive<'a> {
    pub(super) root: &'a Path,
    pub(super) inputs: &'a Inputs,
    pub(super) policy: Value,
    pub(super) run: &'a RunContext,
}

pub(super) fn location(root: &Path, name: &Path) -> AnyhowResult<PathBuf> {
    let path = root.join(name);
    let relative = path
        .strip_prefix(root)
        .context("Historical reference outside workspace")?;
    ensure!(
        tree::safe(relative.to_str().context("Invalid historical path")?)
            && !relative.starts_with(".hermes")
            && path
                .canonicalize()
                .with_context(|| format!("Missing historical evidence {}", path.display()))?
                == path,
        "Redirected historical reference"
    );
    Ok(path)
}

impl Archive<'_> {
    pub(super) fn file(&self, item: &Value) -> AnyhowResult<PathBuf> {
        let reference = File::deserialize(item)?;
        let path = location(self.root, &reference.path)?;
        ensure!(
            path.is_file() && digest(&path)? == reference.sha256,
            "Historical file changed: {}",
            path.display()
        );
        Ok(path)
    }

    /// The reference pins the same bytes as this local historical projection.
    fn document(&self, item: &Value) -> AnyhowResult<(PathBuf, Value)> {
        let reference = File::deserialize(item)?;
        let path = location(self.root, &reference.path)?;
        let (value, original) = ObservedInput::json(&path, MAX_BYTES)?;
        ensure!(
            reference.sha256 == original.sha256,
            "Historical document changed: {}",
            path.display()
        );
        Ok((path, value))
    }

    fn preparation_peer(&self, item: &Value) -> AnyhowResult<()> {
        let peer = File::deserialize(item)?;
        let path = peer.path;
        ensure!(
            *item == self.inputs.external["modbus_peer"]
                && path.is_absolute()
                && path.canonicalize()? == path
                && path.is_file()
                && path.metadata()?.permissions().mode() & 0o111 != 0
                && digest(&path)? == peer.sha256,
            "Unrelated measurement peer"
        );
        Ok(())
    }

    fn sources(&self, authored: &Value) -> AnyhowResult<()> {
        let select = |v: &Value| -> AnyhowResult<BTreeMap<String, String>> {
            let mut result = BTreeMap::new();
            for (name, sha) in v.as_object().context("No archival source inventory")? {
                if name.ends_with(".rs")
                    || name.ends_with("Cargo.toml")
                    || name.ends_with("Cargo.lock")
                    || name.starts_with("ng-gateway-protocols/iec61850/assets/")
                    || matches!(
                        name.as_str(),
                        "ng-gateway-sdk/abi/ng_gateway_plugin_v3.h"
                            | "ng-gateway-sdk/boot-contract"
                            | ".cargo/config"
                            | ".cargo/config.toml"
                            | ".gitattributes"
                            | "rust-toolchain.toml"
                    )
                {
                    if sha.is_null() {
                        ensure!(
                            !self.root.join(name).try_exists()?,
                            "Missing source now exists"
                        );
                        continue;
                    }
                    ensure!(
                        tree::safe(name) && valid_hash(sha),
                        "Unbound archival source"
                    );
                    result.insert(
                        name.clone(),
                        sha.as_str()
                            .context("Missing original byte hash")?
                            .to_owned(),
                    );
                }
            }
            Ok(result)
        };
        ensure!(
            select(authored)? == select(&self.inputs.hashes)?,
            "Historical product, lock, toolchain or ABI input changed"
        );
        Ok(())
    }

    pub(super) fn diagnostic(&self, file: &Path, method: Receipt) -> AnyhowResult<Value> {
        self.run.check_active()?;
        let selected = location(self.root, file)?;
        let (index, original) = ObservedInput::json(&selected, MAX_BYTES)?;
        let report = match method {
            Receipt::Modbus => self.paired(&index)?,
            Receipt::Preparation => self.preparation(&index)?,
        };
        original.recheck(&selected)?;
        self.run.check_active()?;
        Ok(
            json!({"formal_acceptance":false,"mode":"read_only_replay","index_sha256":original.sha256,"result":report}),
        )
    }
}

/// The original observer predates termination signals and the two shutdown flags.
/// A command exposing any modern shutdown fact must satisfy the complete modern contract.
#[derive(Deserialize)]
struct Command<'a> {
    #[serde(borrow)]
    argv: Vec<&'a str>,
    cwd: &'a Path,
    target: &'a Path,
    state: TerminalState,
    exit_code: i32,
    #[serde(rename = "external_signal")]
    _no_external_signal: (),
    #[serde(rename = "environment_stop")]
    _no_environment_stop: (),
    #[serde(rename = "runner_error")]
    _no_runner_error: (),
    cleanup_error: Option<IgnoredAny>,
    unretired_group_members_after_leader_exit: Vec<i32>,
}

impl<'a> Command<'a> {
    fn read(raw: &'a Value, expected: TerminalState) -> AnyhowResult<Self> {
        let observed = Self::deserialize(raw)?;
        if ["termination_signal", "term_sent", "kill_sent"]
            .iter()
            .any(|k| raw.get(*k).is_some())
        {
            ensure!(
                TerminalState::read_command(raw)? == expected,
                "Incomplete or failed current process"
            );
        }
        ensure!(
            !observed.argv.is_empty()
                && observed.cwd.is_absolute()
                && observed.target.is_absolute()
                && observed.state == expected
                && observed.cleanup_error.is_none()
                && observed
                    .unretired_group_members_after_leader_exit
                    .is_empty()
                && match expected {
                    TerminalState::Passed => observed.exit_code == 0,
                    TerminalState::Failed =>
                        raw.get("cleanup_error").is_some()
                            && (1..=255).contains(&observed.exit_code),
                    _ => false,
                },
            "Inconsistent original measurement terminal"
        );
        Ok(observed)
    }
}

/// Borrow only the inspected Cargo fields. The complete external profile is
/// also compared verbatim across roles, including fields not interpreted here.
#[derive(Deserialize)]
struct CompilerProfile<'a> {
    opt_level: &'a str,
    debug_assertions: bool,
    test: bool,
}

impl CompilerProfile<'_> {
    fn release(&self) -> bool {
        self.opt_level == "s" && !self.test && !self.debug_assertions
    }
}

#[derive(Deserialize)]
struct CargoUnit<'a> {
    #[serde(borrow)]
    kind: Vec<&'a str>,
    #[serde(borrow)]
    crate_types: Vec<&'a str>,
    src_path: &'a Path,
}

#[derive(Deserialize)]
struct ArtifactEvent<'a> {
    manifest_path: &'a Path,
    #[serde(borrow)]
    target: CargoUnit<'a>,
    #[serde(borrow)]
    features: Vec<&'a str>,
    #[serde(borrow)]
    filenames: Vec<&'a Path>,
    #[serde(borrow, deserialize_with = "Option::deserialize")]
    executable: Option<&'a Path>,
    #[serde(borrow)]
    profile: CompilerProfile<'a>,
}

impl Product {
    /// Select a unique non-test artifact from the original Cargo stream.
    /// The mutable Cargo output may be gone. Its hard-link pin is verified separately.
    fn archived<'a>(
        self,
        root: &Path,
        events: &'a [Value],
        features: &[&str],
    ) -> AnyhowResult<(&'a Path, &'a Value)> {
        let (package, name) = match self {
            Self::Host => ("ng-gateway-bin", "ng-gateway-bin"),
            Self::Modbus => ("ng-gateway-southward/modbus", "ng_driver_modbus"),
            Self::Thingsboard => ("ng-gateway-northward/thingsboard", "ng_plugin_thingsboard"),
            Self::Kafka => anyhow::bail!("No frozen Kafka build"),
        };
        let mut matches = events.iter().filter(|row| {
            row["reason"] == "compiler-artifact"
                && row["target"]["name"] == name
                && row["profile"]["test"] == false
        });
        let raw = matches
            .next()
            .with_context(|| format!("Missing historical {name} product"))?;
        let event = ArtifactEvent::deserialize(raw)?;
        let package = root.join(package);
        let (source, kind) = if self == Self::Host {
            ("src/main.rs", "bin")
        } else {
            ("src/lib.rs", "cdylib")
        };
        ensure!(
            matches.next().is_none()
                && event.manifest_path == package.join("Cargo.toml")
                && event.target.src_path == package.join(source)
                && event.target.kind.contains(&kind)
                && event.target.crate_types.contains(&kind)
                && event.profile.release()
                && event.features == features,
            "Foreign historical Cargo unit {name}"
        );
        let path = if self == Self::Host {
            let path = event
                .executable
                .context("Missing historical host executable")?;
            ensure!(
                path.file_name().is_some_and(|n| n == name),
                "Unexpected host filename"
            );
            path
        } else {
            let mut images = event.filenames.iter().copied().filter(|p| {
                p.extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| matches!(s, "dylib" | "so"))
            });
            let image = images.next().context("Missing historical image")?;
            ensure!(
                event.executable.is_none()
                    && images.next().is_none()
                    && image
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .and_then(|s| s.strip_prefix("lib"))
                        == Some(name),
                "Wrong historical image for {name}"
            );
            image
        };
        ensure!(
            path.is_absolute()
                && !path.components().any(|p| matches!(p, Component::ParentDir))
                && event.filenames.iter().filter(|file| **file == path).count() == 1,
            "Ambiguous historical path for {name}"
        );
        Ok((path, &raw["profile"]))
    }
}

/// Private hard links were pinned by the original build. Cargo aliases are mutable.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin<'a> {
    path: &'a Path,
    cargo_path: &'a Path,
    #[serde(borrow)]
    sha256: Fingerprint<'a>,
    device: u64,
    inode: u64,
}

#[derive(Deserialize)]
struct Pinned<'a> {
    #[serde(borrow)]
    selected_products: BTreeMap<Product, Pin<'a>>,
}

impl Pinned<'_> {
    fn verify(
        &self,
        product: Product,
        file: &Path,
        original: &Path,
        digest: Fingerprint<'_>,
        seen: &mut BTreeSet<(u64, u64)>,
    ) -> AnyhowResult<()> {
        let recorded = self
            .selected_products
            .get(&product)
            .context("Missing private product")?;
        let stat = file.symlink_metadata()?;
        let physical = (stat.dev(), stat.ino());
        ensure!(
            recorded.path == file
                && recorded.cargo_path == original
                && recorded.sha256 == digest
                && stat.is_file()
                && (recorded.device, recorded.inode) == physical
                && seen.insert(physical),
            "Replaced or reused private Cargo product {product:?}"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
struct Artifact<'a> {
    filename: &'a str,
    #[serde(borrow)]
    sha256: Fingerprint<'a>,
}

fn artifact_set(archive: &Archive<'_>, manifest: &Value) -> AnyhowResult<BTreeMap<String, String>> {
    let base = location(
        archive.root,
        Path::new(
            manifest["cohort"]
                .as_str()
                .context("No archived build root")?,
        ),
    )?;
    let rows = <[Artifact<'_>; 2]>::deserialize(&manifest["artifacts"])?;
    let mut entries = BTreeMap::new();
    let mut contents = BTreeSet::new();
    for artifact in rows {
        let name = artifact.filename;
        ensure!(
            matches!(name, "ng-gateway-bin" | "libng_driver_modbus.dylib"),
            "Unrecognized Modbus artifact"
        );
        let path = location(archive.root, &base.join(name))?;
        let sha = digest(&path)?;
        ensure!(
            path.is_file()
                && <&str>::from(artifact.sha256) == sha
                && contents.insert(artifact.sha256)
                && entries.insert(name.to_owned(), sha).is_none(),
            "Substituted or repeated Modbus artifact"
        );
    }
    Ok(entries)
}

fn literal(
    archive: &Archive<'_>,
    source: &str,
    prefix: &str,
    suffix: &str,
) -> AnyhowResult<PathBuf> {
    let mut matches = source
        .lines()
        .filter_map(|s| s.strip_prefix(prefix)?.strip_suffix(suffix));
    let selected = matches.next().context("Missing recorded harness input")?;
    ensure!(matches.next().is_none(), "Ambiguous recorded harness input");
    location(archive.root, &decode::<PathBuf>(selected.as_bytes())?)
}

/// The actor must echo the selected source, role and registered point count.
#[derive(Deserialize, PartialEq, Eq)]
struct Run<'a> {
    role: Role,
    #[serde(borrow)]
    source_sha256: Fingerprint<'a>,
    points: NonZeroU64,
}

impl<'a> Run<'a> {
    fn verify(plan: &Value, report: &'a Value, role: Role) -> AnyhowResult<Self> {
        let observed = Self::deserialize(report)?;
        ensure!(
            observed == Run::deserialize(plan)?
                && observed.role == role
                && TerminalState::deserialize(&report["state"])? == TerminalState::Passed,
            "Wrong historical {role:?} measurement or plan"
        );
        Ok(observed)
    }
}

/// Original pair order is data. Some older Modbus records begin with the candidate.
#[derive(Deserialize)]
struct Pair {
    pair: usize,
    order: [Role; 2],
}

impl Pair {
    fn read(raw: &Value, number: usize) -> AnyhowResult<[Role; 2]> {
        let pair = Self::deserialize(raw)?;
        ensure!(
            raw.is_object() && pair.pair == number && pair.order[0] != pair.order[1],
            "Invalid historical pair {number}"
        );
        Ok(pair.order)
    }
}

#[derive(Deserialize)]
struct PeerReadback {
    active: u64,
    writes: u64,
    reads: u64,
}

/// Intermediate records describe individual reads. Only the final state proves retirement.
fn retired_peer(path: &Path) -> AnyhowResult<()> {
    let mut closed = false;
    records(path, |line, text| {
        let data: Value = decode(text.as_bytes())?;
        if line == 1 {
            ensure!(
                data["mode"] == "tcp" && data["library"] == VERSION,
                "Different historical libmodbus peer"
            );
        }
        closed = line > 1
            && data.is_object()
            && PeerReadback::deserialize(&data)
                .is_ok_and(|row| row.active == 0 && row.writes == 0 && row.reads > 0);
        Ok(())
    })?;
    ensure!(
        closed,
        "No independent physical reads or unretired Modbus peer"
    );
    Ok(())
}

#[derive(Deserialize)]
struct ModbusResult<'a> {
    gateway_exit: i32,
    failed: u64,
    peer_version: &'a str,
    source_scope: &'a str,
    cycles: NonZeroU64,
    samples: NonZeroU64,
}

struct Original<'a> {
    entry: &'a Path,
    manifest: Value,
    artifacts: BTreeMap<String, String>,
}

impl Archive<'_> {
    fn paired(&self, index: &Value) -> AnyhowResult<Value> {
        let files = &index["files"];
        ensure!(
            index["schema_version"] == 1 && files.as_object().is_some_and(|s| s.len() == 5),
            "Invalid Modbus receipt index"
        );
        let (baseline, baseline_manifest) = self.document(&files["baseline"])?;
        let (candidate, candidate_manifest) = self.document(&files["candidate"])?;
        let (report_path, report) = self.document(&files["measurements"])?;
        let (_, source) = self.document(&files["source"])?;
        let (_, workload) = self.document(&files["workload"])?;
        let builds = BTreeMap::<Role, Fingerprint<'_>>::deserialize(&report["build_sha256"])?;
        ensure!(
            baseline != candidate
                && builds.len() == 2
                && builds.get(&Role::Baseline) != builds.get(&Role::Candidate),
            "Historical Modbus roles must have independent manifests"
        );
        let feature = catalog::feature()?;
        let mut roles = BTreeMap::new();
        for (role, entry, manifest) in [
            (Role::Baseline, &baseline, baseline_manifest),
            (Role::Candidate, &candidate, candidate_manifest),
        ] {
            ensure!(
                manifest["features"] == json!([feature])
                    && manifest["profile"] == "release"
                    && manifest["observer_sha256"] == report["observer_sha256"]
                    && valid_hash(&manifest["frozen_source_sha256"])
                    && builds
                        .get(&role)
                        .is_some_and(|sha| <&str>::from(*sha) == files[role.name()]["sha256"]),
                "Different benchmark cohort"
            );
            let artifacts = artifact_set(self, &manifest)?;
            roles.insert(
                role,
                Original {
                    entry,
                    manifest,
                    artifacts,
                },
            );
        }
        let active = &roles[&Role::Candidate].manifest;
        let observer = &self.policy["observation"];
        let topology = &self.policy["workloads"]["zero_rules"]["baseline_topology"];
        let authored = &source["inputs_sha256"];
        let compiler = workload["compiler"]
            .as_str()
            .context("No diagnostic compiler")?;
        ensure!(
            source["workspace"] == json!(self.root)
                && source_hash(authored)? == source["main_source_sha256"]
                && source["main_source_sha256"] == active["frozen_source_sha256"]
                && source["cargo_lock_sha256"] == active["cargo_lock_sha256"]
                && active["cargo_lock_sha256"] == self.inputs.hashes["Cargo.lock"]
                && report["scope"] == "dynamic_modbus_1000"
                && report["ui_tree"] == active["ui_tree"]
                && active["ui_tree"] == workload["baseline_ui_tree"]
                && valid_hash(&report["ui_tree"])
                && compiler.trim_end() == self.inputs.identity["toolchain"]
                && ["points", "period_ms"]
                    .iter()
                    .all(|&key| workload[key] == topology[key])
                && ["warmup_seconds", "measurement_seconds"]
                    .iter()
                    .all(|&key| workload[key] == observer[key]),
            "Modbus replay changed the original source, compiler, UI or timing"
        );
        self.sources(authored)?;
        let collector = "ng-gateway-core/src/southward/ingress/collection.rs";
        let source_text = terminal::log(&location(self.root, Path::new(collector))?)?;
        let code = source_text
            .split_once("fn finish_native(")
            .context("Missing original native ingress")?
            .1;
        ensure!(
            code.find("let ingress_started = IngressStart::observe();")
                .zip(code.find(".receive_collection("))
                .is_some_and(|(a, b)| a < b)
                && authored[catalog::OBSERVER] == active["observer_sha256"]
                && valid_hash(&active["observer_sha256"])
                && authored[collector] == digest(&self.root.join(collector))?,
            "Measured ingress starts after the native receive"
        );
        let trials = report["pairs"]
            .as_array()
            .context("No original comparisons")?;
        ensure!(
            trials.len() >= attempts::PAIRS,
            "Insufficient original comparisons"
        );
        let window = Window::deserialize(observer)?;
        let mut frames = BTreeMap::<Role, Vec<Value>>::new();
        let mut raw = Vec::new();
        let mut seen = BTreeSet::new();
        let mut physical = None;
        let mut previous = None;
        let mut clock = None;
        for (index, pair) in trials.iter().enumerate() {
            let order = Pair::read(pair, index + 1)?;
            ensure!(
                previous != Some(order)
                    && pair["results"].as_object().is_some_and(|o| o.len() == 2),
                "Wrong Modbus role order"
            );
            previous = Some(order);
            for role in order {
                let row = &pair["results"][role.name()];
                let name = format!("foundation-{}-{}", index + 1, role.name());
                let (measured, binding) =
                    self.invocation(row, &name, &roles[&role], window, topology, &mut clock)?;
                let shared = (&binding["peer"], &binding["workbook"]);
                ensure!(
                    physical
                        .as_ref()
                        .is_none_or(|v: &(Value, Value)| &v.0 == shared.0 && &v.1 == shared.1)
                        && seen.insert(
                            row["sha256"]["ingress.tsv"]
                                .as_str()
                                .context("No original ingress digest")?
                        ),
                    "Different physical input or repeated Modbus window"
                );
                physical = Some((shared.0.clone(), shared.1.clone()));
                frames.entry(role).or_default().push(measured);
                raw.push(binding);
            }
        }
        let result = IngressScore::original(
            frames
                .get(&Role::Baseline)
                .context("Missing original baseline")?,
            frames
                .get(&Role::Candidate)
                .context("Missing original candidate")?,
            &self.policy["comparison"],
        )?
        .historical(&report)?;
        for file in files
            .as_object()
            .context("Missing archived members")?
            .values()
        {
            self.file(file)?;
        }
        Ok(
            json!({"scope":"dynamic_modbus_1000","pairs":trials.len(),"candidate_source":source["main_source_sha256"],
            "historical_report_terminal":result["terminal"],"zero_rules":result["summary"],
            "round_bindings":raw,"report_sha256":digest(&report_path)?}),
        )
    }

    fn invocation(
        &self,
        row: &Value,
        label: &str,
        build: &Original<'_>,
        window: Window,
        topology: &Value,
        clock: &mut Option<MeasurementEnd>,
    ) -> AnyhowResult<(Value, Value)> {
        let trace = location(
            self.root,
            Path::new(
                row["raw_ingress"]
                    .as_str()
                    .context("Missing archived ingress")?,
            ),
        )?;
        let case = trace.ancestors().nth(3).context("No Modbus case root")?;
        let result = case.join("result");
        ensure!(
            trace.starts_with(&result)
                && trace.file_name().is_some_and(|n| n == "ingress.tsv")
                && row["sha256"].as_object().is_some_and(|o| o.len() == 6),
            "Foreign Modbus trace"
        );
        for name in [
            "ingress.tsv",
            "peer.jsonl",
            "start.prom",
            "end.prom",
            "process-resources.json",
            "terminal.json",
        ] {
            let file = if name == "terminal.json" {
                case.join(name)
            } else {
                trace.with_file_name(name)
            };
            ensure!(
                digest(&location(self.root, &file)?)? == row["sha256"][name],
                "Replaced historical observation {name}"
            );
        }
        let command: Value = read_json(&case.join("terminal.json"))?;
        let execution = Command::read(&command, TerminalState::Passed)?;
        *clock = Some(MeasurementEnd::read(&command, *clock)?);
        let harness = location(self.root, &case.join("collect.mjs"))?;
        ensure!(
            execution.cwd == self.root
                && execution.argv
                    == [
                        "node",
                        harness.to_str().context("Invalid archived harness")?,
                        "1",
                        &window.warmup_seconds.to_string(),
                        &window.measurement_seconds.to_string(),
                        label
                    ],
            "Wrong original Modbus invocation"
        );
        let log = self.file(&command["log"])?;
        let diagnostics = self.file(&command["stderr"])?;
        let script = terminal::log(&harness)?;
        let evidence = literal(self, &script, "const evidence = ", ";")?;
        ensure!(literal(self,&script,"const result = ",";")?==result
            &&literal(self,&script,"const artifact = JSON.parse(await readFile(",", 'utf8'));")?==build.entry
            &&script.lines().any(|s|s=="const peerBinary = join(evidence, 'reference-modbus/libmodbus-reference-peer');")
            &&script.lines().any(|s|s=="const workbook = join(evidence, 'performance/workbooks/host-modbus-device-points.xlsx');"),
            "Original controller selected a different Modbus input");
        let program = location(
            self.root,
            &evidence.join("reference-modbus/libmodbus-reference-peer"),
        )?;
        let workbook = location(
            self.root,
            &evidence.join("performance/workbooks/host-modbus-device-points.xlsx"),
        )?;
        let inputs = location(self.root, &result.join("inputs.json"))?;
        let (binding, original_inputs) = ObservedInput::json(&inputs, MAX_BYTES)?;
        ensure!(
            binding["host_sha256"] == build.artifacts["ng-gateway-bin"]
                && binding["driver_sha256"] == build.artifacts["libng_driver_modbus.dylib"]
                && binding["peer_sha256"] == digest(&program)?
                && binding["source_sha256"] == build.manifest["frozen_source_sha256"]
                && binding["trials"] == 1
                && binding["period"] == topology["period_ms"]
                && binding["warmupSeconds"] == window.warmup_seconds
                && binding["measureSeconds"] == window.measurement_seconds,
            "Original host, driver or observation interval changed"
        );
        let result_file = location(self.root, &trace.with_file_name("result.json"))?;
        let (observed, original_result) = ObservedInput::json(&result_file, MAX_BYTES)?;
        let inventory: Value = read_json(&location(
            self.root,
            &trace.with_file_name("topology.json"),
        )?)?;
        let [sample]: [Value; 1] = read_json(&location(self.root, &result.join("samples.json"))?)?;
        let terminal = ModbusResult::deserialize(&observed)?;
        ensure!(
            observed == sample
                && terminal.gateway_exit == 0
                && terminal.failed == 0
                && terminal.peer_version == VERSION
                && build.manifest["status"] == terminal.source_scope
                && observed["topology"] == inventory
                && inventory["points"] == topology["points"]
                && inventory["devices"] == topology["devices"]
                && inventory["workbook_sha256"] == digest(&workbook)?
                && row["scraped"].as_object().is_some_and(|m| m.len() == 5
                    && [
                        "samples",
                        "elapsed",
                        "cycles",
                        "throughput",
                        "collect_cycle_seconds_upper"
                    ]
                    .iter()
                    .all(|&key| m.get(key) == observed.get(key) && m.contains_key(key))),
            "Unrelated Modbus process or management readback"
        );
        retired_peer(&trace.with_file_name("peer.jsonl"))?;
        let cycles = terminal.cycles;
        let samples = terminal.samples;
        ensure!(
            log == case.join("command.log")
                && diagnostics == case.join("command.stderr")
                && terminal::log(&log)?.contains(&format!(
                    "trial 1: {cycles} complete batches, {samples} accepted samples,"
                )),
            "Modbus process did not retire or did not corroborate the sampled batch"
        );
        let row_summary = &row["ingress"];
        let evidence = TraceSet::default().original(
            trace.parent().context("No historical trace directory")?,
            Some("ingress.tsv"),
            window,
        )?;
        evidence.match_summary(
            &json!({"accepted":row_summary["accepted"],"duration_ns":row_summary["duration_ns"],
            "ingress_p99_ns":row_summary["p99_ns"]}),
        )?;
        let measured = evidence.data;
        ensure!(
            measured["failed"] == 0
                && measured == row["ingress"]
                && measured["accepted"]
                    .as_u64()
                    .is_some_and(|n| n > 0 && n.is_multiple_of(1000))
                && evidence.sha256 == row["sha256"]["ingress.tsv"],
            "Replayed counters differ from original ingress"
        );
        original_inputs.recheck(&inputs)?;
        original_result.recheck(&result_file)?;
        Ok((
            measured,
            json!({"order":label,"script":digest(&harness)?,"result":original_result.sha256,
            "observed_inputs":original_inputs.sha256,"command_log":digest(&log)?,"peer":binding["peer_sha256"],"workbook":inventory["workbook_sha256"]}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{artifact_set, retired_peer, Archive, Command, Pair, Pinned, Run};
    use crate::verify::{
        abi::digest,
        evidence::Fingerprint,
        execution::RunContext,
        gateway::{assembly::Product, Role},
        release::inputs::{Inputs, Origin},
        terminal::TerminalState,
    };
    use anyhow::{Context, Result as AnyhowResult};
    use serde::Deserialize;
    use serde_json::{json, Value};
    use std::{collections::BTreeSet, fs, os::unix::fs::MetadataExt, path::Path, slice};

    #[test]
    fn retired_program_is_only_checked_as_an_archived_identity() -> AnyhowResult<()> {
        let pin = |name: &str, byte: &str| json!({"path":format!("/retired/{name}"), "sha256":byte.repeat(64)});
        let plan = json!({"peer":pin("reference","1"), "host":pin("host","2"), "image":pin("image","3"), "validator":pin("schema","4")});
        let recipe = json!({"validator":plan["validator"]});
        super::historical_schema_identity(&recipe, &plan)?;
        for replacement in [
            Value::Null,
            plan["peer"].clone(),
            plan["host"].clone(),
            plan["image"].clone(),
            pin("reference", "4"),
            pin("other", "2"),
            pin("schema", "?"),
            pin("../alias", "4"),
        ] {
            let mut changed = plan.clone();
            changed["validator"] = replacement;
            assert!(super::historical_schema_identity(&changed, &changed).is_err());
        }
        let mut changed = plan.clone();
        changed["validator"] = pin("other", "5");
        assert!(super::historical_schema_identity(&recipe, &changed).is_err());
        Ok(())
    }

    #[test]
    fn independent_equal_bytes_still_need_distinct_pins_and_roles() -> AnyhowResult<()> {
        let storage = tempfile::tempdir()?;
        let root = storage.path().canonicalize()?;
        let mut seen = BTreeSet::new();
        for name in ["candidate", "baseline"] {
            let actual = root.join(name);
            fs::write(&actual, b"same data")?;
            let cargo = root.join(format!("cargo-{name}"));
            let stat = actual.metadata()?;
            let sha = json!(digest(&actual)?);
            let metadata = json!({"selected_products":{"host":{"path":actual,"cargo_path":cargo,
                "sha256":sha,"device":stat.dev(),"inode":stat.ino()}}});
            let pin = Pinned::deserialize(&metadata)?;
            let hash = Fingerprint::try_from(&sha)?;
            pin.verify(Product::Host, &actual, &cargo, hash, &mut seen)?;
            assert!(pin
                .verify(Product::Host, &actual, &cargo, hash, &mut seen)
                .is_err());
            assert!(pin
                .verify(Product::Modbus, &actual, &cargo, hash, &mut seen)
                .is_err());
        }
        Ok(())
    }

    #[test]
    fn original_pair_role_window_and_physical_terminal_are_independent() -> AnyhowResult<()> {
        let ordered = json!({"pair":2,"order":["candidate","baseline"]});
        assert_eq!(Pair::read(&ordered, 2)?, [Role::Candidate, Role::Baseline]);
        assert!(Pair::read(&ordered, 1).is_err());
        assert!(Pair::read(&json!({"pair":1,"order":["baseline","baseline"]}), 1).is_err());
        let plan = json!({"source_sha256":"1".repeat(64),"points":1000,"role":"candidate"});
        let mut report = plan.clone();
        report["state"] = json!("PASSED");
        Run::verify(&plan, &report, Role::Candidate)?;
        assert!(Run::verify(&plan, &report, Role::Baseline).is_err());
        for (field, value) in [
            ("points", json!(0)),
            ("state", json!("FAILED")),
            ("source_sha256", json!("2".repeat(64))),
            ("role", json!("baseline")),
        ] {
            let mut bad = report.clone();
            bad[field] = value;
            assert!(
                Run::verify(&plan, &bad, Role::Candidate).is_err(),
                "{field}"
            );
        }
        let dir = tempfile::tempdir()?;
        let log = dir.path().join("peer.jsonl");
        let hello = json!({"mode":"tcp","library":"3.2.0"});
        let settled = json!({"reads":2,"active":0,"writes":0});
        fs::write(&log, format!("{hello}\n{settled}\n"))?;
        retired_peer(&log)?;
        for field in ["reads", "active", "writes"] {
            let mut bad = settled.clone();
            bad[field] = json!(if field == "reads" { 0 } else { 1 });
            fs::write(&log, format!("{hello}\n{settled}\n{bad}\n"))?;
            assert!(retired_peer(&log).is_err(), "{field}");
        }
        Ok(())
    }

    #[test]
    fn historical_commands_cannot_shed_modern_wait_facts_after_a_failure() -> AnyhowResult<()> {
        let mut raw = json!({"state":"PASSED","argv":["cargo"],"cwd":"/root","target":"/root/target","exit_code":0,
            "environment_stop":null,"external_signal":null,"runner_error":null,"unretired_group_members_after_leader_exit":[]});
        Command::read(&raw, TerminalState::Passed)?;
        for (key, value) in [
            ("term_sent", json!(false)),
            ("kill_sent", json!(false)),
            ("termination_signal", Value::Null),
            ("external_signal", json!(15)),
            ("cleanup_error", json!("unretired")),
            ("exit_code", json!(1)),
        ] {
            let mut changed = raw.clone();
            changed[key] = value;
            assert!(
                Command::read(&changed, TerminalState::Passed).is_err(),
                "{key}"
            );
        }
        raw["state"] = json!("FAILED");
        raw["exit_code"] = json!(1);
        raw["cleanup_error"] = Value::Null;
        Command::read(&raw, TerminalState::Failed)?;
        raw["termination_signal"] = json!(15);
        assert!(Command::read(&raw, TerminalState::Failed).is_err());
        Ok(())
    }

    #[test]
    fn each_legacy_product_must_own_its_source_profile_and_output() -> AnyhowResult<()> {
        let root = Path::new("/workspace");
        let path = "/target/release/ng-gateway-bin";
        let event = json!({"reason":"compiler-artifact","manifest_path":"/workspace/ng-gateway-bin/Cargo.toml",
            "target":{"name":"ng-gateway-bin","kind":["bin"],"crate_types":["bin"],"src_path":"/workspace/ng-gateway-bin/src/main.rs"},
            "profile":{"opt_level":"s","debug_assertions":false,"test":false},"features":[],
            "filenames":[path],"executable":path});
        let select = |events: &[Value]| {
            Product::Host
                .archived(root, events, &[])
                .map(|(p, _)| p.to_owned())
        };
        assert_eq!(select(slice::from_ref(&event))?, Path::new(path));
        assert!(select(&[event.clone(), event.clone()]).is_err());
        for (field, value) in [
            ("/manifest_path", json!("/other/ng-gateway-bin/Cargo.toml")),
            (
                "/target/src_path",
                json!("/workspace/ng-gateway-bin/tests/main.rs"),
            ),
            ("/target/kind", json!(["test"])),
            ("/target/crate_types", json!(["cdylib"])),
            ("/features", json!(["observer"])),
            ("/profile/opt_level", json!("3")),
            ("/profile/debug_assertions", json!(true)),
            ("/profile/test", json!(true)),
            ("/filenames", json!([])),
            ("/executable", Value::Null),
        ] {
            let mut changed = event.clone();
            *changed
                .pointer_mut(field)
                .context("Missing compiler field")? = value;
            assert!(select(&[changed]).is_err(), "{field}");
        }
        let driver = "/target/release/libng_driver_modbus.dylib";
        let dynamic = json!({"reason":"compiler-artifact","manifest_path":"/workspace/ng-gateway-southward/modbus/Cargo.toml",
            "target":{"name":"ng_driver_modbus","kind":["cdylib","rlib"],"crate_types":["cdylib","rlib"],
                "src_path":"/workspace/ng-gateway-southward/modbus/src/lib.rs"},
            "profile":event["profile"],"features":[],"filenames":[driver,"/target/release/libng_driver_modbus.rlib"],"executable":null});
        Product::Modbus.archived(root, slice::from_ref(&dynamic), &[])?;
        assert!(Product::Host.archived(root, &[dynamic], &[]).is_err());
        Ok(())
    }

    #[test]
    fn the_archived_host_cannot_supply_the_driver_even_with_a_new_manifest() -> AnyhowResult<()> {
        let storage = tempfile::tempdir()?;
        let root = storage.path().canonicalize()?;
        let cohort = root.join("cohort");
        fs::create_dir(&cohort)?;
        let inputs = Inputs {
            origin: Origin::Registered,
            identity: Value::Null,
            hashes: Value::Null,
            external: Value::Null,
        };
        let run = RunContext::install()?;
        let archive = Archive {
            root: &root,
            inputs: &inputs,
            policy: Value::Null,
            run: &run,
        };
        let host = cohort.join("ng-gateway-bin");
        let image = cohort.join("libng_driver_modbus.dylib");
        fs::write(&host, "host")?;
        fs::write(&image, "image")?;
        let read = || -> AnyhowResult<_> {
            let object = json!({"cohort":cohort,"artifacts":[
                {"filename":"ng-gateway-bin","sha256":digest(&host)?},
                {"filename":"libng_driver_modbus.dylib","sha256":digest(&image)?}]});
            artifact_set(&archive, &object)
        };
        read()?;
        fs::remove_file(&image)?;
        fs::hard_link(&host, &image)?;
        assert!(read().is_err(), "One original filled two product roles");
        Ok(())
    }
}
