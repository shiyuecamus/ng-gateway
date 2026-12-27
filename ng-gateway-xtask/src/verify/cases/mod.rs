//! Register behavior, select the Cargo test executable and require an exact libtest verdict.
use super::{
    abi::digest,
    bindings::{self, Gate, Observation, Observations},
    cargo::{self, Target},
    config,
    contracts::{self as contract_checks, Directional},
    coordinates,
    execution::{storage::Scratch, CommandSpec, RunContext},
    foundation as foundation_gate,
    peer::Peer,
    qualification::Coverage,
    receipts,
    release::{
        capture::{ReleaseSet, Selection},
        inputs::{Inputs, Origin},
    },
    system,
    terminal::{self, TerminalState},
};
use crate::workspace_root;
use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::ValueEnum;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
};
use syn::Item;

mod collection;
mod contracts;
mod delivery;
#[cfg(test)]
#[path = "../../../tests/unit/exact_case.rs"]
mod exact_case;
mod foundation;
mod lifecycle;
mod schema;

#[derive(Clone, Copy, ValueEnum, Debug, Deserialize, Eq, PartialEq)]
#[serde(variant_identifier, rename_all = "lowercase")]
pub(crate) enum Suite {
    Contracts,
    Schema,
    Foundation,
    Lifecycle,
    Collection,
    Delivery,
}

#[derive(Serialize)]
pub(crate) struct Case {
    pub(super) package: &'static str,
    pub(super) target: &'static str,
    pub(super) source: &'static str,
    pub(super) id: String,
    #[serde(skip)]
    pub(super) directional: Option<Directional>,
    pub(super) name: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) invariant: Option<&'static str>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub(super) groups: &'static [&'static str],
}

impl Case {
    fn new(
        (package, target, source): (&'static str, &'static str, &'static str),
        id: &'static str,
        name: &'static str,
        invariant: Option<&'static str>,
        groups: &'static [&'static str],
    ) -> Self {
        let id = if id.is_empty() {
            let leaf = name.rsplit_once("::").map_or(name, |(_, s)| s);
            format!("{package}-{}", leaf.replace('_', "-"))
        } else {
            id.to_owned()
        };
        Self {
            package,
            target,
            source,
            id,
            directional: None,
            name,
            invariant,
            groups,
        }
    }
}

/// The process may exit successfully without one exact passing libtest assertion.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Deserialize)]
#[serde(variant_identifier, rename_all = "SCREAMING_SNAKE_CASE")]
pub(super) enum CaseState {
    Passed,
    Failed,
    RunnerError,
    Interrupted,
    Timeout,
    NoPass,
    Missing,
}

impl Serialize for CaseState {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::Passed => "PASSED",
            Self::Failed => "FAILED",
            Self::RunnerError => "RUNNER_ERROR",
            Self::Interrupted => "INTERRUPTED",
            Self::Timeout => "TIMEOUT",
            Self::NoPass => "NO_PASS",
            Self::Missing => "MISSING",
        })
    }
}

impl From<TerminalState> for CaseState {
    fn from(value: TerminalState) -> Self {
        match value {
            TerminalState::Passed => Self::Passed,
            TerminalState::Failed => Self::Failed,
            TerminalState::RunnerError => Self::RunnerError,
            TerminalState::Interrupted => Self::Interrupted,
            TerminalState::EnvironmentStop => Self::Timeout,
        }
    }
}

#[derive(Serialize)]
struct Outcome {
    #[serde(flatten)]
    case: Case,
    artifact: PathBuf,
    artifact_sha256: String,
    state: CaseState,
}

/// Effective source of each registered foundation behavior after module moves.
pub(crate) fn foundation_sources() -> AnyhowResult<BTreeMap<String, PathBuf>> {
    Ok(checked(Suite::Foundation)?
        .into_iter()
        .map(|case| (case.id, PathBuf::from(case.source)))
        .collect())
}

