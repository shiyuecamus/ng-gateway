//! One command inventory and terminal verdict for every degree of qualification.
use super::{
    benchmarks,
    bindings::{self, Gate},
    cases::CaseState,
    command::GateReceipt,
    compiled, coordinates, engineering,
    evidence::{read_json, valid_hash, Fingerprint},
    execution::RunContext,
    profiles::SELECTIONS,
    quality_checks::{self, Check},
    release::inputs::Inputs,
    terminal::TerminalState,
    ui_assertions,
};
use crate::{architecture::authored::native_macro_test::capture, workspace_root};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::{de::IgnoredAny, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ops::Range,
    path::Path,
};

mod status;
use status::{Disposition, Inventory};

/// Version three requires both compiled source responsibility records and the audit bindings.
pub(super) const VERSION: u64 = 3;

/// Select full named obligation sets. A display-order change cannot silently drop a gate.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(variant_identifier, rename_all = "lowercase")]
pub(super) enum Scope {
    Architecture,
    Engineering,
    Foundation,
}

impl Serialize for Scope {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl Scope {
    pub(super) fn gates(self) -> &'static [Gate] {
        match self {
            Self::Architecture => &[Gate::Architecture, Gate::Audit, Gate::Contracts],
            Self::Engineering => &[
                Gate::Architecture,
                Gate::Audit,
                Gate::Contracts,
                Gate::Config,
                Gate::Schema,
                Gate::System,
            ],
            Self::Foundation => &Gate::ALL,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Architecture => "architecture",
            Self::Engineering => "engineering",
            Self::Foundation => "foundation",
        }
    }
}

impl TryFrom<&str> for Scope {
    type Error = AnyhowError;
    fn try_from(value: &str) -> AnyhowResult<Self> {
        Ok(match value {
            "architecture" => Self::Architecture,
            "engineering" => Self::Engineering,
            "foundation" => Self::Foundation,
            _ => anyhow::bail!("Unknown scope {value}"),
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(variant_identifier, rename_all = "snake_case")]
pub(super) enum Coverage {
    Complete,
    Incomplete,
}

impl Serialize for Coverage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::Complete => "complete",
            Self::Incomplete => "incomplete",
        })
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/qualification_matrix.rs"]
mod matrix;

/// Run contracts first so the audit borrows the exact OPC UA compiler evidence.
/// A failed command must not remove later obligations or change display order.
pub(super) fn collect(
    scope: Scope,
    mut observe: impl FnMut(Gate) -> AnyhowResult<Value>,
) -> AnyhowResult<Value> {
    let inventory = scope.gates();
    let mut rows = vec![Value::Null; inventory.len()];
    for (idx, &gate) in inventory
        .iter()
        .enumerate()
        .filter(|(_, row)| **row == Gate::Contracts)
        .chain(
            inventory
                .iter()
                .enumerate()
                .filter(|(_, row)| **row != Gate::Contracts),
        )
    {
        let command = gate.command();
        rows[idx] = match observe(gate) {
            Ok(row) => {
                ensure!(row["command"] == command, "Unexpected result for {command}");
                row
            }
            Err(error) => {
                json!({"command":command,"state":"UNVERIFIED","coverage":"incomplete","exit_code":null,
                "detail":format!("{error:#}").chars().take(4096).collect::<String>()})
            }
        };
    }
    Ok(Value::Array(rows))
}

pub(super) fn unresolved(report: &Value) -> Value {
    let mut remaining = json!({});
    for key in [
        "remaining",
        "missing_full_coverage_proofs",
        "missing_semantic_scopes",
        "missing_source_scenarios",
        "invariants_outside_registry",
        "publication_remaining",
        "native_abi_remaining",
        "retired_paths_remaining",
        "unqualified_rule_ids",
        "rule_qualification_failures",
    ] {
        let value = &report[key];
        if value.as_array().is_some_and(|items| !items.is_empty())
            || value.as_object().is_some_and(|items| !items.is_empty())
            || value.as_str().is_some_and(|s| !s.is_empty())
        {
            remaining[key] = value.clone();
        }
    }
    let failures: Vec<_> = report["cases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| {
            !matches!(
                CaseState::deserialize(&item["state"]),
                Ok(CaseState::Passed)
            )
        })
        .map(|item| json!({"id":item["id"],"state":item["state"]}))
        .collect();
    if !failures.is_empty() {
        remaining["cases"] = Value::Array(failures);
    }
    for (mode, proof) in [
        ("default", &report["compiled_use_sites"]),
        ("test", &report["module_layout"]["compiled_test_use_sites"]),
    ] {
        if let Some(sites) = proof["findings"].as_array().filter(|rows| !rows.is_empty()) {
            let locations = sites
                .iter()
                .take(256)
                .map(|site| {
                    let mut item = json!({});
                    for key in [
                        "rule",
                        "rule_id",
                        "file",
                        "line",
                        "column",
                        "cargo_root",
                        "expected_name",
                    ] {
                        if let Some(value) = site.get(key) {
                            item[key] = value.clone();
                        }
                    }
                    item
                })
                .collect::<Vec<_>>();
            remaining["rust_use_sites"][mode] = json!({"count":sites.len(),"locations":locations});
        }
    }
    if let Some(families) = report["family_reports"].as_object() {
        let macros = &report["compiled_native_macros"];
        for (role, entries) in [
            ("production", &macros["pending"]),
            ("test", &macros["test"]["unresolved"]),
        ] {
            if let Some(items) = entries.as_array().filter(|list| !list.is_empty()) {
                remaining["native_macros"][role] = json!({"count":items.len(), "first":items[0]});
            }
        }
        for (family, group) in families {
            for severity in ["hard", "review"] {
                remaining["architecture_findings"][family][severity] = json!(group
                    ["authored_rows"][severity]
                    .as_u64()
                    .zip(group["other_producer_rows"][severity].as_u64())
                    .and_then(|(a, b)| a.checked_add(b)));
            }
        }
        let reviews = &report["native_reviews"];
        remaining["native_reviews"] = json!({"accepted":reviews["accepted"].as_array().map(Vec::len),
            "rejected":reviews["rejected"].as_array().map(Vec::len),"unreviewed_sites":reviews["unreviewed_sites"]});
    }
    remaining
}

