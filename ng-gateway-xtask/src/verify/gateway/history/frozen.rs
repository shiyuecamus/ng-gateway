//! Replay only the two approved historical sampling manifests. No archived binary or script is started.
use super::{Archive, Command, File, Pinned, Product, Role, TerminalState};
use crate::verify::{
    abi::digest,
    cargo,
    evidence::{decode, read_json, records, Fingerprint},
    execution::RunContext,
    gateway::{
        admission::{self, Counters},
        attempts::PAIRS,
        dirty, ingress,
        method::{InputMode, Method},
        mqtt::Workload,
        pairs::{self, Metric},
        queues::Queues,
        reference::{self, DirtyBaseline, DirtyMethod, Scope, Shape},
        resume,
        samples::Resources,
        staging::{
            catalog::{self, Contract, PRODUCT, TOOLS},
            tree::{self, Git},
            Overlay,
        },
        Window,
    },
    peers::modbus::VERSION,
    release::inputs::Inputs,
    terminal, Comparison,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::ValueEnum;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env::consts,
    path::{Path, PathBuf},
    str,
};

const ZERO: &str = "d24e53382aaa21e5aee1c021c6767535173d070d6f79bb54fde824fffcf69bff";
const FIXED: &str = "bbfc6ed8ae07020960b01481dd99ef57baaa61a329cf9ecfd072ee6b982a5d50";
const BENCH: &str = "third-party/futures-intrusive/benches/utils/mod.rs";
const LF: &str = "21a3a06cfe929ad1e460571991efac484763b5214e132f8dca3acf22ee625aed";
const CRLF: &str = "a00db13c6f6945a1d1e390e0a35811ac47e355976cf0fff93574da15dfcc4e34";

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
#[value(rename_all = "snake_case")]
pub(crate) enum Historical {
    ZeroRules,
    FixedDirty,
}

struct FrozenRun<'a> {
    archive: &'a Archive<'a>,
    actor: PathBuf,
    relay: Option<PathBuf>,
    index: &'a Value,
    window: Window,
    scope: Historical,
}

fn sources(
    git: &Git<'_>,
    actual: &str,
    expected: &str,
    manifest: &Value,
    events: &Path,
) -> AnyhowResult<(Value, BTreeMap<String, String>)> {
    let present = BTreeMap::<String, Option<String>>::deserialize(manifest)?
        .into_iter()
        .filter_map(|(k, v)| v.map(|sha| (k, sha)))
        .collect::<BTreeMap<_, _>>();
    catalog::check_manifest(expected, actual, &present)?;
    let product = git.inventory(PRODUCT)?;
    let selected = product
        .values()
        .filter(|p| present.contains_key(&p.name) || tree::baseline_file(&p.name))
        .collect::<Vec<_>>();
    let mut original = BTreeMap::new();
    let mut changed = BTreeSet::new();
    git.blobs(&selected, |blob, bytes| {
        let hash = catalog::hash(bytes);
        let observed = present
            .get(&blob.name)
            .context("Sampling manifest omitted a required input")?;
        if *observed != hash {
            ensure!(
                blob.name == BENCH
                    && hash == LF
                    && observed == CRLF
                    && catalog::hash(str::from_utf8(bytes)?.replace('\n', "\r\n").as_bytes())
                        == CRLF,
                "Changed sampling source outside the approved non-built input"
            );
            changed.insert(blob.name.clone());
        }
        original.insert(blob.name.clone(), hash);
        Ok(())
    })?;
    ensure!(
        original.keys().eq(present.keys()),
        "Different retained source inventory"
    );
    if !changed.is_empty() {
        let jobs = cargo::events(events)?;
        let mut compiled = 0;
        for event in &jobs {
            if event["reason"] == "compiler-artifact"
                && event["manifest_path"]
                    .as_str()
                    .is_some_and(|s| s.contains("third-party/futures-intrusive/"))
            {
                compiled += 1;
                ensure!(
                    event["target"]["kind"] == json!(["lib"])
                        && event["target"]["src_path"].as_str().is_some_and(
                            |s| s.ends_with("/third-party/futures-intrusive/src/lib.rs")
                        ),
                    "Historical benchmark helper was built"
                );
            }
        }
        ensure!(
            compiled > 0,
            "No independent evidence for the historical non-built helper"
        );
    }
    Ok((
        json!({"observed_source_sha256":actual,"frozen_source_sha256":catalog::identity(&original)?,
        "unbuilt_checkout_changes":changed}),
        present,
    ))
}

