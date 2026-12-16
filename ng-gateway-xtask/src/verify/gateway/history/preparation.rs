//! Revalidate the source manifest, real Cargo pins, and physical preparation phases of a read-only receipt.
use super::{successful, Archive, Role};
use crate::verify::{
    abi::digest,
    cargo,
    evidence::{read_json, valid_hash},
    gateway::{
        pairs,
        preparation::round,
        reference::{ORIGINAL, REVISION},
        samples::Resources,
        staging::Overlay,
    },
    release::source_hash,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    os::unix::fs::MetadataExt,
    path::Path,
};

const FILES: [(&str, &str); 11] = [
    ("events", "preparation.tsv"),
    ("peer", "channel-1-peer.jsonl"),
    ("process_resources", "process-resources.json"),
    ("phase_readback", "preparation-phases.json"),
    ("throughput", "preparation-throughput.json"),
    ("steady_start", "steady-start.prom"),
    ("steady_end", "steady-end.prom"),
    ("resident", "resident-owners.json"),
    ("retirement", "process-retirement.json"),
    ("gateway_report", "report.json"),
    ("sqlite", "sqlite-readback.json"),
];

fn object(value: &Value) -> AnyhowResult<&serde_json::Map<String, Value>> {
    value
        .as_object()
        .context("Expected archived preparation map")
}

