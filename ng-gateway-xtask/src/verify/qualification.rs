//! One command inventory and terminal verdict for every degree of qualification.
use super::{
    benchmarks,
    bindings::{self, COMMANDS},
    evidence::{read_json, valid_hash},
    profiles::SELECTIONS,
};
use crate::{run_verifier, workspace_root};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{collections::BTreeSet, env, fs, path::Path};

pub(super) fn commands(suite: &str) -> AnyhowResult<&'static [(&'static str, &'static str)]> {
    Ok(match suite {
        "foundation" => &COMMANDS,
        "engineering" => &COMMANDS[..6],
        "architecture" => &COMMANDS[..3],
        _ => anyhow::bail!("Unknown scope {suite}"),
    })
}

pub(super) fn run(suite: &str, recheck: bool) -> AnyhowResult<()> {
    let root = workspace_root()?.canonicalize()?;
    bindings::verify(&root)?;
    let target = env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), Into::into);
    fs::create_dir_all(&target)?;
    let scratch = tempfile::tempdir_in(&target)?;
    let current = scratch.path().join("current.json");
    let path = target.join(suite).join("current-results.json");
    let mut args = vec![suite, current.to_str().context("Invalid run path")?];
    if !recheck {
        args.extend(commands(suite)?.iter().map(|(gate, _)| *gate));
    }
    run_verifier("current_results.py", &args)?;
    ensure!(
        path.is_file() && !path.is_symlink(),
        "Current {suite} results are missing"
    );
    let result: Value = read_json(&path)?;
    let identity = read_json(&current)?;
    structure(&result, &identity, suite)?;
    finish(&root, &result, suite)?;
    println!(
        "{suite} verified: {} commands, {}",
        commands(suite)?.len(),
        path.display()
    );
    Ok(())
}

fn rows<'a>(input: &'a Value, name: &str) -> AnyhowResult<&'a [Value]> {
    input[name]
        .as_array()
        .map(Vec::as_slice)
        .with_context(|| format!("Missing {name}"))
}

fn exact(
    actual: &Value,
    expected: impl IntoIterator<Item = impl AsRef<str>>,
    scope: &str,
) -> AnyhowResult<()> {
    let expected: BTreeSet<_> = expected
        .into_iter()
        .map(|s| s.as_ref().to_owned())
        .collect();
    let values = actual
        .as_array()
        .with_context(|| format!("Missing {scope}"))?;
    let observed: BTreeSet<_> = values
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    ensure!(
        values.len() == observed.len() && expected == observed,
        "Duplicate or mismatched {scope}: {:?}",
        expected.symmetric_difference(&observed).collect::<Vec<_>>()
    );
    Ok(())
}

fn positive(value: &Value) -> bool {
    value.as_u64().is_some_and(|n| n != 0)
}

