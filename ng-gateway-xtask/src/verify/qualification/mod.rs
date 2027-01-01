//! One command inventory and terminal verdict for every degree of qualification.
use super::{
    benchmarks,
    bindings::{self, Gate},
    cases::CaseState,
    command::GateReceipt,
    compiled, coordinates, engineering,
    evidence::{valid_hash, Fingerprint, ObservedInput},
    execution::RunContext,
    gateway::coverage,
    profiles::SELECTIONS,
    quality_checks::{self, Check},
    receipts::SUMMARY_LIMIT,
    release::inputs::{Inputs, Origin},
    terminal::{ExitPolicy, ProcessFacts, TerminalState},
    ui_assertions,
};
use crate::{architecture::authored::native_macro_test::capture, workspace_root};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::{de::IgnoredAny, Deserialize, Serialize, Serializer};
use serde_json::{json, Value};
use std::{collections::BTreeMap, env, path::Path};

pub(super) mod architecture;
pub(super) mod status;
use status::{Disposition, Inventory};

/// Select full named obligation sets. A display-order change cannot silently drop a gate.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(variant_identifier, rename_all = "lowercase")]
pub(super) enum Scope {
    Architecture,
    Engineering,
    Foundation,
}

impl Serialize for Scope {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl Scope {
    /// Only the Foundation summary carries host windows. V4 removes the duplicate dirty projection.
    pub(super) const fn version(self) -> u64 {
        match self {
            Self::Architecture | Self::Engineering => 3,
            Self::Foundation => 4,
        }
    }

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
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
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
    // Both capture paths verify the complete registration as part of Inputs.
    let target = env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), Into::into);
    let path = target.join(suite).join("current-results.json");
    if recheck {
        ensure!(
            path.is_file() && !path.is_symlink(),
            "Current {suite} results are missing"
        );
        let run = RunContext::install()?;
        let current = Inputs::capture(&root, &run)?;
        let (result, original) = ObservedInput::json(&path, SUMMARY_LIMIT)?;
        verify(&root, &result, &current.identity, scope)?;
        original.recheck(&path)?;
        println!(
            "{suite} verified: {} commands, {}",
            scope.gates().len(),
            path.display()
        );
        return Ok(());
    }
    engineering::capture(&root, &target, scope, &path, false)?;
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

/// Sorting borrowed IDs preserves multiplicity without allocating duplicate owned sets.
fn exact<'a>(
    actual: &mut [&str],
    expected: impl Iterator<Item = &'a str> + Clone,
    scope: &str,
) -> AnyhowResult<()> {
    actual.sort_unstable();
    ensure!(
        actual.iter().copied().eq(expected.clone()),
        "Duplicate or mismatched {scope}: expected {:?}, observed {actual:?}",
        expected.collect::<Vec<_>>()
    );
    Ok(())
}

/// The same compact contract is independently decoded on the receiving side.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Claims<'a> {
    #[serde(borrow)]
    sources: Vec<&'a str>,
    #[serde(borrow)]
    rules: Vec<&'a str>,
    #[serde(borrow)]
    invariants: Vec<&'a str>,
}

impl Claims<'_> {
    fn verify(&mut self, gate: Gate) -> AnyhowResult<()> {
        exact(
            &mut self.sources,
            bindings::claims(gate).keys().copied(),
            "verified source items",
        )?;
        if gate == Gate::Audit {
            exact(
                &mut self.rules,
                bindings::RULES.iter().copied(),
                "verified rules",
            )?;
        } else {
            ensure!(
                self.rules.is_empty(),
                "Unexpected verified rules for {gate:?}"
            );
        }
        if gate == Gate::System {
            exact(
                &mut self.invariants,
                bindings::invariants().iter().map(String::as_str),
                "verified invariants",
            )?;
        } else {
            ensure!(
                self.invariants.is_empty(),
                "Unexpected verified invariants for {gate:?}"
            );
        }
        Ok(())
    }
}

pub(super) fn claims(selected: Gate, report: &Value) -> AnyhowResult<Claims<'_>> {
    let rules = match selected {
        Gate::Architecture | Gate::Audit => architecture::review(report, selected)?,
        _ => Vec::new(),
    };
    let verified = bindings::confirm(selected, report)?;
    Ok(Claims {
        sources: verified.sources,
        rules,
        invariants: verified.invariants.into_iter().collect(),
    })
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
    #[serde(borrow)]
    verifier_sha256: Fingerprint<'a>,
    toolchain: &'a str,
}