impl Historical {
    pub(in crate::verify) fn read(self, name: &Path) -> AnyhowResult<()> {
        resume::formal()?;
        let root = crate::workspace_root()?.canonicalize()?;
        let origin = super::location(&root, name)?;
        let run = RunContext::install()?;
        let git = Git::new(&root, &run)?;
        let contract = Contract::read(&git)?;
        let policy = catalog::policy(&root)?;
        contract.check_recipe(&policy)?;
        let inputs = Inputs::capture(&root, &run)?;
        let archive = Archive {
            root: &root,
            policy,
            inputs: &inputs,
            run: &run,
        };
        let (base, index, previous, manifest, pin) = match self {
            Self::ZeroRules => {
                let index: Value = read_json(&origin)?;
                Method::load(&root, Comparison::Foundation)?
                    .check(&index, InputMode::Historical)?;
                let base = super::location(&root, &origin.with_file_name("zero-rules"))?;
                let inputs = index["inputs_sha256"].clone();
                (base, index, Value::Null, inputs, ZERO)
            }
            Self::FixedDirty => {
                let mut earlier: Value = read_json(&origin.join("fixed-readback.json"))?;
                let mut prepared: Value = read_json(&origin.join("build-prepared.json"))?;
                ensure!(
                    earlier["original_results_sha256"]
                        == digest(&super::location(&root, &origin.join("results.json"))?)?
                        && prepared["products"] == earlier["inputs"]["products"]["candidate"],
                    "Replaced original fixed-change results or build"
                );
                (
                    origin,
                    earlier["inputs"].take(),
                    earlier["observations"].take(),
                    prepared["sources"].take(),
                    FIXED,
                )
            }
        };
        let (sampling, known) = sources(
            &git,
            index["source_sha256"]["candidate"]
                .as_str()
                .context("Missing sampling identity")?,
            pin,
            &manifest,
            &base.join("candidate-build/cargo.jsonl"),
        )?;
        let actor = contract.recorded_runner(&git, "admit-workbooks.mjs", &known)?;
        let relay = if self == Self::FixedDirty {
            Some(contract.recorded_runner(&git, "mqtt_fanout.py", &known)?)
        } else {
            None
        };
        let trial = FrozenRun {
            archive: &archive,
            actor,
            relay,
            index: &index,
            scope: self,
            window: Window::deserialize(&archive.policy["observation"])?,
        };
        trial.builds(&base)?;
        let result = match self {
            Self::ZeroRules => trial.zero(&base)?,
            Self::FixedDirty => trial.changes(&base, &previous)?,
        };
        run.check_active()?;
        println!(
            "{}",
            json!({"scope":self.to_possible_value().context("Missing diagnostic scope")?.get_name(),
            "formal_acceptance":false,"product_commit":PRODUCT,"verification_commit":TOOLS,"sampling":sampling,"observations":result})
        );
        Ok(())
    }
}