fn collect_tests(items: &[Item], tests: &mut BTreeMap<String, usize>) {
    for item in items {
        match item {
            Item::Mod(module) => {
                if let Some((_, items)) = &module.content {
                    collect_tests(items, tests);
                }
            }
            Item::Fn(function)
                if function.attrs.iter().any(|attribute| {
                    attribute
                        .path()
                        .segments
                        .last()
                        .is_some_and(|segment| segment.ident == "test")
                }) =>
            {
                *tests.entry(function.sig.ident.to_string()).or_default() += 1;
            }
            _ => {}
        }
    }
}

fn test_declarations(source: &str) -> AnyhowResult<BTreeMap<String, usize>> {
    let mut tests = BTreeMap::new();
    collect_tests(&syn::parse_file(source)?.items, &mut tests);
    Ok(tests)
}

/// Historical contract inventory from 3776c3fe, keyed by stable ID. Preserve both the
/// libtest coordinate and rule memberships when reversing the reviewed migration.
const HISTORICAL_CONTRACTS: usize = 107;
pub(super) const RETIRED_CONTRACTS: [(&str, &str); 2] = [
    (
        "engineering-publish-directional-roots",
        "management::engineering::publication::tests::publish_matches_wire",
    ),
    (
        "engineering-capture-directional-roots",
        "management::engineering::source_wire::capture_matches_wire",
    ),
];

/// Source-owned positive and negative wire behaviors replacing capture and standalone publication.
pub(super) const COMMISSIONING_CASES: [&str; 24] = [
    "commissioning-edit-directional-roots",
    "commissioning-versions-directional-roots",
    "commissioning-inventory-directional-roots",
    "commissioning-comparison-directional-roots",
    "commissioning-workbook-directional-roots",
    "engineering-worksheet-directional-roots",
    "commissioning-options-directional-roots",
    "commissioning-create-directional-roots",
    "commissioning-list-directional-roots",
    "commissioning-draft-directional-roots",
    "commissioning-update-directional-roots",
    "commissioning-source-directional-roots",
    "commissioning-entries-directional-roots",
    "commissioning-select-directional-roots",
    "commissioning-start-directional-roots",
    "commissioning-review-directional-roots",
    "commissioning-change-directional-roots",
    "commissioning-grant-directional-roots",
    "commissioning-access-directional-roots",
    "commissioning-recheck-directional-roots",
    "commissioning-verification-directional-roots",
    "commissioning-inspect-directional-roots",
    "control-submit-directional-roots",
    "commissioning-operation-directional-roots",
];

#[cfg(test)]
pub(crate) const REQUIRED_CONTRACTS: usize =
    HISTORICAL_CONTRACTS - RETIRED_CONTRACTS.len() + COMMISSIONING_CASES.len();

fn contract_lineage(cases: &[Case]) -> AnyhowResult<()> {
    const ORIGINAL: &str = "9cd8db5ecc735cd477954fa55863da53e68fc2f08e3f245880635d8ce1de9277";
    let mut missing = BTreeSet::from(COMMISSIONING_CASES);
    let mut original = BTreeMap::new();
    for case in cases {
        if missing.remove(case.id.as_str()) {
            ensure!(
                case.groups == ["CT007", "CT008"],
                "Wrong wire obligations for {}",
                case.id
            );
        } else {
            ensure!(
                original
                    .insert(case.id.as_str(), (case.name, case.groups))
                    .is_none(),
                "Duplicate retained contract {}",
                case.id
            );
        }
    }
    ensure!(
        missing.is_empty(),
        "Missing commissioning contracts {missing:?}"
    );
    for (id, name) in RETIRED_CONTRACTS {
        ensure!(
            original.insert(id, (name, &["CT007", "CT008"])).is_none(),
            "Retired contract remains active: {id}"
        );
    }
    let observed = hex::encode(Sha256::digest(serde_json::to_vec(&original)?));
    ensure!(
        original.len() == HISTORICAL_CONTRACTS && observed == ORIGINAL,
        "Retained contract IDs, libtest names or rule memberships differ from contracts.rs at 3776c3fe: reconstructed {} entries, expected {HISTORICAL_CONTRACTS} ({ORIGINAL}), observed {observed}",
        original.len()
    );
    Ok(())
}