pub(super) fn architecture(report: &Value, strict: bool) -> AnyhowResult<()> {
    let scope = if strict {
        "function_review_audit"
    } else {
        "first_party_architecture"
    };
    ensure!(
        report["suite"] == "foundation"
            && report["scope"] == scope
            && report["coverage"] == "complete",
        "Incomplete command report: {scope}"
    );
    ensure!(
        valid_hash(&report["authored_source_sha256"])
            && [
                "source_failures",
                "missing_semantic_scopes",
                "missing_full_coverage_proofs",
                "unqualified_rule_ids"
            ]
            .iter()
            .all(|&k| report[k] == json!([]))
            && report["rule_qualification_failures"] == json!({}),
        "Architecture report has failed or missing checks: {scope}"
    );
    let rules = bindings::rules();
    exact(
        &report["qualified_rule_ids"],
        &rules,
        "qualified rule fixtures",
    )?;
    let layout = &report["module_layout"];
    ensure!(
        layout["coverage"] == "complete"
            && ["findings", "deferred", "unreached_sources"]
                .iter()
                .all(|&k| layout[k] == json!([]))
            && [
                "target_roots",
                "source_files",
                "named_contexts",
                "declarations_resolved"
            ]
            .iter()
            .all(|&k| positive(&layout[k])),
        "Incomplete or noncompliant module layout report"
    );
    let protocols = &report["protocol_boundaries"];
    ensure!(
        protocols["status"] == "checked" && protocols["overview"].is_object(),
        "Missing or failed protocol boundary check"
    );
    for (name, minimum) in [("public_paths", 1), ("test_layout", 0)] {
        let check = &report[name];
        ensure!(
            check["status"] == "checked" && check["count"].as_u64().is_some_and(|n| n >= minimum),
            "Missing or failed {name} check"
        );
    }
    if strict {
        ensure!(
            report["require_reviewed"] == true
                && report["authored_reviews"] == json!([])
                && report["findings"] == json!([]),
            "Strict audit has pending or expired reviews"
        );
    } else {
        let checked = rows(report, "rules_inspected")?;
        let actual: BTreeSet<_> = checked.iter().filter_map(Value::as_str).collect();
        ensure!(
            actual.len() == checked.len()
                && actual.iter().all(|k| rules.contains(*k))
                && rules
                    .iter()
                    .filter(
                        |key| !key.starts_with("CT") || matches!(key.as_str(), "CT004" | "CT005")
                    )
                    .all(|key| actual.contains(key.as_str()))
                && positive(&report["files_scanned"])
                && report["required_coverage"] == json!([])
                && report["vendor_sources_pending"] == 0
                && rows(report, "findings")?
                    .iter()
                    .all(|r| r["severity"] == "review"),
            "Architecture report omits rules or contains unresolved failures"
        );
    }
    let families = report["family_reports"]
        .as_object()
        .context("Missing family reports")?;
    ensure!(
        families.len() == 4
            && ["AR", "CT", "FD", "RS"]
                .iter()
                .all(|&f| families.contains_key(f)),
        "Incomplete {scope} family reports"
    );
    for (family, item) in families {
        ensure!(
            item["coverage"] == "complete"
                && ["authored_rows", "other_producer_rows"]
                    .iter()
                    .all(|&p| item[p]["hard"] == 0 && (!strict || item[p]["review"] == 0)),
            "{scope} lacks a complete {family} report"
        );
        if strict {
            exact(
                &item["rules_inspected"],
                rules.iter().filter(|rule| rule.starts_with(family)),
                &format!("strict audit {family} rules"),
            )?;
        }
    }
    Ok(())
}

pub(super) fn claims(command: &str, report: &Value) -> AnyhowResult<Value> {
    let (name, _) = COMMANDS
        .iter()
        .find(|(_, cmd)| *cmd == command)
        .context("Unknown command")?;
    let gate = if *name == "audit" {
        "architecture"
    } else {
        *name
    };
    let expected = bindings::claims(gate);
    if gate != "architecture" {
        let sources = rows(report, "source_items")?;
        exact(
            &json!(sources.iter().map(|r| &r["id"]).collect::<Vec<_>>()),
            expected.keys(),
            "source items",
        )?;
        for row in sources {
            let id = row["id"].as_str().context("Missing source ID")?;
            let cases = rows(row, "scenarios")?;
            let required = expected.get(id).context("Unknown source ID")?;
            ensure!(
                cases.len() == required.len()
                    && cases
                        .iter()
                        .zip(*required)
                        .all(|(run, &scenario)| run["scenario"] == scenario
                            && run["state"] == "PASSED"
                            && valid_hash(&run["artifact_sha256"])),
                "{gate} source {id} lacks its current cases"
            );
        }
    }
    let mut rules = Vec::new();
    if *name == "audit" {
        for family in report["family_reports"]
            .as_object()
            .context("No audited families")?
            .values()
        {
            rules.extend(
                rows(family, "rules_inspected")?
                    .iter()
                    .map(|r| r.as_str().context("Invalid rule"))
                    .collect::<AnyhowResult<Vec<_>>>()?,
            );
        }
        rules.sort_unstable();
    }
    let mut invariants = BTreeSet::new();
    if gate == "system" {
        for case in rows(report, "cases")? {
            if let Some(invariant) = case.get("invariant") {
                ensure!(case["state"] == "PASSED", "Unverified invariant");
                invariants.insert(invariant.as_str().context("Missing invariant")?);
            }
        }
    }
    Ok(json!({"sources":expected.keys().collect::<Vec<_>>(),"rules":rules,"invariants":invariants}))
}

fn inventory(result: &Value, suite: &str) -> AnyhowResult<()> {
    ensure!(
        result["suite"] == suite,
        "Scoped results cannot certify {suite}"
    );
    let expected = commands(suite)?;
    let observed = rows(result, "commands")?;
    exact(
        &json!(observed
            .iter()
            .map(|row| &row["command"])
            .collect::<Vec<_>>()),
        expected.iter().map(|(_, cmd)| *cmd),
        "current command result set / complete command inventory",
    )?;
    ensure!(
        result.get("input_changes").is_none_or(|v| *v == json!([]))
            && result.get("frozen_nonperformance").is_none(),
        "Mixed source or inputs changed during the recorded run"
    );
    Ok(())
}