pub(super) fn run(scope: Scope, recheck: bool) -> AnyhowResult<()> {
    let suite = scope.name();
    let root = workspace_root()?.canonicalize()?;
    bindings::verify(&root)?;
    let target = env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), Into::into);
    let path = target.join(suite).join("current-results.json");
    if recheck {
        ensure!(
            path.is_file() && !path.is_symlink(),
            "Current {suite} results are missing"
        );
        let run = RunContext::install()?;
        let current = Inputs::capture(&root, &run)?;
        let result: Value = read_json(&path)?;
        verify(&root, &result, &current.identity, scope)?;
        println!(
            "{suite} verified: {} commands, {}",
            scope.gates().len(),
            path.display()
        );
        return Ok(());
    }
    engineering::capture(&root, &target, scope, &path)?;
    println!(
        "{suite} verified: {} commands, {}",
        scope.gates().len(),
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

/// Keep the compiled obligations for both Cargo modes separate. Source
/// membership and the full expansions are checked while the originals live.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UseSites<'a> {
    #[serde(borrow)]
    receipt_sha256: Fingerprint<'a>,
    target_roots: usize,
    physical_modules: usize,
    inspected_paths: usize,
    findings: Vec<IgnoredAny>,
}

impl UseSites<'_> {
    fn complete(&self) -> bool {
        self.target_roots != 0
            && self.physical_modules != 0
            && self.inspected_paths != 0
            && self.findings.is_empty()
    }
}

#[derive(Deserialize)]
struct MacroBoundary<'a> {
    pending: Vec<IgnoredAny>,
    #[serde(borrow)]
    test: TestExpansions<'a>,
}

#[derive(Deserialize)]
struct TestExpansions<'a> {
    unresolved: Vec<IgnoredAny>,
    behavior_bound_items: usize,
    #[serde(borrow)]
    confirmed: Vec<TestExpansion<'a>>,
}

#[derive(Deserialize)]
struct TestExpansion<'a> {
    file: &'a str,
    item: Range<usize>,
    callee: Range<usize>,
    test_selector: &'a str,
    #[serde(borrow)]
    exact_behavior_terminal_sha256: Fingerprint<'a>,
}