/// Check the registered domain obligations independently from the libtest names.
fn obligations(suite: Suite, cases: &[Case]) -> AnyhowResult<()> {
    let mut bindings = BTreeMap::new();
    for case in cases {
        for group in case.groups {
            let members: &mut BTreeSet<&str> = bindings.entry(*group).or_default();
            ensure!(
                members.insert(&case.id),
                "Repeated {group} binding for {}",
                case.id
            );
        }
    }
    let groups: BTreeSet<_> = bindings.keys().copied().collect();
    let required: &[&str] = match suite {
        Suite::Contracts => {
            contract_lineage(cases)?;
            let independent: BTreeSet<_> = cases
                .iter()
                .filter(|case| case.groups.is_empty())
                .map(|case| case.id.as_str())
                .collect();
            ensure!(
                independent
                    == BTreeSet::from([
                        "alarm-commit-original-identity",
                        "delivery-policy-rejects-retired-input",
                        "engineering-namespace-identity",
                        "original-scalar-budget"
                    ]),
                "Independent contracts changed"
            );
            for (rule, expected) in [
                ("CT001", 4),
                ("CT002", 24),
                ("CT003", 5),
                ("CT005", 5),
                ("CT006", 10),
                // Both groups contain the two retired routes' replacements and the reviewed
                // workflow resources. Their explicit memberships are independently checked below.
                ("CT007", 58),
                ("CT008", 34),
            ] {
                let members = bindings.get(rule).context("missing contract family")?;
                if matches!(rule, "CT007" | "CT008") {
                    let changed = BTreeSet::from(COMMISSIONING_CASES);
                    ensure!(
                        changed.is_subset(members)
                            && members.difference(&changed).count() + RETIRED_CONTRACTS.len()
                                == expected,
                        "Endpoint migration or retained {rule} coverage mismatch"
                    );
                } else {
                    ensure!(
                        members.len() == expected,
                        "Unexpected number of wire tests for {rule}"
                    );
                }
            }
            &[
                "CT001", "CT002", "CT003", "CT005", "CT006", "CT007", "CT008",
            ]
        }
        Suite::Schema => {
            let scenarios: BTreeSet<_> = cases.iter().map(|case| case.id.as_str()).collect();
            ensure!(
                scenarios
                    == BTreeSet::from([
                        "catalog-drift-rejected",
                        "compatible-build-reopen",
                        "durability-physical-pool",
                        "file-integrity-and-reopen",
                        "foreign-view-rejected",
                        "fresh-installation",
                        "history-cursor-and-owner-scope",
                        "legacy-database-rejected",
                        "unresolved-fixed-query-plan"
                    ]),
                "Incomplete SQLite verification"
            );
            &[]
        }
        Suite::Foundation => {
            let observed: BTreeSet<_> = cases.iter().filter_map(|c| c.invariant).collect();
            let expected = bindings::invariants();
            ensure!(
                observed == expected.iter().map(String::as_str).collect(),
                "Incomplete system invariants"
            );
            &[]
        }
        Suite::Lifecycle => &[
            "cpu-admission",
            "forwarding-watermark",
            "http-startup",
            "installation-ownership",
            "management",
            "native-installation",
            "operator-diagnostics",
            "process-deadline",
            "publication",
            "session-retirement",
            "startup-rollback",
            "supervision",
            "watchdog",
            "writer-recovery",
        ],
        Suite::Collection => &[
            "atomic-publication-and-authority",
            "compiled-collection",
            "dense-state-and-cow",
            "dirty-queue-and-reconciliation",
            "ten-drivers-protocol-coverage",
            "v3-northward-fencing",
        ],
        Suite::Delivery => &[
            "compiled-routing-and-batch",
            "d2-borrowed-view-and-codec",
            "four-northward-plugins",
            "latest-delivery-fair-retry",
            "ws-contract-and-ui-fencing",
            "ws-observation-and-auth-projection",
        ],
    };
    ensure!(
        groups == required.iter().copied().collect(),
        "Incorrect {suite:?} coverage groups"
    );
    Ok(())
}