impl Archive<'_> {
    fn products(&self, build: &Value, role: Role) -> AnyhowResult<()> {
        let candidate = role == Role::Candidate;
        let root = Path::new(build["checkout"].as_str().context("No archived sources")?);
        let profile = if candidate { "measurement" } else { "release" };
        let target = if candidate {
            ensure!(
                root == self.root
                    && build["interface"] == "native_c_v3"
                    && build["gateway_contract"] == "installed-v2",
                "Wrong preparation candidate"
            );
            self.root.join("target")
        } else {
            ensure!(
                super::location(self.root, root)? == root
                    && build["interface"] == "rust_dynamic"
                    && build.get("gateway_contract").is_none()
                    && build["baseline_commit"] == REVISION,
                "Unrelated historical product"
            );
            root.parent()
                .context("No historical root")?
                .join("baseline-target")
        };
        let original: Value = read_json(&self.file(&build["authored_source_inputs"])?)?;
        let overlay: Value = read_json(&self.file(&build["overlay_source_inputs"])?)?;
        let before = &original["inputs_sha256"];
        let after = &overlay["inputs_sha256"];
        ensure!(
            source_hash(before)? == build["origin_source_sha256"]
                && source_hash(after)? == build["instrumented_source_sha256"]
                && overlay["origin_source_sha256"] == build["origin_source_sha256"],
            "Substituted preparation identity"
        );
        let old = object(&overlay["before_sha256"])?;
        let new = object(&overlay["after_sha256"])?;
        if candidate {
            self.sources(before)?;
            ensure!(
                old.is_empty() && new.is_empty() && before == after,
                "Changed current preparation sources"
            );
        } else {
            ensure!(
                build["origin_source_sha256"] == ORIGINAL
                    && build["instrumented_source_sha256"] == Overlay::Preparation.hash()
                    && !old.is_empty()
                    && old
                        .iter()
                        .all(|(name, value)| before.get(name) == Some(value)
                            && new.contains_key(name)),
                "Wrong original preparation overlay"
            );
            let mut restored = object(after)?.clone();
            for (name, value) in new {
                ensure!(
                    restored.remove(name).as_ref() == Some(value),
                    "Replaced observer file"
                );
            }
            restored.extend(old.clone());
            ensure!(
                object(before)? == &restored,
                "Unapproved preparation source change"
            );
            for (name, sha) in object(after)? {
                ensure!(
                    valid_hash(sha)
                        && super::tree::safe(name)
                        && digest(&super::location(self.root, &root.join(name))?)? == *sha,
                    "Changed historical preparation source"
                );
            }
        }
        let terminal = self.file(&build["build_terminal"])?;
        let dir = terminal.parent().context("No original build storage")?;
        let execution: Value = read_json(&terminal)?;
        successful(&execution)?;
        let log = self.file(&build["cargo_events"])?;
        let mut expected = vec!["cargo", "build", "--locked"];
        if candidate {
            expected.extend(["--profile", "measurement"]);
        } else {
            expected.push("--release");
            let base = target
                .parent()
                .and_then(Path::parent)
                .context("Lost original baseline cache root")?;
            if let Some(actual) = execution.get("cargo_build_dir") {
                ensure!(
                    *actual == json!(base.join("baseline-build-cache")),
                    "Changed baseline intermediate cache"
                );
            }
        }
        expected.extend([
            "-p",
            "ng-gateway-bin",
            "-p",
            "ng-driver-modbus",
            "--message-format=json-render-diagnostics",
        ]);
        ensure!(
            terminal == dir.join("terminal.json")
                && log == dir.join("cargo.jsonl")
                && self.file(&execution["log"])? == log
                && execution["cwd"] == json!(root)
                && execution["target"] == json!(target)
                && execution["argv"] == json!(expected)
                && object(&execution["selected_products"])?.len() == 2,
            "Changed preparation build command or target"
        );
        self.file(&execution["stderr"])?;
        let rows = cargo::events(&log)?;
        for (key, artifact, package, program) in [
            ("host", "host", "ng-gateway-bin", "ng-gateway-bin"),
            (
                "image",
                "driver",
                "ng-gateway-southward/modbus",
                "ng_driver_modbus",
            ),
        ] {
            let path = self.file(&build[artifact])?;
            let stat = path.metadata()?;
            let name = if key == "host" {
                program.to_owned()
            } else {
                format!("lib{program}.{}", env::consts::DLL_EXTENSION)
            };
            let original = target.join(profile).join(&name);
            let mut events = rows.iter().filter(|event| {
                event["reason"] == "compiler-artifact"
                    && event["target"]["name"] == program
                    && event["profile"]["test"] == false
            });
            let event = events
                .next()
                .context("Missing preparation compiler event")?;
            let compiler = &event["profile"];
            ensure!(
                events.next().is_none()
                    && path == dir.join(name)
                    && event["manifest_path"] == json!(root.join(package).join("Cargo.toml"))
                    && compiler["opt_level"] == "s"
                    && compiler["debug_assertions"] == false
                    && event["features"] == json!([])
                    && build["feature_selection"][role.name()][key]
                        == json!({"features":[],"profile":compiler})
                    && event["filenames"].as_array().is_some_and(|files| files
                        .iter()
                        .filter(|v| **v == json!(original))
                        .count()
                        == 1)
                    && if key == "host" {
                        event["executable"] == json!(original)
                    } else {
                        event["target"]["crate_types"]
                            .as_array()
                            .is_some_and(|types| types.contains(&json!("cdylib")))
                    },
                "Foreign observed preparation target"
            );
            ensure!(
                execution["selected_products"][key]
                    == json!({"path":path,"sha256":build[artifact]["sha256"],
                "cargo_path":original,"device":stat.dev(),"inode":stat.ino()}),
                "Replaced private preparation pin"
            );
        }
        Ok(())
    }

    fn preparation_side(
        &self,
        entry: &Value,
        role: Role,
        manifest: &Value,
        recipe: &Value,
        seen: &mut BTreeSet<String>,
    ) -> AnyhowResult<Value> {
        let candidate = role == Role::Candidate;
        let trace = self.file(&entry["events"])?;
        let out = trace
            .parent()
            .context("Missing archived preparation output")?;
        ensure!(
            object(entry)?.len() == FILES.len() + 2 + usize::from(candidate)
                && seen.insert(digest(&trace)?),
            "Missing preparation files or reused observation"
        );
        for (field, name) in FILES {
            ensure!(
                self.file(&entry[field])? == out.join(name),
                "Changed original {name}"
            );
        }
        if candidate {
            ensure!(
                self.file(&entry["image_events"])? == out.join("preparation-image.tsv"),
                "Foreign callback evidence"
            );
        }
        let schedule = self.file(&entry["schedule"])?;
        let planned: Value = read_json(&schedule)?;
        let actor = self.file(&entry["terminal"])?;
        let command: Value = read_json(&actor)?;
        let home = out.parent().context("Missing original case directory")?;
        successful(&command)?;
        ensure!(
            schedule == home.join("schedule.json")
                && actor == home.join("terminal.json")
                && command["cwd"] == json!(self.root)
                && command["argv"]
                    == json!(["node", self.file(&recipe["harness"])?, schedule, out]),
            "Original preparation did not use the registered actor"
        );
        for field in ["log", "stderr"] {
            self.file(&command[field])?;
        }
        let mut observation = recipe["observation"].clone();
        if candidate {
            observation["image_allocations"] = json!(true);
            observation["persistent_plan"] = json!(true);
        }
        let input = &planned["channels"][0];
        ensure!(
            planned["role"] == role.name()
                && planned["source_sha256"] == manifest["origin_source_sha256"]
                && planned.get("gateway_contract") == manifest.get("gateway_contract")
                && planned["host"] == manifest["host"]
                && planned["image"] == manifest["driver"]
                && planned["peer"] == recipe["peer"]
                && planned["validator"] == recipe["validator"]
                && planned["preparation"] == observation
                && planned["align_peer_start"] == true
                && planned["channels"].as_array().is_some_and(|v| v.len() == 1)
                && input["channel"] == 1
                && input["sha256"] == recipe["workbook"]["sha256"]
                && input["path"] == recipe["workbook"]["path"]
                && input["point_rows"] == recipe["topology"]["points"]
                && planned["points"] == input["point_rows"]
                && planned["period_ms"] == recipe["topology"]["period_ms"],
            "Changed archived physical plan"
        );
        let report: Value = read_json(&out.join("report.json"))?;
        let database: Value = read_json(&out.join("sqlite-readback.json"))?;
        let retirement: Value = read_json(&out.join("process-retirement.json"))?;
        ensure!(
            report["source_sha256"] == planned["source_sha256"]
                && report["role"] == role.name()
                && report["state"] == "PASSED"
                && report["points"] == planned["points"]
                && report["channels"].as_array().is_some_and(|a| a.len() == 1)
                && report["artifacts"]
                    == json!([
                        planned["host"],
                        planned["image"],
                        planned["peer"],
                        planned["validator"],
                        input
                    ])
                && database
                    == json!([{"channel_id":report["channels"][0]["id"],"devices":1,"points":1000}])
                && retirement
                    == json!({"gateway":{"code":0,"signal":null},"peers":[{"code":null,"signal":"SIGTERM","drain":true,"peer":"channel-1-peer"}]}),
            "Missing original host, peer or persisted topology"
        );
        let resources = Resources::read(out, &planned)?;
        round::read(out, &report, role, &resources.process, true)
    }

    pub(super) fn preparation(&self, receipt: &Path) -> AnyhowResult<Value> {
        let doc: Value = read_json(receipt)?;
        let schedule: Value = read_json(&self.file(&doc["recipe"])?)?;
        let selection = &schedule["feature_selection"];
        let window = &self.policy["observation"];
        ensure!(
            doc["schema_version"] == 4
                && doc["scope"] == "collection_prepare"
                && doc["profile"] == "release"
                && object(&doc["roles"])?.len() == 2
                && schedule["profile"] == self.policy["host_profile"]
                && schedule["topology"]
                    == self.policy["workloads"]["zero_rules"]["baseline_topology"]
                && schedule["observation"]
                    == json!({"warmup_seconds":window["warmup_seconds"],"measurement_seconds":window["measurement_seconds"]})
                && schedule["toolchain"].as_str().map(str::trim_end)
                    == self.inputs.identity["toolchain"].as_str()
                && ["host", "image"]
                    .iter()
                    .all(|&part| selection["baseline"][part]["profile"]
                        == selection["candidate"][part]["profile"]),
            "Changed preparation contract or feature selection"
        );
        let harness = self.root.join("ng-gateway-xtask/verification/performance");
        ensure!(
            self.file(&schedule["harness"])? == harness.join("admit-workbooks.mjs"),
            "Wrong preparation actuator"
        );
        let modules = [
            "archive/observer.mjs",
            "archive/observer-protocol.json",
            "archive/ingress.json",
            "fanout-actor.mjs",
            "mapping-actor.mjs",
            "modbus-peer-relay.mjs",
            "modbus-scan-fence.mjs",
            "monitor-actor.mjs",
        ];
        let declared = object(&schedule["harness_modules"])?;
        ensure!(
            declared.len() == modules.len(),
            "Different original actuator modules"
        );
        for module in modules {
            let name = module
                .rsplit('/')
                .next()
                .context("Missing harness module")?;
            ensure!(
                self.file(declared.get(name).context("Missing harness module")?)?
                    == harness.join(module),
                "Unrelated harness path"
            );
        }
        self.file(&schedule["workbook"])?;
        self.executable(&schedule["peer"], "modbus_peer")?;
        self.executable(&schedule["validator"], "validator")?;
        let mut manifests = BTreeMap::new();
        for role in [Role::Baseline, Role::Candidate] {
            let data: Value = read_json(&self.file(&doc["roles"][role.name()])?)?;
            ensure!(
                [
                    "machine",
                    "toolchain",
                    "target",
                    "feature_selection",
                    "observer",
                    "profile"
                ]
                .iter()
                .all(|&key| data.get(key).is_some() && data[key] == schedule[key]),
                "Incomparable archived preparation build"
            );
            self.products(&data, role)?;
            manifests.insert(role, data);
        }
        ensure!(
            manifests[&Role::Candidate]["origin_source_sha256"]
                != manifests[&Role::Baseline]["origin_source_sha256"],
            "Preparation source and baseline coincide"
        );
        let mut data = Vec::new();
        let mut seen = BTreeSet::new();
        for (i, pair) in doc["pairs"]
            .as_array()
            .context("Missing preparation pair")?
            .iter()
            .enumerate()
        {
            let order = Role::order(i + 1);
            ensure!(
                pair["order"] == json!(order)
                    && pair["pair"] == i + 1
                    && object(&pair["runs"])?.len() == 2,
                "Invalid recorded preparation run order"
            );
            let mut results = json!({});
            for role in order {
                results[role.name()] = self.preparation_side(
                    &pair["runs"][role.name()],
                    role,
                    &manifests[&role],
                    &schedule,
                    &mut seen,
                )?;
            }
            data.push(json!({"pair":i+1,"order":order,"results":results}));
        }
        ensure!(
            data.len() >= super::super::attempts::PAIRS,
            "Insufficient archived pairs"
        );
        let mut result = pairs::compare(
            self.root,
            pairs::Metric::Preparation,
            &self.policy["comparison"],
            &data,
        )?
        .publish(Value::Array(data))?;
        result["scope"] = json!("collection_prepare");
        result["source_sha256"] = manifests[&Role::Candidate]["origin_source_sha256"].clone();
        Ok(result)
    }
}