impl MacroBoundary<'_> {
    fn complete(&self) -> bool {
        if !self.pending.is_empty()
            || !self.test.unresolved.is_empty()
            || self.test.confirmed.is_empty()
        {
            return false;
        }
        // Multiple assertions in one test share its terminal but not its call site.
        let mut calls = BTreeSet::new();
        let mut owners = BTreeMap::new();
        for fact in &self.test.confirmed {
            let item = (fact.file, fact.item.start, fact.item.end);
            let behavior = (fact.test_selector, fact.exact_behavior_terminal_sha256);
            if fact.file.is_empty()
                || fact.test_selector.is_empty()
                || fact.callee.is_empty()
                || fact.callee.start < fact.item.start
                || fact.callee.end > fact.item.end
                || !calls.insert((fact.file, fact.callee.start, fact.callee.end))
                || owners
                    .insert(item, behavior)
                    .is_some_and(|old| old != behavior)
            {
                return false;
            }
        }
        owners.len() == self.test.behavior_bound_items
    }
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
    let default_sites = UseSites::deserialize(&report["compiled_use_sites"])
        .context("Missing default use-site evidence")?;
    let test_sites = UseSites::deserialize(&layout["compiled_test_use_sites"])
        .context("Missing test use-site evidence")?;
    ensure!(
        default_sites.complete()
            && test_sites.complete()
            && default_sites.receipt_sha256 != test_sites.receipt_sha256,
        "Open or substituted use-site evidence"
    );
    let normal = &layout["source_bindings"];
    let tests = &layout["test_source_bindings"];
    ensure!(
        [normal, tests]
            .iter()
            .all(|proof| valid_hash(&proof["receipt_sha256"])
                && valid_hash(&proof["inference_sha256"])
                && proof["resolved"]
                    .as_object()
                    .is_some_and(|files| !files.is_empty()))
            && normal["receipt_sha256"] != tests["receipt_sha256"]
            && normal["inference_sha256"] != tests["inference_sha256"],
        "Missing or repeated compiled source context"
    );
    let macros = MacroBoundary::deserialize(&report["compiled_native_macros"])
        .context("Missing or invalid native macro evidence")?;
    ensure!(macros.complete(), "Unresolved native macro evidence");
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

pub(super) fn claims(selected: Gate, report: &Value) -> AnyhowResult<Value> {
    let sources = bindings::confirm(selected, report)?;
    let mut rules = Vec::new();
    if selected == Gate::Audit {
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
    if selected == Gate::System {
        for case in rows(report, "cases")? {
            if let Some(invariant) = case.get("invariant") {
                invariants.insert(invariant.as_str().context("Missing invariant")?);
            }
        }
    }
    Ok(json!({"sources":sources,"rules":rules,"invariants":invariants}))
}

#[derive(Deserialize)]
struct SourceIdentity<'a> {
    #[serde(borrow)]
    source_sha256: Fingerprint<'a>,
    #[serde(borrow, rename = "source_bindings_sha256")]
    _bindings: Fingerprint<'a>,
    #[serde(borrow, rename = "verification_inputs_sha256")]
    _methods: Fingerprint<'a>,
    #[serde(borrow, rename = "materialized_sha256")]
    _materialized: Fingerprint<'a>,
    #[serde(borrow, rename = "verifier_sha256")]
    _verifier: Fingerprint<'a>,
    toolchain: &'a str,
}

fn structure<'a>(result: &'a Value, current: &Value, scope: Scope) -> AnyhowResult<Inventory<'a>> {
    let inventory = Inventory::read(result, scope)?;
    let selected = SourceIdentity::deserialize(current).context("Missing current identity")?;
    // The caller supplies the authority. Include all additional fields from
    // the selected checkout so an unknown identity field cannot be dropped.
    ensure!(
        result["schema_version"] == VERSION
            && !selected.toolchain.trim().is_empty()
            && current
                .as_object()
                .context("Missing current identity")?
                .iter()
                .all(|(key, value)| result.get(key) == Some(value)),
        "Current result summary is from different source or toolchain inputs"
    );
    ensure!(
        inventory.release.source_sha256 == selected.source_sha256,
        "Current shared Release uses different source inputs"
    );
    for (&gate, (call, row)) in &inventory.calls {
        if call.coverage == Coverage::Incomplete {
            continue;
        }
        gate.inspect(row, current, &result["release"])?;
        let claims = &row["claims"];
        exact(
            &claims["sources"],
            bindings::claims(gate).keys(),
            "verified source items",
        )?;
        exact(
            &claims["rules"],
            bindings::rules().iter().filter(|_| gate == Gate::Audit),
            "verified rules",
        )?;
        exact(
            &claims["invariants"],
            bindings::invariants()
                .iter()
                .filter(|_| gate == Gate::System),
            "verified invariants",
        )?;
    }
    Ok(inventory)
}