pub(super) fn structure(result: &Value, current: &Value, suite: &str) -> AnyhowResult<()> {
    inventory(result, suite)?;
    ensure!(
        result["schema_version"] == 1
            && valid_hash(&current["source_sha256"])
            && valid_hash(&current["source_bindings_sha256"])
            && current["toolchain"] != Value::Null
            && current
                .as_object()
                .context("Missing current identity")?
                .iter()
                .all(|(k, v)| result.get(k) == Some(v)),
        "Current result summary is from different source or toolchain inputs"
    );
    let release = &result["release"];
    ensure!(
        release["source_sha256"] == current["source_sha256"],
        "Current shared Release uses different source inputs"
    );
    let commands = rows(result, "commands")?;
    if release["state"] == "UNVERIFIED" {
        ensure!(
            release["cargo_events_sha256"].is_null()
                && release["detail"].as_str().is_some_and(|s| !s.is_empty())
                && commands
                    .iter()
                    .all(|r| r["state"] == "NOT_RUN" && r["coverage"] == "incomplete"),
            "Unverified workspace Release cannot support verified command results"
        );
        return Ok(());
    }
    ensure!(
        release["exit_code"].is_i64() && valid_hash(&release["cargo_events_sha256"]),
        "Missing shared Release outcome"
    );
    for row in commands {
        let command = &row["command"];
        if row["coverage"] == "incomplete" {
            continue;
        }
        ensure!(
            row["coverage"] == "complete"
                && row["state"] == "PASSED"
                && row["exit_code"] == 0
                && valid_hash(&row["report_sha256"]),
            "Complete coverage lacks a verified successful result: {command}"
        );
        let &(name, _) = COMMANDS
            .iter()
            .find(|(_, cmd)| command == *cmd)
            .context("Unknown command")?;
        let gate = if name == "audit" {
            "architecture"
        } else {
            name
        };
        ensure!(
            gate == "architecture" || row["worker_exit"] == 0,
            "Missing successful {gate} worker"
        );
        let claims = &row["claims"];
        exact(
            &claims["sources"],
            bindings::claims(gate).keys(),
            "verified source items",
        )?;
        exact(
            &claims["rules"],
            bindings::rules().iter().filter(|_| name == "audit"),
            "verified rules",
        )?;
        exact(
            &claims["invariants"],
            bindings::invariants().iter().filter(|_| gate == "system"),
            "verified invariants",
        )?;
    }
    Ok(())
}

pub(super) fn quality(result: &Value) -> AnyhowResult<()> {
    let release = &result["release"];
    let totals = &release["tests"];
    ensure!(
        positive(&totals["suites"]) && positive(&totals["passed"]) && totals["failed"] == 0,
        "Current Release lacks its successful workspace test results"
    );
    let cargo = &result["cargo_profiles"];
    let profiles = &cargo["profiles"];
    ensure!(
        cargo["state"] == "PASSED"
            && profiles.as_object().is_some_and(|o| o.len() == 4)
            && SELECTIONS.iter().all(|&(key, _)| {
                let row = &profiles[key];
                positive(&row["roots"])
                    && positive(&row["units"])
                    && valid_hash(&row["events_sha256"])
            }),
        "Current Release lacks the four strict Clippy profile outcomes"
    );
    let checks = &result["quality_checks"];
    for name in [
        "fmt",
        "ui_artifact",
        "ui_lint",
        "ui_unit",
        "ui_typecheck",
        "ui_e2e_typecheck",
        "ui_declarations",
    ] {
        let test = &checks[name];
        ensure!(
            test["state"] == "PASSED"
                && test["exit_code"] == 0
                && valid_hash(&test["stdout_sha256"]),
            "Missing current successful {name} outcome"
        );
    }
    ensure!(
        valid_hash(&checks["ui_declarations"]["artifact_sha256"]),
        "Missing compiled UI declaration artifact"
    );
    ensure!(
        positive(&checks["ui_unit"]["suites"]) && positive(&checks["ui_unit"]["tests"]),
        "Missing current UI unit test results"
    );
    ensure!(
        valid_hash(&release["ui_tree"]) && release["ui_tree"] == checks["ui_artifact"]["tree"],
        "Current Release lacks its verified embedded UI tree"
    );
    Ok(())
}