impl FrozenRun<'_> {
    fn builds(&self, work: &Path) -> AnyhowResult<()> {
        let dirty = self.scope == Historical::FixedDirty;
        let index = self.index;
        let base = if dirty {
            work.parent()
                .context("No historical dirty root")?
                .join("reference")
        } else {
            work.join("baseline-repaired")
        };
        let reference = if dirty {
            Overlay::Dirty(DirtyBaseline::Original)
        } else {
            Overlay::ZeroRepair
        };
        let origin = if dirty {
            &index["source_sha256"]["baseline"]
        } else {
            &index["baseline_git_source_sha256"]
        };
        let observed = if dirty {
            &index["baseline_observed_source_sha256"]
        } else {
            &index["source_sha256"]["baseline-repaired"]
        };
        ensure!(
            index["baseline_commit"] == reference::REVISION
                && *origin == reference::ORIGINAL
                && *observed == reference.hash()
                && catalog::identity(&tree::inputs(&base)?)? == reference.hash()
                && index["products"].as_object().is_some_and(|v| v.len() == 2),
            "Changed archived baseline source tree or overlay"
        );
        let feature = catalog::feature()?;
        let host_feature = feature
            .split_once('/')
            .context("Unknown historical host feature")?
            .1;
        let mut profiles = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for role in [Role::Baseline, Role::Candidate] {
            let candidate = role == Role::Candidate;
            let label = if candidate || dirty {
                role.name()
            } else {
                "baseline-repaired"
            };
            let root = if candidate { self.archive.root } else { &base };
            let dir = if dirty && !candidate {
                base.with_file_name("original-build")
            } else {
                work.join(format!("{label}-build"))
            };
            let target = if candidate {
                root.join("target")
            } else if dirty {
                base.with_file_name("cargo-target")
            } else {
                work.join("baseline-target")
            };
            let artifacts = &index["products"][label];
            let metadata: Value = read_json(&super::location(
                self.archive.root,
                &dir.join("terminal.json"),
            )?)?;
            let execution = Command::read(&metadata, TerminalState::Passed)?;
            let selection = Pinned::deserialize(&metadata)?;
            let mut argv = vec![
                "cargo",
                "build",
                "--locked",
                "--release",
                "-p",
                "ng-gateway-bin",
                "-p",
                "ng-driver-modbus",
            ];
            if dirty {
                argv.extend(["-p", "ng-plugin-thingsboard"]);
            }
            argv.extend([
                "--features",
                &feature,
                "--message-format=json-render-diagnostics",
            ]);
            let log = self.archive.file(&metadata["log"])?;
            ensure!(
                self.archive.file(&metadata["stderr"])? == dir.join("cargo.stderr"),
                "Wrong archived compiler diagnostics"
            );
            let mut products = vec![
                (Product::Host, "host", "ng-gateway-bin", "ng-gateway-bin"),
                (
                    Product::Modbus,
                    "image",
                    "ng-gateway-southward/modbus",
                    "ng_driver_modbus",
                ),
            ];
            if dirty {
                products.push((
                    Product::Thingsboard,
                    "thingsboard",
                    "ng-gateway-northward/thingsboard",
                    "ng_plugin_thingsboard",
                ));
            }
            ensure!(
                execution.cwd == root
                    && execution.target == target
                    && execution.argv == argv
                    && log == dir.join("cargo.jsonl")
                    && (dirty || index["cargo_events_sha256"][label] == digest(&log)?)
                    && artifacts
                        .as_object()
                        .is_some_and(|m| m.len() == products.len())
                    && selection.selected_products.len() == products.len(),
                "Changed historical compiler inputs"
            );
            let events = cargo::events(&log)?;
            for (product, item, owner, name) in products {
                let mut rows = events.iter().filter(|r| {
                    r["reason"] == "compiler-artifact"
                        && r["target"]["name"] == name
                        && r["profile"]["test"] == false
                });
                let row = rows.next().context("Missing historical product")?;
                let pinned = self.archive.file(&artifacts[item])?;
                let actual = if product == Product::Host {
                    PathBuf::deserialize(&row["executable"])?
                } else {
                    let libs = Vec::<PathBuf>::deserialize(&row["filenames"])?
                        .into_iter()
                        .filter(|p| {
                            p.extension()
                                .and_then(|s| s.to_str())
                                .is_some_and(|e| matches!(e, "dylib" | "so"))
                        })
                        .collect::<Vec<_>>();
                    ensure!(
                        libs.len() == 1
                            && row["target"]["crate_types"]
                                .as_array()
                                .is_some_and(|items| items.contains(&json!("cdylib"))),
                        "Unknown historical dynamic image"
                    );
                    libs.into_iter().next().context("No image")?
                };
                let expected = if product == Product::Host {
                    json!([host_feature])
                } else {
                    json!([])
                };
                ensure!(
                    rows.next().is_none()
                        && row["manifest_path"] == json!(root.join(owner).join("Cargo.toml"))
                        && row["profile"]["opt_level"] == "s"
                        && row["profile"]["debug_assertions"] == false
                        && row["features"] == expected
                        && actual.starts_with(target.join("release"))
                        && pinned == dir.join(actual.file_name().context("Missing image name")?)
                        && actual
                            .components()
                            .all(|part| !matches!(part, std::path::Component::ParentDir)),
                    "Unrelated historical product or Cargo unit"
                );
                selection.verify(
                    product,
                    &pinned,
                    &actual,
                    Fingerprint::try_from(&artifacts[item]["sha256"])?,
                    &mut seen,
                )?;
                if let Some(old) = profiles.insert(item, row["profile"].clone()) {
                    ensure!(
                        old == row["profile"],
                        "Incomparable original compiler profiles"
                    );
                }
            }
        }
        Ok(())
    }

    fn original(
        &self,
        folder: &Path,
        role: Role,
        change: Option<Shape>,
        failed: bool,
    ) -> AnyhowResult<(Value, Value)> {
        let folder = super::location(self.archive.root, folder)?;
        let path = folder.join(format!("{}.json", role.name()));
        let plan: Value = read_json(&path)?;
        let out = folder.join(role.name());
        let terminal: Value = read_json(&folder.join(format!("{}-terminal.json", role.name())))?;
        let expected = if failed {
            ensure!(role == Role::Baseline, "Not the original failed baseline");
            TerminalState::Failed
        } else {
            TerminalState::Passed
        };
        let execution = Command::read(&terminal, expected)?;
        ensure!(
            execution.cwd == self.archive.root
                && execution.target == self.archive.root.join("target")
                && matches!(execution.argv.as_slice(),["node",actor,input,destination] if Path::new(actor)==self.actor && Path::new(input)==path && Path::new(destination)==out)
                && self.archive.file(&terminal["stderr"])?
                    == folder.join(format!("{}.stderr", role.name()))
                && self.archive.file(&terminal["log"])?
                    == folder.join(format!("{}.stdout", role.name())),
            "Unexpected archived host invocation or streams"
        );
        let label = if change.is_none() && role == Role::Baseline {
            "baseline-repaired"
        } else {
            role.name()
        };
        let index = self.index;
        let inputs = if change.is_some() {
            &index["inputs"]
        } else {
            index
        };
        let products = &index["products"][label];
        let mut expected = json!({"role":role,"source_sha256":index["source_sha256"][label],"host":products["host"],"image":products["image"],
            "peer":inputs["peer"],"validator":inputs["validator"],"align_peer_start":true,"runtime_storage_bytes":536870912,
            "period_ms":100,"observation":self.window});
        if let Some(shape) = change {
            let ready: Value = read_json(&folder.join("relay-ready.json"))?;
            let [port] = <[u16; 1]>::deserialize(&ready["ports"])?;
            ensure!(port != 0, "Unbound historical MQTT port");
            let prefix = format!(
                "foundation{}",
                &hex::encode(Sha256::digest(folder.as_os_str().as_encoded_bytes()))[..16]
            );
            let mut schedule = json!(shape);
            schedule["image"] = products["thingsboard"].clone();
            schedule["ports"] = json!([port]);
            schedule["client_prefix"] = json!(prefix);
            schedule["acks"] = json!(folder.join("broker"));
            expected["points"] = json!(shape.points);
            expected["dirty"] = schedule;
            expected["channels"] = inputs["workbooks"][shape.points.to_string()].clone();
        } else {
            let base = folder.parent().context("No original scale")?;
            let mut books = Vec::new();
            for n in 1..=10 {
                let file =
                    super::location(self.archive.root, &base.join(format!("channel-{n}.xlsx")))?;
                books.push(
                    json!({"channel":n,"point_rows":10000,"path":file,"sha256":digest(&file)?}),
                );
            }
            expected["channels"] = json!(books);
            expected["points"] = json!(100000);
        }
        ensure!(
            plan == expected,
            "Historical command changed its physical input selection"
        );
        for name in ["peer", "validator"] {
            if change.is_some() {
                self.archive.file(&plan[name])?;
            } else {
                let tool = File::deserialize(&plan[name])?;
                ensure!(
                    tool.path.is_absolute()
                        && tool.path.canonicalize()? == tool.path
                        && tool.path.is_file()
                        && digest(&tool.path)? == tool.sha256,
                    "Changed original physical executable"
                );
            }
        }
        for channel in plan["channels"]
            .as_array()
            .context("No declared workbook")?
        {
            self.archive
                .file(&json!({"path":channel["path"],"sha256":channel["sha256"]}))?;
        }
        Ok((plan, terminal))
    }

    fn read(
        &self,
        dir: &Path,
        role: Role,
        plan: &Value,
        shape: Option<Shape>,
        seen: &mut BTreeSet<String>,
    ) -> AnyhowResult<Value> {
        let out = dir.join(role.name());
        let report: Value = read_json(&out.join("report.json"))?;
        let mut artifacts = vec![
            &plan["host"],
            &plan["image"],
            &plan["peer"],
            &plan["validator"],
        ];
        let channels = plan["channels"]
            .as_array()
            .context("Missing original workbook set")?;
        artifacts.extend(channels);
        if shape.is_some() {
            artifacts.push(&plan["dirty"]["image"]);
        }
        let name = if shape.is_some() {
            "fixed_dirty_observation"
        } else {
            "zero_rule_observation"
        };
        ensure!(
            Role::deserialize(&report["role"])? == role
                && report["scope"] == name
                && TerminalState::deserialize(&report["state"])? == TerminalState::Passed
                && report["source_sha256"] == plan["source_sha256"]
                && report["points"] == plan["points"]
                && report["artifacts"] == json!(artifacts)
                && report["configuration_sha256"] == digest(&out.join("gateway.toml"))?,
            "Changed historical physical process"
        );
        let trace = out.join("ingress.tsv");
        let observations = ingress::measure(&trace, self.window)?;
        let sha = digest(&trace)?;
        ensure!(
            sha == report["ingress_sha256"]
                && seen.insert(sha.clone())
                && observations["failed"] == 0
                && observations["committed_batch_ids"]
                    .as_array()
                    .is_some_and(|ids| !ids.is_empty())
                && [
                    "allocated_bytes",
                    "coverage_dispositions",
                    "coverage_checks",
                    "point_key_copy_bytes"
                ]
                .iter()
                .all(|&k| observations[k].is_u64()),
            "Missing or reused original ingress"
        );
        let mut selected = BTreeSet::new();
        let durable: Vec<Value> = read_json(&out.join("sqlite-readback.json"))?;
        let actual = report["channels"]
            .as_array()
            .context("No archived channel identity")?;
        let retirement: Value = read_json(&out.join("process-retirement.json"))?;
        let peers = retirement["peers"]
            .as_array()
            .context("Missing archived peers")?;
        ensure!(
            actual.len() == channels.len()
                && durable.len() == channels.len()
                && peers.len() == channels.len()
                && retirement["gateway"] == json!({"code":0,"signal":null}),
            "Changed original topology or service failure"
        );
        let mut points = 0;
        for (i, installed) in actual.iter().enumerate() {
            let channel = installed["id"].as_u64().context("No physical channel")?;
            let size = channels[i]["point_rows"]
                .as_u64()
                .filter(|v| matches!(v, 1000 | 10000))
                .context("Unexpected historical point count")?;
            points += size;
            ensure!(
                channel > 0
                    && selected.insert(channel)
                    && durable
                        .iter()
                        .filter(|r| r["channel_id"] == channel
                            && r["points"] == size
                            && r["devices"] == size / 1000)
                        .count()
                        == 1
                    && installed["workbook_sha256"] == channels[i]["sha256"]
                    && channels[i]["channel"] == i + 1
                    && channels[i]["path"].is_string(),
                "Incorrect original SQLite quantity or channel"
            );
            let name = format!("channel-{}-peer", i + 1);
            ensure!(
                peers[i]["peer"] == name
                    && peers[i]["signal"] == "SIGTERM"
                    && peers[i]["drain"] == true,
                "Unretired historical peer"
            );
            let mut closed = false;
            records(&out.join(format!("{name}.jsonl")), |line, raw| {
                let row: Value = decode(raw.as_bytes())?;
                if line == 1 {
                    ensure!(
                        row["mode"] == "tcp" && row["library"] == VERSION,
                        "Unrelated original Modbus library"
                    );
                }
                closed = line > 1
                    && row["active"] == 0
                    && row["writes"] == 0
                    && row["reads"].as_u64().is_some_and(|n| n > 0);
                Ok(())
            })?;
            ensure!(closed, "Physical reads did not retire");
        }
        ensure!(
            plan["points"] == points,
            "Wrong historical workbook point sum"
        );
        let counters = admission::collect(&out, &selected, Counters::Normal)?;
        let resources = Resources::read(&out, plan)?;
        let Some(shape) = shape else {
            return Ok(
                json!({"state":"OBSERVED","ingress":observations,"ingress_sha256":sha,"collectors":counters,
                "process":resources.process,"resident_owners":resources.resident}),
            );
        };
        let broker = dir.join("broker/lane-0.jsonl");
        let raw = out.join("dirty-delivery.tsv");
        let dirty_sha = digest(&raw)?;
        let broker_sha = digest(&broker)?;
        ensure!(
            report["dirty_sha256"] == dirty_sha
                && report.get("dirty_queue_sha256").is_none()
                && seen.insert(dirty_sha.clone())
                && seen.insert(broker_sha.clone()),
            "Replayed or incompatible acknowledgement trace"
        );
        let mut result = dirty::measure(
            &json!({"output":out,"broker":broker,"channels":actual,"shape":shape,
            "window":self.window,"ingress":observations,"drained_bytes":null,"typed":false}),
        )?;
        let queues = Queues::historical(&out.join("delivery-queues.json"), Workload::Dirty(shape))?;
        result["queues"] = json!(queues.confirm(&[result["acknowledged_deliveries"]
            .as_u64()
            .context("No acknowledgements")?])?);
        result["state"] = json!("PASSED");
        result["exit_code"] = json!(0);
        result["resources"] = resources.process;
        result["ingress_sha256"] = json!(sha);
        result["dirty_sha256"] = json!(dirty_sha);
        result["broker_sha256"] = json!(broker_sha);
        Ok(result)
    }

    fn zero(&self, base: &Path) -> AnyhowResult<Value> {
        let index = self.index;
        ensure!(
            index["scales"] == json!([100000])
                && index["pairs"] == PAIRS
                && index["compiler"] == self.archive.inputs.identity["toolchain"]
                && index["machine"]
                    .as_str()
                    .is_some_and(|arch| arch == consts::ARCH
                        || (arch == "arm64" && consts::ARCH == "aarch64")),
            "Different historical zero-rule machine or coordinate"
        );
        let mut seen = BTreeSet::new();
        let mut rows = Vec::new();
        let mut end = None;
        for n in 1..=PAIRS {
            let order = Role::order(n);
            let mut roles = json!({});
            let dir = base.join("points-100000").join(format!("pair-{n}"));
            for role in order {
                let (plan, command) = self.original(&dir, role, None, false)?;
                end = Some(terminal::MeasurementEnd::read(&command, end)?);
                roles[role.name()] = self.read(&dir, role, &plan, None, &mut seen)?;
            }
            rows.push(json!({"pair":n,"order":order,"measured":roles}));
        }
        let policy = &self.archive.policy["comparison"];
        let mut outcome =
            pairs::compare(self.archive.root, Metric::Ingress, policy, &rows)?.summary;
        ensure!(
            outcome["thermally_matched_pairs"] == PAIRS
                && outcome["comparison"]["meets_minimum_throughput"] == true,
            "Unqualified 100000-point historical comparison"
        );
        outcome["points"] = json!(100000);
        Ok(json!([outcome]))
    }

    fn archived_change(
        &self,
        path: &Path,
        shape: Shape,
        role: Role,
        earlier: Option<&Value>,
        clock: &mut Option<terminal::MeasurementEnd>,
        seen: &mut BTreeSet<String>,
    ) -> AnyhowResult<Value> {
        let prior = earlier
            .map(|record| TerminalState::deserialize(&record["state"]))
            .transpose()?;
        let failed = prior == Some(TerminalState::Failed);
        let (plan, command) = self.original(path, role, Some(shape), failed)?;
        *clock = Some(terminal::MeasurementEnd::read(&command, *clock)?);
        if failed {
            let exit: Value = read_json(&path.join("baseline/process-retirement.json"))?;
            ensure!(
                exit["gateway"]["code"] == 1 || exit["gateway"]["signal"] == "SIGKILL",
                "Different archived failure"
            );
            return Ok(earlier.context("Missing original failed round")?.clone());
        }
        let ready: Value = read_json(&path.join("relay-ready.json"))?;
        let stopped: Value = read_json(&path.join("relay-terminal.json"))?;
        let port = u16::deserialize(&ready["broker_port"])?;
        let (_, _, records, pending) = Workload::Dirty(shape).limits()?;
        let actual = Vec::<String>::deserialize(&stopped["argv"])?;
        let mut args = vec![
            self.relay
                .as_ref()
                .context("Missing original relay pin")?
                .display()
                .to_string(),
            "--broker-port".into(),
            port.to_string(),
            "--output".into(),
            path.join("broker").display().to_string(),
            "--lanes".into(),
            "1".into(),
            "--slow-ack-delay-ms".into(),
            "0".into(),
        ];
        if shape.changed == 100 {
            args.extend(["--max-lane-records".into(), records.to_string()]);
        }
        args.extend(["--max-pending-packets".into(), pending.to_string()]);
        ensure!(
            port > 0
                && (earlier.is_none() || self.index["broker_port"] == port)
                && actual.first().is_some_and(|s| Path::new(s).is_absolute())
                && actual[1..] == args
                && stopped["exit_code"] == 0
                && stopped["pid"] == ready["pid"]
                && stopped["pid"].as_u64().is_some_and(|id| id > 1)
                && ready["slow_ack_delay_ms"] == 0
                && ready["max_lane_records"] == records
                && ready["max_pending_packets"] == pending,
            "Missing original telemetry relay or changed acknowledgement boundary"
        );
        let out = self.read(path, role, &plan, Some(shape), seen)?;
        if let Some(original) = earlier {
            ensure!(
                original.as_object().is_some_and(|o| o.len() == 5)
                    && [
                        "state",
                        "exit_code",
                        "dirty_sha256",
                        "ingress_sha256",
                        "broker_sha256"
                    ]
                    .iter()
                    .all(|&k| original[k] == out[k]),
                "Substituted historical dirty results"
            );
        }
        Ok(out)
    }

    fn changes(&self, base: &Path, previous: &Value) -> AnyhowResult<Value> {
        let policy = &self.archive.policy;
        let suite = Comparison::Foundation;
        let contract = DirtyMethod::load(self.archive.root, suite, policy)?;
        let selected = contract
            .shapes()
            .iter()
            .copied()
            .filter(|s| s.scope == Scope::FixedDirty)
            .collect::<Vec<_>>();
        let measured = previous
            .as_array()
            .context("Missing retained fixed observations")?;
        ensure!(
            self.index["pairs"] == PAIRS
                && self.index["shapes"] == json!(selected)
                && measured.len() == selected.len(),
            "Wrong fixed sample inventory"
        );
        let mut seen = BTreeSet::new();
        let mut clock = None;
        let mut pending = Vec::new();
        for (shape, old) in selected.into_iter().zip(measured) {
            ensure!(
                Shape::deserialize(old)? == shape,
                "Reordered fixed-change role"
            );
            let mut observations = Vec::new();
            let mut candidates = Vec::new();
            let mut failures = Vec::new();
            let raw = old["pairs"]
                .as_array()
                .context("No retained change pairs")?;
            ensure!((1..=PAIRS).contains(&raw.len()), "Invalid historical count");
            for (i, pair) in raw.iter().enumerate() {
                let number = i + 1;
                let order = Role::order(number);
                ensure!(
                    pair["pair"] == number
                        && <[Role; 2]>::deserialize(&pair["order"])? == order
                        && pair["results"].as_object().is_some_and(|v| v.len() == 2),
                    "Incorrect original fixed-change order"
                );
                let mut results = json!({});
                for role in order {
                    let dir = base.join(format!("{}-{number}-{}", shape.label(), role.name()));
                    let old = &pair["results"][role.name()];
                    let item =
                        self.archived_change(&dir, shape, role, Some(old), &mut clock, &mut seen)?;
                    if role == Role::Candidate {
                        ensure!(
                            TerminalState::deserialize(&item["state"])? == TerminalState::Passed,
                            "Candidate failure is not eligible for resampling"
                        );
                        candidates.push(
                            json!({"round":number,"order":[role],"results":{"candidate":item}}),
                        );
                    } else if TerminalState::deserialize(&item["state"])? == TerminalState::Failed {
                        ensure!(item["detail"].is_string(), "No original failure diagnostic");
                        failures.push(json!({"pair":number,"detail":item["detail"]}));
                    }
                    results[role.name()] = item;
                }
                observations.push(json!({"pair":number,"order":order,"results":results}));
            }
            let replay = pairs::compare(
                self.archive.root,
                Metric::ArchivedChanges,
                &policy["comparison"],
                &observations,
            )?
            .summary;
            ensure!(
                [
                    "thermally_matched_pairs",
                    "throughput_ratio",
                    "confirmed_throughput_ratio",
                    "complete"
                ]
                .iter()
                .all(|&k| replay[k] == old[k]),
                "Different historical paired measurements"
            );
            pending.push((shape, candidates, failures, replay));
        }
        let mut output = Vec::new();
        for (shape, mut candidates, failures, mut replay) in pending {
            let approval = policy["fixed_dirty_baseline_limits"]["coordinates"]
                .as_array()
                .context("Missing limited coordinates")?
                .iter()
                .find(|entry| entry["points"] == shape.points && entry["changed"] == shape.changed);
            if let Some(limit) = approval {
                ensure!(
                    failures.len() == 1
                        && failures[0]["pair"] == candidates.len()
                        && replay["thermally_matched_pairs"] == limit["original_valid_pairs"]
                        && ["throughput_ratio", "confirmed_throughput_ratio"]
                            .iter()
                            .all(|&k| replay[k] == limit["original_pair_subset"][k]),
                    "Lost original fixed-change failure or subset"
                );
                for n in 1..=PAIRS - candidates.len() {
                    let dir = base
                        .join("approved-candidate-only")
                        .join(format!("{}-candidate-{n}", shape.label()));
                    let selected = self.archived_change(
                        &dir,
                        shape,
                        Role::Candidate,
                        None,
                        &mut clock,
                        &mut seen,
                    )?;
                    candidates.push(json!({"round":candidates.len()+1,"order":["candidate"],"results":{"candidate":selected}}));
                }
                replay = pairs::limited(suite, shape, &candidates, limit)?;
                replay["original_failed_rounds"] = json!(failures);
            } else {
                ensure!(
                    failures.is_empty() && candidates.len() == PAIRS,
                    "Incomplete historical fixed sample"
                );
            }
            ensure!(replay["complete"] == true, "Invalid retained view");
            let entry = replay.as_object_mut().context("Missing archived outcome")?;
            entry.extend(json!(shape).as_object().context("Missing shape")?.clone());
            output.push(replay);
        }
        Ok(Value::Array(output))
    }
}