#[derive(Deserialize)]
struct TestCounts {
    suites: u64,
    passed: u64,
    failed: u64,
}

#[derive(Deserialize)]
struct Profile<'a> {
    roots: u64,
    units: u64,
    #[serde(borrow, rename = "events_sha256")]
    _events: Fingerprint<'a>,
}

#[derive(Deserialize)]
struct Profiles<'a> {
    state: TerminalState,
    #[serde(borrow)]
    profiles: BTreeMap<&'a str, Profile<'a>>,
    error: Option<IgnoredAny>,
}

// Detailed assertion, manifest, and discovery fields are checked separately
// against the original UI source and command outputs.
#[derive(Deserialize)]
struct QualityCheck<'a> {
    state: TerminalState,
    exit_code: i32,
    #[serde(borrow, rename = "stdout_sha256")]
    _stdout: Fingerprint<'a>,
    #[serde(borrow, rename = "stderr_sha256")]
    _stderr: Fingerprint<'a>,
    #[serde(borrow, rename = "terminal_sha256")]
    _terminal: Fingerprint<'a>,
    #[serde(borrow)]
    command_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    artifact_sha256: Option<Fingerprint<'a>>,
    suites: Option<u64>,
    tests: Option<u64>,
    error: Option<IgnoredAny>,
}

fn quality(result: &Value) -> AnyhowResult<()> {
    let release = &result["release"];
    let tests =
        TestCounts::deserialize(&release["tests"]).context("Missing workspace test totals")?;
    ensure!(
        tests.suites > 0 && tests.passed > 0 && tests.failed == 0,
        "Current Release lacks its successful workspace test results"
    );
    let cargo = Profiles::deserialize(&result["cargo_profiles"])
        .context("Invalid strict Clippy observations")?;
    ensure!(
        cargo.state == TerminalState::Passed
            && cargo.error.is_none()
            && cargo.profiles.len() == SELECTIONS.len()
            && SELECTIONS.iter().all(|s| cargo
                .profiles
                .get(s.name())
                .is_some_and(|p| p.units > 0 && p.roots > 0)),
        "Current Release lacks the four strict Clippy profile outcomes"
    );
    let checks = result["quality_checks"]
        .as_object()
        .context("Missing engineering outcomes")?;
    ensure!(
        checks.len() == quality_checks::COMMANDS.len(),
        "Different engineering command inventory"
    );
    for (selected, argv) in quality_checks::COMMANDS {
        let name = selected.name();
        let row = checks
            .get(name)
            .with_context(|| format!("No {name} outcome"))?;
        let check =
            QualityCheck::deserialize(row).with_context(|| format!("Malformed {name} terminal"))?;
        ensure!(
            check.state == TerminalState::Passed
                && check.exit_code == 0
                && check.error.is_none()
                && <&str>::from(check.command_sha256) == quality_checks::signature(argv)?
                && row.get("detail").is_none(),
            "Missing or changed successful {name} outcome"
        );
        match selected {
            Check::Declarations => ensure!(
                check.artifact_sha256.is_some(),
                "Missing compiled UI declaration artifact"
            ),
            Check::Unit => ensure!(
                check.suites.is_some_and(|n| n > 0) && check.tests.is_some_and(|n| n > 0),
                "Missing current UI unit test results"
            ),
            Check::Artifact => quality_checks::verify_artifact(&release["ui_tree"], row)?,
            Check::Format
            | Check::Discovery
            | Check::Typecheck
            | Check::E2eTypecheck
            | Check::Lint => {}
        }
    }
    Ok(())
}

