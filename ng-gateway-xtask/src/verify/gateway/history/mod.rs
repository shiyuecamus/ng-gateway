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
    evidence::{decode, read_json, records, valid_hash, Fingerprint},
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
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub(in crate::verify) mod frozen;
mod preparation;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    path: PathBuf,
    sha256: String,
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

    fn executable(&self, item: &Value, key: &str) -> AnyhowResult<PathBuf> {
        let expected = &self.inputs.external[key];
        let reference = File::deserialize(item)?;
        let path = reference.path;
        ensure!(
            *item == *expected
                && path.is_absolute()
                && path.canonicalize()? == path
                && path.is_file()
                && path.metadata()?.permissions().mode() & 0o111 != 0
                && digest(&path)? == reference.sha256,
            "Unrelated external measurement executable"
        );
        Ok(path)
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
        let hash = digest(&selected)?;
        let report = match method {
            Receipt::Modbus => self.paired(&selected)?,
            Receipt::Preparation => self.preparation(&selected)?,
        };
        ensure!(
            hash == digest(&selected)?,
            "Historical receipt changed during replay"
        );
        self.run.check_active()?;
        Ok(
            json!({"formal_acceptance":false,"mode":"read_only_replay","index_sha256":hash,"result":report}),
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
            observed.state == expected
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

struct Original<'a> {
    entry: &'a Path,
    manifest: Value,
    artifacts: BTreeMap<String, String>,
}

impl Archive<'_> {
    fn paired(&self, path: &Path) -> AnyhowResult<Value> {
        let index: Value = read_json(path)?;
        let files = &index["files"];
        ensure!(
            index["schema_version"] == 1 && files.as_object().is_some_and(|s| s.len() == 5),
            "Invalid Modbus receipt index"
        );
        let baseline = self.file(&files["baseline"])?;
        let candidate = self.file(&files["candidate"])?;
        let report_path = self.file(&files["measurements"])?;
        let source: Value = read_json(&self.file(&files["source"])?)?;
        let report: Value = read_json(&report_path)?;
        let workload: Value = read_json(&self.file(&files["workload"])?)?;
        let builds = BTreeMap::<Role, Fingerprint<'_>>::deserialize(&report["build_sha256"])?;
        ensure!(
            baseline != candidate
                && builds.len() == 2
                && builds.get(&Role::Baseline) != builds.get(&Role::Candidate),
            "Historical Modbus roles must have independent manifests"
        );
        let feature = catalog::feature()?;
        let mut roles = BTreeMap::new();
        for (role, entry) in [(Role::Baseline, &baseline), (Role::Candidate, &candidate)] {
            let manifest: Value = read_json(entry)?;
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
            let order = <[Role; 2]>::deserialize(&pair["order"])?;
            ensure!(
                pair["pair"] == index + 1
                    && order[0] != order[1]
                    && previous != Some(order)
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
        let binding: Value = read_json(&inputs)?;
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
        let observed: Value = read_json(&result_file)?;
        let inventory: Value = read_json(&location(
            self.root,
            &trace.with_file_name("topology.json"),
        )?)?;
        let [sample]: [Value; 1] = read_json(&location(self.root, &result.join("samples.json"))?)?;
        ensure!(
            observed == sample
                && observed["gateway_exit"] == 0
                && observed["failed"] == 0
                && observed["peer_version"] == VERSION
                && observed["source_scope"] == build.manifest["status"]
                && observed["source_scope"].is_string()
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
        let mut closed = false;
        #[derive(Deserialize)]
        struct PeerReadback {
            active: u64,
            writes: u64,
            reads: u64,
        }
        records(&trace.with_file_name("peer.jsonl"), |line, text| {
            let data: Value = decode(text.as_bytes())?;
            if line == 1 {
                ensure!(
                    data["mode"] == "tcp" && data["library"] == VERSION,
                    "Different libmodbus peer"
                );
            }
            closed = line > 1
                && PeerReadback::deserialize(&data).is_ok_and(|snapshot| {
                    snapshot.active == 0 && snapshot.writes == 0 && snapshot.reads > 0
                });
            Ok(())
        })?;
        let cycles = observed["cycles"]
            .as_u64()
            .context("Missing original cycle count")?;
        let samples = observed["samples"]
            .as_u64()
            .context("Missing original point count")?;
        ensure!(
            closed
                && log == case.join("command.log")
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
        Ok((
            measured,
            json!({"order":label,"script":digest(&harness)?,"result":digest(&result_file)?,
            "observed_inputs":digest(&inputs)?,"command_log":digest(&log)?,"peer":binding["peer_sha256"],"workbook":inventory["workbook_sha256"]}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{artifact_set, digest, Archive, Command, Inputs, RunContext, TerminalState};
    use anyhow::Result as AnyhowResult;
    use serde_json::{json, Value};
    use std::fs;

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
    fn the_archived_host_cannot_supply_the_driver_even_with_a_new_manifest() -> AnyhowResult<()> {
        let storage = tempfile::tempdir()?;
        let root = storage.path().canonicalize()?;
        let cohort = root.join("cohort");
        fs::create_dir(&cohort)?;
        let inputs = Inputs {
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