pub(super) fn registered(suite: Suite) -> Vec<Case> {
    match suite {
        Suite::Contracts => contracts::cases(),
        Suite::Schema => schema::cases(),
        Suite::Foundation => foundation::cases(),
        Suite::Lifecycle => lifecycle::cases(),
        Suite::Collection => collection::cases(),
        Suite::Delivery => delivery::cases(),
    }
}

pub(crate) fn checked(suite: Suite) -> AnyhowResult<Vec<Case>> {
    let cases = registered(suite);
    let mut ids = BTreeSet::new();
    let mut coordinates = BTreeSet::new();
    let root = workspace_root()?;
    let mut sources = BTreeMap::new();
    for row in &cases {
        ensure!(
            row.id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
                && ids.insert(&row.id)
                && coordinates.insert((row.package, row.target, row.name)),
            "Duplicate or invalid test {:?}",
            row.id
        );
        let path = root.join(row.source);
        if !sources.contains_key(row.source) {
            ensure!(
                path.canonicalize()? == path && path.starts_with(&root),
                "Invalid test source {}",
                row.source
            );
            let declarations = test_declarations(&fs::read_to_string(&path)?)
                .with_context(|| format!("Parsing test source {}", row.source))?;
            sources.insert(row.source, declarations);
        }
        let leaf = row.name.rsplit_once("::").map_or(row.name, |(_, s)| s);
        ensure!(
            sources[row.source].get(leaf) == Some(&1),
            "Expected one declaration for test {} in {}",
            row.name,
            row.source
        );
    }
    obligations(suite, &cases)?;
    Ok(cases)
}

fn invoke(
    run: &RunContext,
    target: &Target,
    peer: Option<&Peer>,
    executable: &Path,
    args: &[&str],
    out: &Path,
) -> AnyhowResult<(TerminalState, String)> {
    let mut spec = CommandSpec::libtest(
        executable,
        target.manifest.parent().context("No package directory")?,
    )?;
    let command = spec.command().args(args);
    if let Some(selected) = peer {
        selected.bind(command)?;
    }
    for (name, path) in &target.programs {
        ensure!(
            path.is_file() && path.canonicalize()? == *path,
            "Invalid binary binding"
        );
        command.env(format!("CARGO_BIN_EXE_{name}"), path);
    }
    let result = spec.run(run, out, &[])?;
    let written = receipts::terminal(&out.with_extension("json"), &serde_json::to_value(&result)?);
    if matches!(
        result.state,
        TerminalState::EnvironmentStop | TerminalState::Interrupted
    ) {
        if let Err(cause) = result.require_success() {
            return match written {
                Ok(()) => Err(cause),
                Err(error) => {
                    Err(cause).context(format!("Cannot publish libtest terminal: {error:#}"))
                }
            };
        }
    }
    written?;
    run.check_active()?;
    let log = result.log.as_ref().context("Missing libtest stdout")?;
    Ok((result.state, terminal::log(&log.path)?))
}

fn single_pass(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("test result: ok. 1 passed; 0 failed; 0 ignored; ") else {
        return false;
    };
    let rest = rest.strip_prefix("0 measured; ").unwrap_or(rest);
    let Some((filtered, tail)) = rest.split_once(" filtered out") else {
        return false;
    };
    if filtered.is_empty()
        || !filtered.bytes().all(|v| v.is_ascii_digit())
        || filtered.parse::<usize>().is_err()
    {
        return false;
    }
    match tail {
        "" | ";" => true,
        time => time
            .strip_prefix("; finished in ")
            .and_then(|s| s.strip_suffix('s'))
            .is_some_and(|seconds| {
                seconds.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                    && seconds
                        .parse::<f64>()
                        .is_ok_and(|v| v.is_finite() && v >= 0.0)
            }),
    }
}