fn limits(root: &Path, result: &Value) -> AnyhowResult<()> {
    let performance = rows(result, "commands")?
        .iter()
        .find(|r| r["command"] == Gate::Performance.command())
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

/// All public readback paths validate both source identity and full business coverage.
pub(super) fn verify(
    root: &Path,
    result: &Value,
    current: &Value,
    scope: Scope,
) -> AnyhowResult<()> {
    let inventory = structure(result, current, scope)?;
    finish(root, result, scope, inventory)
}

#[derive(Deserialize)]
struct CompilationStatus<'a> {
    state: Disposition,
    // A failed inference can precede fixture execution. Only an observed zero
    // exit can establish that the fixture phase ran successfully.
    fixture_qualification_exit: Option<i32>,
    error: Option<IgnoredAny>,
    detail: Option<&'a str>,
}

fn finish(root: &Path, result: &Value, scope: Scope, inventory: Inventory<'_>) -> AnyhowResult<()> {
    let release = &result["release"];
    ensure!(
        inventory.release.state == Disposition::Observed(TerminalState::Passed)
            && inventory.release.exit_code == Some(0),
        "The current shared Release failed: {:?}",
        inventory.release.exit_code
    );
    let semantic = &result["semantic_scopes"];
    let observed =
        CompilationStatus::deserialize(semantic).context("Compiler evidence is incomplete")?;
    ensure!(
        observed.state == Disposition::Observed(TerminalState::Passed)
            && observed.fixture_qualification_exit == Some(0)
            && observed.error.is_none()
            && observed.detail.is_none(),
        "Compiler evidence is incomplete: {}",
        observed
            .detail
            .unwrap_or("unsuccessful compiler observation")
    );
    let remaining = inventory
        .calls
        .values()
        .filter(|(call, _)| {
            call.coverage != Coverage::Complete
                || call.state != Disposition::Observed(TerminalState::Passed)
                || call.exit_code != Some(0)
        })
        .map(|(call, _)| format!("{} (exit {:?})", call.command, call.exit_code))
        .collect::<Vec<_>>();
    ensure!(
        remaining.is_empty(),
        "Current commands are incomplete: {}",
        remaining.join(", ")
    );
    if scope == Scope::Foundation {
        limits(root, result)?;
    }
    if scope != Scope::Architecture {
        benchmarks::verify(
            &result["benchmark_profiles"],
            result["toolchain"]
                .as_str()
                .context("Missing bench compiler")?,
        )?;
    }
    quality(result)?;
    coordinates::verify(root, result)?;
    GateReceipt::verify(result, scope.gates())?;
    ui_assertions::verify(root, &result["quality_checks"])?;
    compiled::verify(root, result)?;
    capture::verify(
        root,
        &result["native_tests"]["test_macros"],
        &release["cargo_events_sha256"],
    )?;
    let layout = &semantic["test_layout"];
    ensure!(
        semantic["exit_code"] == 0
            && valid_hash(&semantic["inference_sha256"])
            && valid_hash(&semantic["cargo_events_sha256"])
            && TerminalState::deserialize(&layout["state"])? == TerminalState::Passed
            && layout["exit_code"] == 0
            && valid_hash(&layout["inference_sha256"]),
        "Missing test layout or compiler evidence"
    );
    let selected = bindings::selection(root)?;
    let proof = &inventory
        .calls
        .get(&Gate::Architecture)
        .context("Missing architecture gate")?
        .1["source_bindings"];
    let audit = &inventory
        .calls
        .get(&Gate::Audit)
        .context("Missing function audit")?
        .1["source_bindings"];
    ensure!(
        semantic["inference_sha256"] != layout["inference_sha256"]
            && audit["default"] != audit["tests"],
        "Repeated compiler run or source receipt"
    );
    for (mode, compiler) in [("default", semantic), ("tests", layout)] {
        let inference = Fingerprint::try_from(&compiler["inference_sha256"])?;
        selected.confirm(&proof[mode], inference.into())?;
        ensure!(
            audit[mode] == proof[mode]["receipt_sha256"],
            "The function audit used another {mode} source receipt"
        );
    }
    if scope != Scope::Architecture {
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
