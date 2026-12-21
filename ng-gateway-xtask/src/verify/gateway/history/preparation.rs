//! Revalidate the source manifest, real Cargo pins, and physical preparation phases of a read-only receipt.
use super::{
    super::attempts, tree, Archive, Command, CompilerProfile, Pair, Pinned, Product, Role, Run,
};
use crate::{
    package::native::Target,
    verify::{
        abi::digest,
        cargo,
        evidence::{read_json, valid_hash, Fingerprint},
        gateway::{
            pairs::{self, Metric},
            preparation::round,
            reference::{ORIGINAL, REVISION},
            samples::Resources,
            staging::Overlay,
        },
        release::source_hash,
        terminal::{MeasurementEnd, TerminalState},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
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

fn object(value: &Value) -> AnyhowResult<&Map<String, Value>> {
    value
        .as_object()
        .context("Expected archived preparation map")
}

/// Every overwritten entry must be declared on both sides. The remaining
/// entries of the two sorted JSON maps must match without cloning either map.
fn verify_overlay(
    before: &Map<String, Value>,
    after: &Map<String, Value>,
    old: &Map<String, Value>,
    new: &Map<String, Value>,
) -> AnyhowResult<()> {
    ensure!(
        !old.is_empty()
            && old
                .iter()
                .all(|(name, value)| before.get(name) == Some(value) && new.contains_key(name))
            && new
                .iter()
                .all(|(name, value)| after.get(name) == Some(value))
            && before
                .iter()
                .filter(|(name, _)| !old.contains_key(*name))
                .eq(after.iter().filter(|(name, _)| !new.contains_key(*name))),
        "Unapproved preparation source change"
    );
    Ok(())
}

/// The schema-v4 actor recorded every role and both products, even for an empty feature list.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Configuration<'a> {
    #[serde(rename = "features")]
    _features: [String; 0],
    #[serde(borrow)]
    profile: CompilerProfile<'a>,
}

#[derive(Deserialize)]
struct Recipe<'a> {
    toolchain: &'a str,
    target: &'a str,
    #[serde(borrow)]
    observer: BTreeMap<&'a str, Fingerprint<'a>>,
    #[serde(borrow)]
    feature_selection: BTreeMap<Role, BTreeMap<Product, Configuration<'a>>>,
}

impl Recipe<'_> {
    fn verify(raw: &Value, compiler: &str) -> AnyhowResult<()> {
        let selected = Recipe::deserialize(raw)?;
        let target = Target::compiler_host(compiler)?;
        let machine = &raw["machine"];
        ensure!(
            selected.toolchain.trim_end() == compiler
                && selected.target == target.triple()
                && machine["architecture"] == target.machine()
                && machine["system"] == if target.linux() { "Linux" } else { "Darwin" }
                && machine["release"].as_str().is_some_and(|v| !v.is_empty())
                && !selected.observer.is_empty()
                && selected.observer.keys().all(|path| tree::safe(path)),
            "Unbound preparation toolchain, observer or machine"
        );
        let selection = &raw["feature_selection"];
        for role in [Role::Baseline, Role::Candidate] {
            let units = selected
                .feature_selection
                .get(&role)
                .context("Missing preparation role")?;
            ensure!(
                units.keys().copied().eq([Product::Host, Product::Modbus])
                    && units.values().all(|unit| unit.profile.release()),
                "Invalid preparation product selection for {role:?}"
            );
        }
        for name in ["host", "image"] {
            let profile = &selection["baseline"][name]["profile"];
            ensure!(
                profile.is_object() && *profile == selection["candidate"][name]["profile"],
                "Missing or different preparation profile for {name}"
            );
        }
        Ok(())
    }
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(variant_identifier)]
enum Interface {
    #[serde(rename = "native_c_v3")]
    Native,
    #[serde(rename = "rust_dynamic")]
    Dynamic,
}

#[derive(Deserialize)]
struct Build<'a> {
    checkout: &'a Path,
    interface: Interface,
    #[serde(borrow)]
    origin_source_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    instrumented_source_sha256: Fingerprint<'a>,
}

#[derive(Default)]
struct Trials {
    previous: Option<MeasurementEnd>,
    traces: BTreeSet<String>,
}