pub(crate) fn passed(log: &str, name: &str) -> bool {
    let mut started = false;
    let mut labelled = false;
    let mut ok = false;
    let mut finished = false;
    let prefix = format!("test {name} ... ");
    let panic = format!("test {name} - should panic ... ");
    for line in log.lines() {
        if line.starts_with("running ") && (line.ends_with(" test") || line.ends_with(" tests")) {
            if line != "running 1 test" || started {
                return false;
            }
            started = true;
        } else if let Some(tail) = line
            .strip_prefix(&prefix)
            .or_else(|| line.strip_prefix(&panic))
        {
            if !started || labelled || tail.starts_with("FAILED") || tail.starts_with("ignored") {
                return false;
            }
            labelled = true;
            ok = tail == "ok";
        } else if line.starts_with("test ") && line.contains(" ... ") {
            return false;
        } else if line == "ok" {
            if !labelled || finished || ok {
                return false;
            }
            ok = true;
        } else if line.starts_with("test result: ") {
            if !ok || finished || !single_pass(line) {
                return false;
            }
            finished = true;
        } else if labelled && !finished && (line == "FAILED" || line.starts_with("ignored")) {
            return false;
        }
    }
    finished
}

impl ReleaseSet {
    /// Every case is executed from the owner's original, rechecked Cargo products.
    fn execute_cases(
        &self,
        cases: Vec<Case>,
        directory: &Path,
        run: &RunContext,
    ) -> AnyhowResult<Vec<Outcome>> {
        let keys = cases
            .iter()
            .map(|case| (case.package.to_owned(), case.target.to_owned()))
            .collect();
        let metadata = self.directory.join("cargo-metadata.stdout");
        let mut targets = cargo::targets(&workspace_root()?, &metadata, keys)?;
        let binaries = cargo::programs(&self.events, &self.roots.products)?;
        for unit in &mut targets {
            if let Some(programs) =
                binaries.get(unit.manifest.to_str().context("Invalid manifest path")?)
            {
                unit.programs.clone_from(programs);
            }
        }
        let paths = cargo::artifacts(
            &self.events,
            &targets,
            &self.roots.intermediates.join("release/deps"),
            self.manifest["feature_selection"] == "all-features",
        )?;
        let mut inventory = BTreeMap::new();
        let mut all_programs = BTreeMap::new();
        for path in paths
            .values()
            .chain(targets.iter().flat_map(|t| t.programs.values()))
        {
            if !all_programs.contains_key(path) {
                all_programs.insert(path.clone(), digest(path)?);
            }
        }
        self.verify(&all_programs)?;
        for t in &targets {
            let key = (t.package.clone(), t.target.clone());
            ensure!(
                cases
                    .iter()
                    .any(|c| c.package == t.package && c.target == t.target),
                "Unexpected test target"
            );
            let path = paths.get(&key).context("Missing bound artifact")?;
            let sha = all_programs[path].clone();
            let (state, listing) = invoke(
                run,
                t,
                None,
                path,
                &["--list", "--format", "terse"],
                &directory.join(format!("list-{}-{}", t.package, t.target)),
            )?;
            let mut names = BTreeSet::new();
            for name in listing.lines().filter_map(|s| s.strip_suffix(": test")) {
                ensure!(names.insert(name.to_string()), "Repeated libtest name");
            }
            ensure!(
                state == TerminalState::Passed && !names.is_empty(),
                "Missing test inventory"
            );
            inventory.insert(key, (t, sha, names));
        }
        let mut outcomes = Vec::with_capacity(cases.len());
        for case in cases {
            let key = (case.package.to_owned(), case.target.to_owned());
            let (target, sha, names) = inventory.get(&key).context("No matching test artifact")?;
            let path = &paths[&key];
            let state = if names.contains(case.name) {
                let (result, log) = invoke(
                    run,
                    target,
                    self.peer.as_ref().filter(|_| {
                        target.package == "ng-gateway-bin"
                            && target.target == "authentication_streams"
                    }),
                    path,
                    &[case.name, "--exact", "--test-threads=1"],
                    &directory.join(format!("case-{}", case.id)),
                )?;
                if result == TerminalState::Passed && !passed(&log, case.name) {
                    CaseState::NoPass
                } else {
                    CaseState::from(result)
                }
            } else {
                CaseState::Missing
            };
            outcomes.push(Outcome {
                case,
                artifact: path.clone(),
                artifact_sha256: sha.clone(),
                state,
            });
        }
        for (key, (_, sha, _)) in inventory {
            ensure!(digest(&paths[&key])? == sha, "Test executable changed");
        }
        self.verify(&all_programs)?;
        Ok(outcomes)
    }
}