fn structure<'a>(result: &'a Value, current: &Value, scope: Scope) -> AnyhowResult<Inventory<'a>> {
    // Reject an incomplete invocation roster before decoding any success-only payload.
    let mut inventory = Inventory::read(result, scope)?;
    let selected = SourceIdentity::deserialize(current).context("Missing current identity")?;
    ensure!(
        inventory.release.source_sha256 == selected.source_sha256,
        "Current shared Release uses different source inputs"
    );
    // The caller supplies the authority. Include all additional fields from
    // the selected checkout so an unknown identity field cannot be dropped.
    ensure!(
        result["schema_version"] == scope.version()
            && !selected.toolchain.trim().is_empty()
            && current
                .as_object()
                .context("Missing current identity")?
                .iter()
                .all(|(key, value)| result.get(key) == Some(value)),
        "Current result summary is from different source or toolchain inputs"
    );
    let mut native = None;
    for (&gate, call) in &mut inventory.calls {
        if call.state == Disposition::Observed(TerminalState::Passed) {
            call.original = Some(
                gate.inspect(
                    call.row,
                    selected.source_sha256,
                    selected.verifier_sha256,
                    inventory
                        .release
                        .receipt_sha256
                        .context("Missing original Release receipt")?,
                )?,
            );
            let raw = &call.row["claims"];
            ensure!(raw.is_object(), "Missing verified claims for {gate:?}");
            let mut claims = Claims::deserialize(raw)?;
            claims.verify(gate)?;
            if gate.owner() == Gate::Architecture {
                let sites =
                    architecture::verify_reviews(gate, &call.row["rule_reviews"], &claims.rules)?;
                ensure!(
                    native.replace(sites).is_none_or(|prior| prior == sites),
                    "Architecture and audit selected different native observations"
                );
            } else {
                ensure!(
                    call.row.get("rule_reviews").is_none(),
                    "Unexpected rule reviews for {gate:?}"
                );
            }
        }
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

fn limits(root: &Path, inventory: &Inventory<'_>) -> AnyhowResult<()> {
    let performance = inventory
        .calls
        .get(&Gate::Performance)
        .context("No scoped performance run")?
        .row;
    let dirty = &performance["host_measurements"]["dirty"];
    ensure!(
        performance.get("dirty").is_none()
            && dirty.get("scales").is_none()
            && dirty["observations"].is_array()
            && dirty["source_sha256"] == performance["source_sha256"],
        "The performance result lacks actual fixed-change outcomes or has duplicate views"
    );
    coverage::foundation_limits(root, dirty)
}

/// All public readback paths validate both source identity and full business coverage.
pub(super) fn verify(
    root: &Path,
    result: &Value,
    current: &Value,
    scope: Scope,
) -> AnyhowResult<()> {
    ensure!(
        result.get("worktree_only").is_none()
            && result["release"].get("worktree_only").is_none()
            && result.get("qualification").is_none(),
        "Local engineering cannot qualify a release"
    );
    let inventory = structure(result, current, scope)?;
    finish(root, result, scope, inventory, &Origin::Registered)
}

/// Use the same evidence inventory and gate readers. The caller, never a
/// field supplied in the report, chooses the local authority.
pub(super) fn verify_worktree(root: &Path, result: &Value, inputs: &Inputs) -> AnyhowResult<()> {
    let Origin::Worktree { removed } = &inputs.origin else {
        anyhow::bail!("Missing local source authority")
    };
    let sdk = &result["release"]["worktree_only"];
    ensure!(
        result["qualification"] == false
            && result["worktree_only"] == json!({"deleted":removed})
            && sdk["qualification"] == false
            && sdk["deleted"] == json!(removed)
            && sdk["packaging"]["command"].as_array().is_some_and(|cmd| cmd
                .iter()
                .filter(|s| *s == "--allow-dirty")
                .count()
                == 1)
            && ProcessFacts::projection(&sdk["packaging"]["facts"])?
                .verdict(ExitPolicy::Command)?
                == TerminalState::Passed,
        "Unbound local source or SDK selection"
    );
    let inventory = structure(result, &inputs.identity, Scope::Engineering)?;
    finish(root, result, Scope::Engineering, inventory, &inputs.origin)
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

fn finish(
    root: &Path,
    result: &Value,
    scope: Scope,
    inventory: Inventory<'_>,
    origin: &Origin,
) -> AnyhowResult<()> {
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
        .iter()
        .filter(|(_, call)| call.state != Disposition::Observed(TerminalState::Passed))
        .map(|(gate, call)| {
            format!(
                "{} ({:?}, exit {:?})",
                gate.command(),
                call.state,
                call.exit_code
            )
        })
        .collect::<Vec<_>>();
    ensure!(
        remaining.is_empty(),
        "Current commands are incomplete: {}",
        remaining.join(", ")
    );
    if scope == Scope::Foundation {
        limits(root, &inventory)?;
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
    coordinates::verify(root, result, &inventory)?;
    GateReceipt::verify(result, &inventory)?;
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
    let measured = &semantic["measurement_layout"];
    ensure!(
        TerminalState::deserialize(&measured["state"])? == TerminalState::Passed
            && measured["exit_code"] == 0
            && measured["rustflags"] == "--cfg ng_measurement"
            && measured["files"] == 1
            && measured["macro_sites"]
                .as_u64()
                .is_some_and(|count| count > 0)
            && valid_hash(&measured["inference_sha256"])
            && valid_hash(&measured["receipt_sha256"])
            && measured["inference_sha256"] != semantic["inference_sha256"]
            && measured["inference_sha256"] != layout["inference_sha256"],
        "Missing or substituted native measurement compiler evidence"
    );
    for gate in [Gate::Architecture, Gate::Audit] {
        let row = &inventory
            .calls
            .get(&gate)
            .context("Missing layout gate")?
            .row;
        ensure!(
            ["inference_sha256", "receipt_sha256", "macro_sites"]
                .iter()
                .all(|&key| { row["measurement_layout"][key] == measured[key] }),
            "The {gate:?} gate used a different measurement expansion"
        );
    }
    let selected = bindings::selection(root)?;
    let proof = &inventory
        .calls
        .get(&Gate::Architecture)
        .context("Missing architecture gate")?
        .row["source_bindings"];
    let audit = &inventory
        .calls
        .get(&Gate::Audit)
        .context("Missing function audit")?
        .row["source_bindings"];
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
            (ui["clean"] == true
                || (scope == Scope::Engineering
                    && ui["clean"] == false
                    && matches!(origin, Origin::Worktree { .. })))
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