impl Archive<'_> {
    fn products(
        &self,
        build: &Value,
        role: Role,
        seen: &mut BTreeSet<(u64, u64)>,
    ) -> AnyhowResult<()> {
        let candidate = role == Role::Candidate;
        let original = Build::deserialize(build)?;
        let root = original.checkout;
        let profile = if candidate { "measurement" } else { "release" };
        let target = if candidate {
            ensure!(
                root == self.root
                    && original.interface == Interface::Native
                    && build["gateway_contract"] == "installed-v2",
                "Wrong preparation candidate"
            );
            self.root.join("target")
        } else {
            ensure!(
                super::location(self.root, root)? == root
                    && original.interface == Interface::Dynamic
                    && build.get("gateway_contract").is_none()
                    && build["baseline_commit"] == REVISION,
                "Unrelated historical product"
            );
            root.parent()
                .context("No historical root")?
                .join("baseline-target")
        };
        let (_, authored) = self.document(&build["authored_source_inputs"])?;
        let (_, overlay) = self.document(&build["overlay_source_inputs"])?;
        let before = &authored["inputs_sha256"];
        let after = &overlay["inputs_sha256"];
        ensure!(
            source_hash(before)? == <&str>::from(original.origin_source_sha256)
                && source_hash(after)? == <&str>::from(original.instrumented_source_sha256)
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
                    && build["instrumented_source_sha256"] == Overlay::Preparation.hash(),
                "Wrong original preparation overlay"
            );
            let after = object(after)?;
            verify_overlay(object(before)?, after, old, new)?;
            for (name, sha) in after {
                ensure!(
                    valid_hash(sha)
                        && tree::safe(name)
                        && digest(&super::location(self.root, &root.join(name))?)? == *sha,
                    "Changed historical preparation source"
                );
            }
        }
        let (terminal, execution) = self.document(&build["build_terminal"])?;
        let dir = terminal.parent().context("No original build storage")?;
        let compiler = Command::read(&execution, TerminalState::Passed)?;
        let pinned = Pinned::deserialize(&execution)?;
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
                && compiler.cwd == root
                && compiler.target == target
                && compiler.argv == expected
                && pinned.selected_products.len() == 2,
            "Changed preparation build command or target"
        );
        ensure!(
            self.file(&execution["stderr"])? == dir.join("cargo.stderr"),
            "Wrong preparation compiler diagnostics"
        );
        let rows = cargo::events(&log)?;
        for (product, key, artifact) in [
            (Product::Host, "host", "host"),
            (Product::Modbus, "image", "driver"),
        ] {
            let path = self.file(&build[artifact])?;
            let (original, compiler) = product.archived(root, &rows, &[])?;
            let name = original
                .file_name()
                .context("Missing archived product name")?;
            ensure!(
                path == dir.join(name)
                    && original == target.join(profile).join(name)
                    && build["feature_selection"][role.name()][key]["profile"] == *compiler,
                "Foreign observed preparation target {key}"
            );
            pinned.verify(
                product,
                &path,
                original,
                Fingerprint::try_from(&build[artifact]["sha256"])?,
                seen,
            )?;
        }
        Ok(())
    }

    fn preparation_side(
        &self,
        entry: &Value,
        role: Role,
        manifest: &Value,
        recipe: &Value,
        trials: &mut Trials,
    ) -> AnyhowResult<Value> {
        let candidate = role == Role::Candidate;
        let trace = self.file(&entry["events"])?;
        let out = trace
            .parent()
            .context("Missing archived preparation output")?;
        ensure!(
            object(entry)?.len() == FILES.len() + 2 + usize::from(candidate)
                && trials.traces.insert(digest(&trace)?),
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
        let (schedule, planned) = self.document(&entry["schedule"])?;
        let (actor, command) = self.document(&entry["terminal"])?;
        let home = out.parent().context("Missing original case directory")?;
        let process = Command::read(&command, TerminalState::Passed)?;
        trials.previous = Some(MeasurementEnd::read(&command, trials.previous)?);
        let harness = self.file(&recipe["harness"])?;
        ensure!(
            schedule == home.join("schedule.json")
                && actor == home.join("terminal.json")
                && process.cwd == self.root
                && process.target == self.root.join("target")
                && matches!(process.argv.as_slice(),["node",tool,plan,directory] if Path::new(tool)==harness && Path::new(plan)==schedule && Path::new(directory)==out)
                && self.file(&command["log"])? == home.join("command.log")
                && self.file(&command["stderr"])? == home.join("command.stderr"),
            "Original preparation did not use the registered actor and streams"
        );
        let mut observation = recipe["observation"].clone();
        if candidate {
            observation["image_allocations"] = json!(true);
            observation["persistent_plan"] = json!(true);
        }
        let input = &planned["channels"][0];
        ensure!(
            Role::deserialize(&planned["role"])? == role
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
        let observed = Run::verify(&planned, &report, role)?;
        let database: Value = read_json(&out.join("sqlite-readback.json"))?;
        let retirement: Value = read_json(&out.join("process-retirement.json"))?;
        ensure!(
            observed.points.get() == 1000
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

    pub(super) fn preparation(&self, doc: &Value) -> AnyhowResult<Value> {
        let (_, schedule) = self.document(&doc["recipe"])?;
        let compiler = self.inputs.identity["toolchain"]
            .as_str()
            .context("No selected compiler")?;
        Recipe::verify(&schedule, compiler)?;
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
                    == json!({"warmup_seconds":window["warmup_seconds"],"measurement_seconds":window["measurement_seconds"]}),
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
        let mut products = BTreeSet::new();
        for role in [Role::Baseline, Role::Candidate] {
            let (_, data) = self.document(&doc["roles"][role.name()])?;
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
            self.products(&data, role, &mut products)?;
            manifests.insert(role, data);
        }
        ensure!(
            manifests[&Role::Candidate]["origin_source_sha256"]
                != manifests[&Role::Baseline]["origin_source_sha256"],
            "Preparation source and baseline coincide"
        );
        let mut data = Vec::new();
        let mut trials = Trials::default();
        for (i, pair) in doc["pairs"]
            .as_array()
            .context("Missing preparation pair")?
            .iter()
            .enumerate()
        {
            let order = Role::order(i + 1);
            ensure!(
                Pair::read(pair, i + 1)? == order && object(&pair["runs"])?.len() == 2,
                "Invalid recorded preparation run order"
            );
            let mut results = json!({});
            for role in order {
                results[role.name()] = self.preparation_side(
                    &pair["runs"][role.name()],
                    role,
                    &manifests[&role],
                    &schedule,
                    &mut trials,
                )?;
            }
            data.push(json!({"pair":i+1,"order":order,"results":results}));
        }
        ensure!(data.len() >= attempts::PAIRS, "Insufficient archived pairs");
        let mut result = pairs::compare(
            self.root,
            Metric::Preparation,
            &self.policy["comparison"],
            &data,
        )?
        .publish(Value::Array(data))?;
        result["scope"] = json!("collection_prepare");
        result["source_sha256"] = manifests[&Role::Candidate]["origin_source_sha256"].clone();
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::{object, verify_overlay, Recipe};
    use anyhow::{Context, Result as AnyhowResult};
    use serde_json::{json, Value};

    #[test]
    fn inverse_overlay_accounts_for_every_replaced_added_and_unchanged_path() -> AnyhowResult<()> {
        let before = json!({"a":"old","b":"unchanged","z":"last"});
        let after = json!({"z":"last","c":"added","a":"new","b":"unchanged"});
        let old = json!({"a":"old"});
        let new = json!({"a":"new","c":"added"});
        let check = |result: &Value, removed: &Value, added: &Value| {
            verify_overlay(
                object(&before)?,
                object(result)?,
                object(removed)?,
                object(added)?,
            )
        };
        check(&after, &old, &new)?;
        for changed in [
            json!({"a":"new","c":"added","z":"last"}),
            json!({"a":"new","b":"other","c":"added","z":"last"}),
            json!({"a":"new","b":"unchanged","c":"added","d":"extra","z":"last"}),
            json!({"a":"new","b":"unchanged","c":"substitution","z":"last"}),
        ] {
            assert!(check(&changed, &old, &new).is_err());
        }
        assert!(check(&after, &json!({"a":"other"}), &new).is_err());
        assert!(check(
            &after,
            &old,
            &json!({"a":"new","b":"unchanged","c":"added"})
        )
        .is_err());
        assert!(check(&after, &old, &json!({"c":"added"})).is_err());
        Ok(())
    }

    #[test]
    fn both_roles_need_explicit_empty_features_and_the_same_real_profiles() -> AnyhowResult<()> {
        let compiler = "rustc archived\nhost: aarch64-apple-darwin";
        let unit = json!({"features":[],"profile":{"opt_level":"s","debug_assertions":false,"test":false,"strip":"symbols"}});
        let pair = json!({"host":unit,"image":unit});
        let valid = json!({"machine":{"system":"Darwin","architecture":"arm64","release":"25"},
            "target":"aarch64-apple-darwin","toolchain":compiler,"observer":{"source.rs":"1".repeat(64)},
            "feature_selection":{"baseline":pair,"candidate":pair}});
        Recipe::verify(&valid, compiler)?;
        for side in ["baseline", "candidate"] {
            for product in ["host", "image"] {
                for field in ["features", "profile"] {
                    let mut absent = valid.clone();
                    absent["feature_selection"][side][product]
                        .as_object_mut()
                        .context("Missing product")?
                        .remove(field);
                    assert!(
                        Recipe::verify(&absent, compiler).is_err(),
                        "{side} {product} {field}"
                    );
                }
            }
        }
        let mut missing = valid.clone();
        for side in ["baseline", "candidate"] {
            missing["feature_selection"][side]
                .as_object_mut()
                .context("Missing side")?
                .remove("image");
        }
        assert!(Recipe::verify(&missing, compiler).is_err());
        for (path, replacement) in [
            (
                "/feature_selection/candidate/image/features",
                json!(["extra"]),
            ),
            (
                "/feature_selection/candidate/host/profile/strip",
                json!("none"),
            ),
            ("/feature_selection/baseline", Value::Null),
            ("/target", json!("x86_64-unknown-linux-gnu")),
            ("/toolchain", json!("other")),
            ("/machine/architecture", json!("x86_64")),
            ("/observer", json!({})),
        ] {
            let mut bad = valid.clone();
            *bad.pointer_mut(path).context("Missing recipe field")? = replacement;
            assert!(Recipe::verify(&bad, compiler).is_err(), "{path}");
        }
        Ok(())
    }
}