fn limits(root: &Path, result: &Value) -> AnyhowResult<()> {
    let performance = rows(result, "commands")?
        .iter()
        .find(|r| r["command"] == COMMANDS[6].1)
        .context("No scoped performance run")?;
    let measured = performance["dirty"]["scales"]
        .as_array()
        .context("The performance result lacks actual fixed-change outcomes")?;
    let limited: Vec<_> = measured
        .iter()
        .filter(|r| r["baseline_status"] == "limited")
        .collect();
    let policy: Value =
        read_json(&root.join("ng-gateway-xtask/verification/performance/workloads.json"))?;
    let approved = rows(&policy["fixed_dirty_baseline_limits"], "coordinates")?;
    ensure!(
        limited.len() == 3 && approved.len() == 3,
        "Missing or repeated historical limitations"
    );
    for (points, changed, pairs) in [(10000, 1, 3), (100000, 1, 1), (100000, 100, 0)] {
        let limit = approved
            .iter()
            .find(|r| r["points"] == points && r["changed"] == changed)
            .context("Missing historical limitation")?;
        let row = limited
            .iter()
            .find(|r| r["points"] == points && r["changed"] == changed)
            .context("Missing limited coordinate")?;
        let mut subset = limit["original_pair_subset"].clone();
        ensure!(subset.is_object(), "Missing original subset");
        subset["valid_pairs"] = json!(pairs);
        ensure!(
            limit["original_valid_pairs"] == pairs
                && row["scope"] == "fixed_dirty"
                && row["complete"] == true
                && row["successful_candidate_rounds"]
                    .as_u64()
                    .is_some_and(|n| n >= 5)
                && row["candidate_medians"]
                    .as_object()
                    .is_some_and(|m| !m.is_empty())
                && row["original_valid_pairs"] == pairs
                && row["thermally_matched_pairs"] == pairs
                && row["original_failure"] == limit["original_failure"]
                && row["original_pair_subset"] == subset
                && row.get("throughput_ratio") == Some(&Value::Null)
                && row.get("confirmed_throughput_ratio") == Some(&Value::Null),
            "Incomplete approved fixed-change exception ({points}/{changed})"
        );
    }
    Ok(())
}

pub(super) fn finish(root: &Path, result: &Value, suite: &str) -> AnyhowResult<()> {
    inventory(result, suite)?;
    let release = &result["release"];
    ensure!(
        release["state"] != "UNVERIFIED" && release["exit_code"] == 0,
        "The current shared Release failed: {}",
        release["exit_code"]
    );
    let semantic = &result["semantic_scopes"];
    ensure!(
        semantic["state"] == "PASSED" && semantic["fixture_qualification_exit"] == 0,
        "Compiler evidence is incomplete: {}",
        semantic["detail"]
    );
    let remaining: Vec<_> = rows(result, "commands")?
        .iter()
        .filter(|r| r["coverage"] != "complete")
        .map(|r| format!("{} (exit {})", r["command"], r["exit_code"]))
        .collect();
    ensure!(
        remaining.is_empty(),
        "Current commands are incomplete: {}",
        remaining.join(", ")
    );
    if suite == "foundation" {
        limits(root, result)?;
    }
    if suite != "architecture" {
        benchmarks::verify(&result["benchmark_profiles"])?;
    }
    quality(result)?;
    let native = &result["native_tests"];
    let tests = &native["rule_qualification"];
    let macros = &native["test_macros"];
    let layout = &semantic["test_layout"];
    ensure!(
        native["passed"].as_u64().is_some_and(|n| n >= 112)
            && native["pending"] == json!([])
            && tests["passed"].as_u64().is_some_and(|n| n >= 7)
            && tests["pending"] == json!([])
            && macros["state"] == "PASSED"
            && valid_hash(&macros["evidence_sha256"]),
        "Missing native behavior qualification"
    );
    ensure!(
        semantic["exit_code"] == 0
            && valid_hash(&semantic["inference_sha256"])
            && valid_hash(&semantic["cargo_events_sha256"])
            && layout["state"] == "PASSED"
            && layout["exit_code"] == 0
            && valid_hash(&layout["inference_sha256"]),
        "Missing test layout or compiler evidence"
    );
    if suite != "architecture" {
        let ui = &result["ui_checkout"];
        let head = ui["head"].as_str().context("Missing recorded UI head")?;
        ensure!(
            ui["clean"] == true
                && ui["head"] == ui["gitlink"]
                && matches!(head.len(), 40 | 64)
                && head
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "Current UI checkout must match the clean recorded Gitlink"
        );
    }
    Ok(())
}
