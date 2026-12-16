//! Recover cold Rust test launches from their Cargo streams before retiring the programs.
use super::{station, Task, SEMANTIC};
use crate::{
    architecture::workspace::Workspace,
    build_artifacts::is_sha256,
    verify::{
        abi::digest,
        benchmarks::BENCH,
        cargo,
        evidence::Transcript,
        execution::RunContext,
        libtest::{self, Binary},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

/// Names are scoped to one selected executable. Additional cases come from its
/// independent discovery run, not a frozen count or a suffix search.
fn required(task: Task) -> AnyhowResult<(&'static str, &'static [&'static str])> {
    let selection: (&str, &[&str]) = match task {
        Task::Regressions => ("ng-gateway-xtask/src/main.rs", &[
            "verify::ci::engineering::recomputed_wrapper_cannot_certify_a_different_engineering_inventory",
            "verify::ci::delivery_inventory::rewriting_a_receipt_and_its_outer_digest_does_not_hide_an_unowned_delivery",
            "verify::ci::upstream::tests::every_required_upstream_and_original_terminal_has_a_distinct_owner",
        ]),
        Task::LabelTests => ("deploy/linux/scripts/factory/device-label/src/main.rs", &[
            "station::tests::before_commit_no_name_is_visible_and_a_replaced_input_cannot_revalidate",
            "label::tests::private_binding_and_redacted_manifest_keep_their_original_roles",
            "label::tests::duplicate_missing_or_foreign_identity_never_yields_a_label",
        ]),
        Task::Semantic => ("ng-gateway-xtask/semantic/src/main.rs", &[
            "source_contexts::canonical_source_aliases_and_unscoped_subprojects_fail_before_cargo",
            "source_contexts::distinct_cfg_and_module_owners_survive_but_identical_views_do_not",
        ]),
        Task::BenchModbus | Task::BenchOpcua => ("ng-gateway-bench/src/bin/gateway_workload.rs", &[
            "tests::generated_worksheets_match_registered_original_members",
            "tests::no_input_can_supply_a_role_an_endpoint_or_an_unregistered_size",
            "tests::generation_cannot_replace_or_traverse_an_existing_path",
        ]),
        _ => anyhow::bail!("No libtest selection for {task:?}"),
    };
    Ok(selection)
}

struct Unit {
    id: String,
    manifest: PathBuf,
    name: String,
    kind: Vec<String>,
    features: Vec<&'static str>,
}

fn declarations(root: &Path, task: Task) -> AnyhowResult<BTreeMap<String, Unit>> {
    let base = if task == Task::Semantic {
        root.join(SEMANTIC)
            .parent()
            .context("No analyzer root")?
            .to_owned()
    } else {
        root.to_owned()
    };
    let workspace = Workspace::load(&base)?;
    let mut units = BTreeMap::new();
    let packages: &[&str] = match task {
        Task::Regressions => &["ng-gateway-xtask", "ng-gateway-verification-peer"],
        Task::Semantic => &["ng-gateway-semantic"],
        Task::LabelTests => &[station::PROGRAM],
        Task::BenchModbus | Task::BenchOpcua => &[BENCH],
        _ => anyhow::bail!("No Rust executable registration for {task:?}"),
    };
    for &package in packages {
        let member = workspace
            .first_party()
            .find(|m| m.name == package)
            .context("Missing cold Cargo package")?;
        let prior = units.len();
        for target in &member.targets {
            if !target.test {
                continue;
            }
            if package == BENCH && target.name != "gateway_workload" {
                continue;
            }
            if task == Task::LabelTests && target.name != station::PROGRAM {
                continue;
            }
            let path = target
                .src_path
                .strip_prefix(root)?
                .to_str()
                .context("Invalid test source")?
                .to_string();
            let unit = Unit {
                id: member.id.clone(),
                manifest: member.manifest_path.clone(),
                name: target.name.clone(),
                kind: target.kind.clone(),
                features: match task {
                    Task::BenchModbus => vec!["modbus"],
                    Task::BenchOpcua => vec!["opcua"],
                    _ => Vec::new(),
                },
            };
            ensure!(
                units.insert(path, unit).is_none(),
                "Repeated test declaration"
            );
        }
        ensure!(
            units.len() > prior,
            "No registered test target for {package}"
        );
    }
    Ok(units)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Executable {
    sha256: String,
    features: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Runs {
    artifacts: BTreeMap<String, Executable>,
    prefix: u64,
    output_bytes: u64,
    compiler_sha256: String,
    totals: Value,
    suites: Value,
}

impl Runs {
    pub(super) fn capture(
        root: &Path,
        task: Task,
        dir: &Path,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        let stdout = dir.join("cargo-test.stdout");
        let events = dir.join("compiler.stdout");
        let (prefix, complete) = cargo::build_prefix(&stdout, &events)?;
        ensure!(complete, "Compiler failed before {task:?} tests");
        // The compact record cannot recreate the discarded compiler transcript.
        // Authenticate the original prefix independently before retiring either stream.
        let compiler_sha256 = digest(&events)?;
        let mut raw = Transcript::default();
        ensure!(
            prefix > 0
                && events.metadata()?.len() == prefix
                && io::copy(&mut File::open(&stdout)?.take(prefix), &mut raw)? == prefix
                && raw.finish() == compiler_sha256,
            "Different original {task:?} Cargo prefix"
        );
        let mut expected = declarations(root, task)?;
        let mut selected = BTreeMap::new();
        let mut artifacts = BTreeMap::new();
        for event in cargo::events(&events)? {
            if event["reason"] != "compiler-artifact"
                || event["profile"]["test"] != true
                || event["executable"].is_null()
            {
                continue;
            }
            let target = &event["target"];
            let source = Path::new(target["src_path"].as_str().context("No test source")?)
                .strip_prefix(root)?
                .to_str()
                .context("Invalid test source")?;
            let owner = expected
                .remove(source)
                .with_context(|| format!("Unselected or repeated {task:?} executable {source}"))?;
            let program = Path::new(event["executable"].as_str().context("No test executable")?);
            ensure!(
                event["package_id"] == owner.id
                    && event["manifest_path"] == json!(owner.manifest)
                    && target["name"] == owner.name
                    && target["kind"] == json!(owner.kind)
                    && event["features"] == json!(owner.features)
                    && event["profile"]["debug_assertions"] == true
                    && program.parent() == Some(root.join("target/debug/deps").as_path())
                    && program.canonicalize()? == program
                    && event["filenames"] == json!([program]),
                "Unbound cold test target or features for {source}"
            );
            let sha256 = digest(program)?;
            artifacts.insert(
                source.to_owned(),
                Executable {
                    sha256: sha256.clone(),
                    features: Vec::deserialize(&event["features"])?,
                },
            );
            ensure!(
                selected
                    .insert(
                        program.to_owned(),
                        Binary {
                            unit: source.to_owned(),
                            sha256,
                            proc_macro: owner.kind == ["proc-macro"],
                        }
                    )
                    .is_none(),
                "Reused executable"
            );
        }
        ensure!(
            expected.is_empty(),
            "Missing {task:?} test executable(s): {:?}",
            expected.keys()
        );
        let (totals, suites) = libtest::capture(root, dir, run, &selected, prefix)?;
        ensure!(
            digest(&events)? == compiler_sha256,
            "Replaced {task:?} Cargo transcript"
        );
        Ok(Self {
            artifacts,
            prefix,
            output_bytes: stdout.metadata()?.len(),
            compiler_sha256,
            totals,
            suites: Value::Array(suites),
        })
    }

    pub(super) fn review(&self, root: &Path, task: Task) -> AnyhowResult<Vec<String>> {
        let declarations = declarations(root, task)?;
        ensure!(
            self.artifacts.len() == declarations.len()
                && self.artifacts.iter().all(|(source, binary)| {
                    is_sha256(&binary.sha256)
                        && declarations
                            .get(source)
                            .is_some_and(|unit| unit.features == binary.features)
                }),
            "Missing or substituted {task:?} executable or feature selection"
        );
        ensure!(
            is_sha256(&self.compiler_sha256) && self.totals["ignored"] == 0,
            "Missing or ignored {task:?} targets"
        );
        libtest::verify(
            &self.totals,
            &self.suites,
            self.prefix,
            self.output_bytes,
            self.artifacts
                .iter()
                .map(|(source, binary)| (source.clone(), binary.sha256.clone()))
                .collect(),
            BTreeSet::new(),
        )?;
        let (selected, names) = required(task)?;
        let mut results = BTreeMap::new();
        for suite in self.suites.as_array().context("Missing libtest bodies")? {
            let owner = &suite["owner"];
            let source = owner["unit"].as_str().context("Unknown executable")?;
            let events = suite["events"]
                .as_object()
                .context("Missing observations")?;
            if source == selected {
                for &name in names {
                    let key = hex::encode(Sha256::digest(name));
                    ensure!(
                        events.get(&key).is_some_and(|s| s == "passed"),
                        "Missing {task:?} case {name}"
                    );
                }
            }
            let identifier = owner["inventory_sha256"]
                .as_str()
                .context("No discovered test inventory")?;
            let binary = self.artifacts.get(source).context("Undeclared cold test")?;
            ensure!(
                results
                    .insert(source, (identifier, &binary.features))
                    .is_none(),
                "Repeated executable selection"
            );
        }
        ensure!(
            results.contains_key(selected),
            "Unobserved required {task:?} target"
        );
        Ok(results
            .into_iter()
            .map(|(source, (signature, features))| format!("{source} {features:?} {signature}"))
            .collect())
    }
}