/// Measure a registered suite from the owner of its original build.
pub(super) fn measure(
    suite: Suite,
    dir: &Path,
    release: &ReleaseSet,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let cases = checked(suite)?;
    let gate = match suite {
        Suite::Schema => Gate::Schema,
        Suite::Contracts => Gate::Contracts,
        _ => Gate::System,
    };
    let suite_name = match suite {
        Suite::Schema | Suite::Contracts | Suite::Foundation => "foundation",
        Suite::Collection => "collection",
        Suite::Lifecycle => "lifecycle",
        Suite::Delivery => "delivery",
    };
    let rows = release.execute_cases(cases, dir, run)?;
    let passed = rows.iter().filter(|r| r.state == CaseState::Passed).count();
    let claims = if matches!(suite, Suite::Contracts | Suite::Schema | Suite::Foundation) {
        let observed = rows
            .iter()
            .map(|r| (r.case.id.as_str(), r))
            .collect::<BTreeMap<_, _>>();
        bindings::observations(gate, |name| {
            observed.get(name).map(|row| Observation {
                state: row.state,
                artifact: &row.artifact,
                sha256: &row.artifact_sha256,
                case: Some(&row.case),
            })
        })?
    } else {
        Observations::default()
    };
    Ok(
        json!({"suite":suite_name,"selected_profile":"release","scope":gate.scope(),
        "feature_selection":release.identity["feature_selection"],"build":release.identity,
        "cargo_events_sha256":release.identity["cargo_events_sha256"],"source_scope":"workspace_rust_and_cargo",
        "inputs_sha256":release.manifest["inputs_sha256"],"cases":rows,"passed":passed,
        "source_items":claims.items,"missing_source_scenarios":claims.missing}),
    )
}

/// A public gate and the full workspace qualification execute the same case owner.
pub(super) fn gate(
    gate: Gate,
    root: &Path,
    dir: &Path,
    release: &ReleaseSet,
    run: &RunContext,
) -> AnyhowResult<Value> {
    system::complete_cases(match gate {
        Gate::Config => return config::measure(root, dir, release, run),
        Gate::Contracts => (
            Suite::Contracts,
            contract_checks::measure(root, dir, release, run)?,
        ),
        Gate::Schema => (Suite::Schema, measure(Suite::Schema, dir, release, run)?),
        Gate::System => (
            Suite::Foundation,
            foundation_gate::measure(root, dir, release, run)?,
        ),
        _ => anyhow::bail!("Unknown registered case owner"),
    })
}

/// Select only the required programs for a standalone gate.
pub(super) fn standalone(selected: Gate, worktree: bool) -> AnyhowResult<()> {
    let capture = if worktree {
        ensure!(
            matches!(selected, Gate::Schema | Gate::Config | Gate::Contracts),
            "Unsupported worktree diagnostic"
        );
        Inputs::worktree
    } else {
        Inputs::capture
    };
    let root = workspace_root()?;
    let target = env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let run = RunContext::install()?;
    let scratch = Scratch::new(&target)?;
    let result = (|| -> AnyhowResult<()> {
        let inventory;
        let selection = if selected == Gate::Config {
            Selection::Configuration
        } else {
            let suite = coordinates::suite(selected).context("Unregistered suite")?;
            inventory = checked(suite)?;
            Selection::Cases(suite, &inventory, None)
        };
        let inputs = capture(&root, &run)?;
        if let Origin::Worktree { removed } = &inputs.origin {
            println!(
                "Local preflight only, no release receipt. {} {}",
                inputs.identity,
                json!({"deleted":removed})
            );
        }
        let release = ReleaseSet::capture(
            &root,
            &scratch.capture("release")?,
            &target,
            &run,
            &inputs,
            selection,
        )?;
        let dir = scratch.capture("registered")?;
        let report = gate(selected, &root, &dir, &release, &run)?;
        receipts::terminal(&dir.join("report.json"), &report)?;
        inputs.recheck(&root, &run)?;
        ensure!(
            Coverage::deserialize(&report["coverage"])? == Coverage::Complete
                && report["remaining"] == json!([]),
            "Incomplete {} execution: {}",
            selected.name(),
            report["remaining"]
        );
        if selected == Gate::Config {
            println!(
                "Verified {} configuration tests and {} Compose / {} Helm deployments",
                report["tests"]
                    .as_array()
                    .context("Missing parser cases")?
                    .len(),
                report["compose"]
                    .as_array()
                    .context("No Compose results")?
                    .len(),
                report["helm"].as_array().context("No Helm results")?.len()
            );
        } else {
            let proof = coordinates::summarize(selected, &dir, &report)?;
            println!(
                "Verified {} of {} registered {} cases",
                proof["passed"],
                proof["registered"],
                selected.name()
            );
        }
        run.check_active()
    })();
    match (result, scratch.close()) {
        (result, Ok(())) => result,
        (Err(error), Err(cleanup)) => {
            Err(error).context(format!("Case cleanup failed: {cleanup:#}"))
        }
        (Ok(_), Err(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        checked, invoke, passed, test_declarations, RunContext, Suite, Target, TerminalState,
    };
    use anyhow::{ensure, Result as AnyhowResult};
    use serde_json::json;
    use std::{
        collections::BTreeSet,
        env,
        fs::{self, File},
        path::Path,
        process::{self, Command},
        thread,
        time::{Duration, Instant},
    };

    /// A successful leader must not leave a compiler holding the log and a file lock.
    #[test]
    fn exiting_case_with_a_live_compiler_never_passes() -> AnyhowResult<()> {
        const ENTRY: &str = "verify::cases::tests::exiting_case_with_a_live_compiler_never_passes";
        const ARGS: [&str; 3] = ["--exact", ENTRY, "--nocapture"];
        const ROLE: &str = "CARGO_BIN_EXE_owned-compiler";
        if let Some(executable) = env::var_os(ROLE) {
            ensure!(
                Path::new(&executable) == env::current_exe()?.canonicalize()?,
                "Wrong fixture executable"
            );
            let start = Instant::now();
            if env::var_os("NG_TEST_COMPILER_CHILD").is_some() {
                let lock = File::create_new("compiler.lock")?;
                lock.try_lock()?;
                eprintln!("compiler still running");
                File::create_new("ready")?;
                while !Path::new("release").exists() && start.elapsed() < Duration::from_secs(5) {
                    thread::sleep(Duration::from_millis(10));
                }
                return Ok(());
            }
            let mut compiler = Command::new(executable)
                .args(ARGS)
                .env("NG_TEST_COMPILER_CHILD", "1")
                .spawn()?;
            while !Path::new("ready").exists() {
                ensure!(
                    compiler.try_wait()?.is_none(),
                    "Compiler exited during setup"
                );
                ensure!(
                    start.elapsed() < Duration::from_secs(3),
                    "Compiler was not ready"
                );
                thread::sleep(Duration::from_millis(10));
            }
            // Simulate a caller disappearing without closing its child's descriptors.
            process::exit(0);
        }
        let storage = tempfile::tempdir()?;
        let root = storage.path().canonicalize()?;
        let exe = env::current_exe()?.canonicalize()?;
        let target: Target = serde_json::from_value(json!({
            "package":"owned","target":"compiler","package_id":"owned",
            "manifest":root.join("Cargo.toml"),"source":exe,
            "programs":{"owned-compiler":exe},"declaration":{},"features":[]
        }))?;
        let outcome = invoke(
            &RunContext::install()?,
            &target,
            None,
            &exe,
            &ARGS,
            &root.join("case"),
        );
        let lock = File::open(root.join("compiler.lock"))?;
        let retired = lock.try_lock().is_ok();
        File::create_new(root.join("release"))?;
        if !retired {
            lock.lock()?;
        }
        let (state, _) = outcome?;
        assert_eq!(state, TerminalState::RunnerError);
        assert!(retired, "Compiler outlived its invocation");
        assert!(fs::read_to_string(root.join("case.stderr"))?.contains("compiler still running"));
        storage.close()?;
        Ok(())
    }

    #[test]
    fn test_owner_requires_a_declaration_and_rejects_ambiguous_names() -> AnyhowResult<()> {
        let declarations = test_declarations(
            r##"
                // #[test] fn comment() {}
                fn helper() { let _ = "#[test] fn simulated() {}"; }
                mod a { #[tokio::test] async fn repeated() {} }
                mod b { #[test] fn repeated() {} }
                mod c { #[actix_web::rt::test] async fn installed() {} }
            "##,
        )?;
        assert_eq!(declarations.len(), 2);
        assert_eq!(declarations.get("repeated"), Some(&2));
        assert_eq!(declarations.get("installed"), Some(&1));
        Ok(())
    }

    #[test]
    fn suite_inventory_preserves_behavior() -> AnyhowResult<()> {
        let mailbox =
            crate::architecture::resource_policy::mailbox_cases(&crate::workspace_root()?)?;
        let mut retained = BTreeSet::new();
        let mut added = BTreeSet::new();
        for (suite, count) in [
            (Suite::Foundation, 55),
            (Suite::Lifecycle, 68),
            (Suite::Collection, 57),
            (Suite::Delivery, 52),
        ] {
            let rows = checked(suite)?;
            let mut original = 0;
            for row in rows {
                let coordinate = (row.package, row.target, row.name);
                if suite == Suite::Foundation && mailbox.contains(&row.id) {
                    assert!(added.insert(coordinate));
                } else {
                    original += 1;
                    retained.insert(coordinate);
                }
            }
            assert_eq!(original, count);
        }
        assert_eq!(retained.len(), 215);
        assert_eq!(added.len(), mailbox.len());
        assert!(retained.is_disjoint(&added));
        // Keep the prior non-migrated obligations intact and compare the migration by exact name.
        let contracts = checked(Suite::Contracts)?;
        let expected = BTreeSet::from(super::COMMISSIONING_CASES);
        let migrated = contracts
            .iter()
            .filter_map(|case| {
                expected
                    .contains(case.id.as_str())
                    .then_some(case.id.as_str())
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(migrated, expected);
        assert_eq!(
            contracts.len() - migrated.len() + super::RETIRED_CONTRACTS.len(),
            super::HISTORICAL_CONTRACTS
        );
        assert_eq!(checked(Suite::Schema)?.len(), 9);
        Ok(())
    }

    #[test]
    fn contract_lineage_rejects_same_size_substitution_and_swapped_obligations() -> AnyhowResult<()>
    {
        let mut contracts = super::registered(Suite::Contracts);
        super::contract_lineage(&contracts)?;
        let index = contracts
            .iter()
            .position(|case| case.groups == ["CT007"])
            .ok_or_else(|| anyhow::anyhow!("No retained CT007 contract"))?;
        let original =
            std::mem::replace(&mut contracts[index].id, "substitute-wire-case".to_owned());
        assert!(super::obligations(Suite::Contracts, &contracts).is_err());
        contracts[index].id = original;
        let other = contracts
            .iter()
            .position(|case| case.groups == ["CT008"])
            .ok_or_else(|| anyhow::anyhow!("No retained CT008 contract"))?;
        contracts[index].groups = &["CT008"];
        contracts[other].groups = &["CT007"];
        assert!(super::obligations(Suite::Contracts, &contracts).is_err());
        contracts[index].groups = &["CT007"];
        contracts[other].groups = &["CT008"];
        contracts[index].name = contracts[other].name;
        assert!(super::obligations(Suite::Contracts, &contracts).is_err());
        Ok(())
    }

    #[test]
    fn empty_or_ignored_case_never_passes() {
        let valid="running 1 test\ntest item ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 2 filtered out\n";
        assert!(passed(valid, "item"));
        assert!(!passed(valid, "another"));
        assert!(!passed(&valid.replace("... ok", "... ignored"), "item"));
        assert!(!passed(&valid.replace("1 passed", "0 passed"), "item"));
        assert!(!passed(&valid.repeat(2), "item"));
    }
}
