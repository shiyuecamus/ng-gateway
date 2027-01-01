//! Review declarations, independent Playwright discovery and final journeys by the same full identity.
use super::{Selection, APP, SHELL};
use crate::verify::{
    abi::digest,
    evidence::{bounded_bytes, decode, valid_hash, Fingerprint, MAX_BYTES},
    terminal::{ExitPolicy, ProcessFacts, TerminalState},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, iter,
    path::Path,
    str::from_utf8,
};

const FILE: &str = "ng-gateway-xtask/verification/browser-cases.v11.json";
const ORIGINAL: &[u8] = include_bytes!("../../../verification/browser-cases.v11.json");
const TENTH: &[u8] = include_bytes!("../../../verification/browser-cases.v10.json");
const NINTH: &[u8] = include_bytes!("../../../verification/browser-cases.v9.json");
const EIGHTH: &[u8] = include_bytes!("../../../verification/browser-cases.v8.json");
const SEVENTH: &[u8] = include_bytes!("../../../verification/browser-cases.v7.json");
const SIXTH: &[u8] = include_bytes!("../../../verification/browser-cases.v6.json");
const FROZEN: &[u8] = include_bytes!("../../../verification/browser-cases.json");
const BASELINE: &str = "3c7e423016efbd9565ddbca837494ca9339c5b06a88c4b774d35341473f0335a";
const HISTORY: &[(&str, &[u8], &str)] = &[
    (
        "browser-cases.v2.json",
        include_bytes!("../../../verification/browser-cases.v2.json"),
        "e8c1986c15e576b0519c84fa263c58aabf3745095511113f5bbde387c8a543c4",
    ),
    (
        "browser-cases.v3.json",
        include_bytes!("../../../verification/browser-cases.v3.json"),
        "bc19744bfe12a99a383d89774e8eaa7a78caf39cb3f4adf64388791cf0883874",
    ),
    (
        "browser-cases.v4.json",
        include_bytes!("../../../verification/browser-cases.v4.json"),
        "be6826735d571ea7064ea56c44e989fef5bed719901681a5f7d50c0e735437a0",
    ),
    (
        "browser-cases.v5.json",
        include_bytes!("../../../verification/browser-cases.v5.json"),
        "227d5134106a832081862ba0c24a9ee108e49cad41ce7342c82d2639705c5756",
    ),
    (
        "browser-cases.v6.json",
        SIXTH,
        "16b86d1fa93ad70866ecaa3ea5cf5ae633977cbf52f9a12f242a8574773aa308",
    ),
    (
        "browser-cases.v7.json",
        SEVENTH,
        "7496d93973c3bb3a33858073d692192f4e7211707ba6e7da85ab74f8411f7fd9",
    ),
    (
        "browser-cases.v8.json",
        EIGHTH,
        "30ea60fe0673a30befbebed7941cb88e06c532b7e2ad8622cc41b60ce096d040",
    ),
    (
        "browser-cases.v9.json",
        NINTH,
        "af6e4306654ce7cd8f98a8f29f3f775d21e92db62a668c632b95933cf0caa4bd",
    ),
    (
        "browser-cases.v10.json",
        TENTH,
        "979be911a68ae91cd27f53e85343d44b284cae7270042530da69fb5b8c29c6e5",
    ),
];
// The tested listing, test runner and submitted result cannot approve replacements.
const APPROVED: &str = "c25ef72f01474d68a07ed2f23ca9c75c11b94b1c2011a4a520dfbc2d0287e055";

fn authorize(bytes: &[u8]) -> AnyhowResult<Registration> {
    ensure!(
        hex::encode(Sha256::digest(bytes)) == APPROVED,
        "Unapproved browser declaration"
    );
    let source: Registration = decode(bytes)?;
    ensure!(
        hex::encode(Sha256::digest(FROZEN)) == BASELINE,
        "Changed first browser inventory"
    );
    let mut predecessor = BASELINE;
    for (version, &(name, original, digest)) in (2..).zip(HISTORY) {
        let prior: Registration = decode(original)?;
        ensure!(
            hex::encode(Sha256::digest(original)) == digest
                && prior.version == version
                && prior.previous_sha256 == predecessor,
            "Different historical browser inventory {name}"
        );
        if version >= 3 {
            ensure!(
                source.journeys.keys().eq(prior.journeys.keys()),
                "The reviewed migration must preserve every journey from {name}"
            );
        }
        if version == 5 {
            let sixth: Registration = decode(SIXTH)?;
            sixth.verify_support_edit(&prior)?;
        }
        if version == 6 {
            let seventh: Registration = decode(SEVENTH)?;
            seventh.verify_case_edits(&prior)?;
        }
        if version == 7 {
            let eighth: Registration = decode(EIGHTH)?;
            eighth.verify_case_edits(&prior)?;
        }
        if version == 8 {
            let ninth: Registration = decode(NINTH)?;
            ninth.verify_case_edits(&prior)?;
        }
        if version == 9 {
            let tenth: Registration = decode(TENTH)?;
            tenth.verify_support_edit(&prior)?;
        }
        if version == 10 {
            source.verify_case_edits(&prior)?;
        }
        for (id, item) in prior.journeys {
            ensure!(
                source
                    .journeys
                    .get(&id)
                    .is_some_and(|case| case.file == item.file
                        && case.title == item.title
                        && case.project_id == item.project_id
                        && case.project_name == item.project_name),
                "Retired or substituted browser journey {id}"
            );
        }
        predecessor = digest;
    }
    ensure!(
        source.previous_sha256 == predecessor,
        "Wrong browser inventory predecessor"
    );
    Ok(source)
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Case {
    file: String,
    line: usize,
    column: usize,
    title: String,
    project_id: String,
    project_name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Registration {
    version: u32,
    playwright: String,
    manager: String,
    lock_sha256: String,
    config_sha256: String,
    files: BTreeMap<String, String>,
    previous_sha256: String,
    support: BTreeMap<String, String>,
    pub(super) journeys: BTreeMap<String, Case>,
}

impl Registration {
    /// Support-only changes must not move a test, its declaration or its tools.
    fn verify_support_edit(&self, prior: &Self) -> AnyhowResult<()> {
        let owner = match (prior.version, self.version) {
            (5, 6) => "gateway.ts",
            (9, 10) => "commissioning-workspace.ts",
            _ => anyhow::bail!("Unreviewed browser helper transition"),
        };
        ensure!(
            prior.journeys == self.journeys
                && prior.files == self.files
                && prior.config_sha256 == self.config_sha256
                && prior.lock_sha256 == self.lock_sha256
                && prior.playwright == self.playwright
                && prior.manager == self.manager
                && prior.support.contains_key(owner)
                && prior.support.keys().eq(self.support.keys())
                && prior.support.iter().all(|(file, hash)| {
                    (file == owner) != (self.support.get(file) == Some(hash))
                }),
            "Changed browser inputs outside the approved helper {owner}"
        );
        Ok(())
    }

    /// Bind each reviewed edit to the changed files and exact declaration
    /// positions. Multiple cases may share one declaration inside a loop.
    fn verify_case_edits(&self, prior: &Self) -> AnyhowResult<()> {
        let (files, moved, shifts) = match (prior.version, self.version) {
            (6, 7) => (
                &["monitor-delta-recovery.spec.ts", "modbus-kernel.spec.ts"][..],
                "monitor-delta-recovery.spec.ts",
                &[("20d1f72b7e16eb1d5a33-a0ad06e39fb65c337f18", 773, 768)][..],
            ),
            (7, 8) => (
                &["point-constraints.spec.ts"][..],
                "point-constraints.spec.ts",
                &[
                    ("f33733e6f9347e060fbb-3e292ab7a47f0bf6eba5", 729, 673),
                    ("f33733e6f9347e060fbb-4260c9481b1c2f75e4b3", 729, 673),
                    ("f33733e6f9347e060fbb-6349c483bb6d08e2a4ec", 729, 673),
                    ("f33733e6f9347e060fbb-8e520c5f83ea88c91290", 729, 673),
                ][..],
            ),
            (8, 9) => (
                &["iec61850-publication.spec.ts"][..],
                "iec61850-publication.spec.ts",
                &[
                    ("41a90a2d5b7cee94ab01-6210533e5f237fadf8cf", 3124, 3132),
                    ("41a90a2d5b7cee94ab01-a9690014cbb2436c6c99", 3124, 3132),
                    ("41a90a2d5b7cee94ab01-821446e8d8b32f6540c9", 3270, 3278),
                    ("41a90a2d5b7cee94ab01-ff42b5f11bdbe4451855", 3270, 3278),
                ][..],
            ),
            (10, 11) => (
                &["cjt188-kernel.spec.ts"][..],
                "cjt188-kernel.spec.ts",
                &[][..],
            ),
            _ => anyhow::bail!("Unreviewed browser inventory transition"),
        };
        ensure!(
            prior.config_sha256 == self.config_sha256
                && prior.lock_sha256 == self.lock_sha256
                && prior.playwright == self.playwright
                && prior.manager == self.manager
                && prior.support == self.support
                && prior.files.keys().eq(self.files.keys())
                && files.iter().all(|name| prior.files.contains_key(*name))
                && prior.files.iter().all(|(file, hash)| {
                    files.contains(&file.as_str()) != (self.files.get(file) == Some(hash))
                })
                && prior.journeys.keys().eq(self.journeys.keys())
                && shifts
                    .iter()
                    .all(|(id, _, _)| prior.journeys.contains_key(*id)),
            "Changed browser inputs outside the reviewed edits"
        );
        for (id, old) in &prior.journeys {
            let next = self.journeys.get(id).context("Lost browser case")?;
            let valid = if let Some(&(_, from, to)) = shifts.iter().find(|(key, _, _)| *key == id) {
                old.file == moved
                    && old.line == from
                    && next.line == to
                    && old.column == next.column
                    && old.file == next.file
                    && old.title == next.title
                    && old.project_id == next.project_id
                    && old.project_name == next.project_name
            } else {
                next == old
            };
            ensure!(valid, "Unreviewed declaration shift for {id}");
        }
        Ok(())
    }
}

impl Case {
    fn observed(spec: &Value, test: &Value) -> AnyhowResult<Self> {
        let case = Self {
            file: String::deserialize(&spec["file"])?,
            line: usize::deserialize(&spec["line"])?,
            column: usize::deserialize(&spec["column"])?,
            title: String::deserialize(&spec["title"])?,
            project_id: String::deserialize(&test["projectId"])?,
            project_name: String::deserialize(&test["projectName"])?,
        };
        ensure!(
            case.line > 0 && case.column > 0 && !case.title.is_empty() && !case.file.is_empty(),
            "Empty Playwright identity"
        );
        Ok(case)
    }
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(variant_identifier, rename_all = "camelCase")]
enum Status {
    Passed,
    Skipped,
    Failed,
    TimedOut,
    Interrupted,
}

impl Serialize for Status {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::Passed => "passed",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
            Self::TimedOut => "timedOut",
            Self::Interrupted => "interrupted",
        })
    }
}

#[derive(Deserialize, PartialEq)]
#[serde(variant_identifier, rename_all = "lowercase")]
enum Outcome {
    Expected,
    Skipped,
    Unexpected,
    Flaky,
}

#[derive(Deserialize, Serialize)]
struct ResultRow {
    #[serde(flatten)]
    case: Case,
    status: Status,
    retry: u32,
}

#[derive(Deserialize)]
struct Totals {
    expected: u64,
    unexpected: u64,
    skipped: u64,
    flaky: u64,
}

impl Totals {
    fn verify(&self, passed: u64, listed: u64) -> AnyhowResult<()> {
        ensure!(
            self.expected == passed
                && self.skipped == listed
                && self.unexpected == 0
                && self.flaky == 0,
            "Incomplete browser journey inventory"
        );
        Ok(())
    }
}

/// Authenticate and parse one bounded snapshot. Playwright's other reporter fields
/// (attachments, timings and output) have no authority over the verdict.
fn read(path: &Path) -> AnyhowResult<(Value, String)> {
    ensure!(path.canonicalize()? == path, "Redirected Playwright report");
    let bytes = bounded_bytes(path, MAX_BYTES)?;
    let report: Value = decode(bytes.as_slice())?;
    ensure!(
        report["errors"].as_array().is_some_and(Vec::is_empty),
        "Failed Playwright report"
    );
    Ok((report, hex::encode(Sha256::digest(&bytes))))
}

fn journeys<'a>(
    report: &'a Value,
    mut visit: impl FnMut(&'a str, Case, Outcome, &'a [Value]) -> AnyhowResult<()>,
) -> AnyhowResult<()> {
    let mut pending = vec![report];
    while let Some(suite) = pending.pop() {
        if let Some(groups) = suite.get("suites") {
            pending.extend(groups.as_array().context("Invalid Playwright group")?);
        }
        let Some(specs) = suite.get("specs") else {
            continue;
        };
        for spec in specs.as_array().context("Invalid Playwright specs")? {
            let id = spec["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("Missing Playwright ID")?;
            let [test] = spec["tests"]
                .as_array()
                .context("Missing Playwright test")?
                .as_slice()
            else {
                anyhow::bail!("Expected one project for {id}");
            };
            ensure!(
                spec["ok"] == true
                    && Status::deserialize(&test["expectedStatus"])? == Status::Passed,
                "Failed or disabled Playwright spec {id}"
            );
            visit(
                id,
                Case::observed(spec, test)?,
                Outcome::deserialize(&test["status"])?,
                test["results"]
                    .as_array()
                    .context("Missing Playwright results")?,
            )?;
        }
    }
    Ok(())
}

/// Compare independent live discovery with the actual result stream before retiring the files.
pub(super) fn observe(path: &Path, expected: u64, declared: &Path) -> AnyhowResult<Value> {
    ensure!(
        expected > 0 && path != declared,
        "Invalid Playwright inputs"
    );
    let (report, original) = read(path)?;
    let mut executed = BTreeMap::new();
    journeys(&report, |id, case, outcome, results| {
        let [result] = results else {
            anyhow::bail!("Missing or retried Playwright journey {id}")
        };
        let status = Status::deserialize(&result["status"])?;
        let retry = u32::deserialize(&result["retry"])?;
        ensure!(
            outcome == Outcome::Expected
                && status == Status::Passed
                && result.get("error").is_none()
                && result.get("errorLocation").is_none()
                && result["errors"].as_array().is_some_and(Vec::is_empty),
            "Failed or skipped Playwright journey {id}"
        );
        ensure!(
            retry == 0
                && executed
                    .insert(
                        id,
                        ResultRow {
                            case,
                            status,
                            retry
                        }
                    )
                    .is_none(),
            "Repeated or retried Playwright journey {id}"
        );
        Ok(())
    })?;
    let actual = executed.len() as u64;
    ensure!(actual == expected, "Incomplete browser journey inventory");
    Totals::deserialize(&report["stats"])?.verify(actual, 0)?;
    let (listing, listing_sha) = read(declared)?;
    Totals::deserialize(&listing["stats"])?.verify(0, actual)?;
    let mut seen = BTreeMap::new();
    journeys(&listing, |id, case, outcome, results| {
        let row = executed
            .get(id)
            .with_context(|| format!("Missing Playwright journey {id}"))?;
        ensure!(
            outcome == Outcome::Skipped
                && results.is_empty()
                && case == row.case
                && seen.insert(id, case).is_none(),
            "Repeated or substituted journey: {id}"
        );
        Ok(())
    })?;
    ensure!(
        seen.len() == executed.len() && original != listing_sha,
        "Extra journeys not in the current checkout"
    );
    Ok(
        json!({"executed":actual,"stats":report["stats"],"report_sha256":original,"journeys":executed,
        "inventory_sha256":listing_sha,"discovery":{"cases":seen,"report_sha256":listing_sha}}),
    )
}

impl Selection {
    fn includes(self, item: &Case) -> bool {
        self.file().is_none_or(|name| name == item.file)
            && (self != Self::BrokerTime || item.title.contains("native modbus"))
    }

    /// A registered interpreter can be used only by its reviewed caller.
    /// Match the inspected bytes, including the code surrounding role literals.
    pub(in crate::verify) fn verify_reference_input(
        self,
        name: &str,
        bytes: &[u8],
    ) -> AnyhowResult<()> {
        let registry = self.registered()?;
        let expected = if name.ends_with(".spec.ts") {
            registry.files.get(name)
        } else {
            registry.support.get(name)
        }
        .context("Unknown browser reference caller")?;
        ensure!(
            hex::encode(Sha256::digest(bytes)) == *expected,
            "Unapproved browser reference caller {name}"
        );
        Ok(())
    }

    /// Only the compiled, reviewed inventory can supply expected case identities.
    pub(super) fn registered(self) -> AnyhowResult<Registration> {
        let mut source = authorize(ORIGINAL)?;
        ensure!(
            source.version == 11
                && !source.support.is_empty()
                && !source.files.is_empty()
                && source
                    .journeys
                    .values()
                    .map(|case| &case.file)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .eq(source.files.keys()),
            "Playwright file and journey declarations disagree"
        );
        source.journeys.retain(|_, item| self.includes(item));
        if let Some(file) = self.file() {
            source.files.retain(|name, _| name == file);
        }
        let selected = &source.journeys;
        let files = selected
            .values()
            .map(|case| case.file.as_str())
            .collect::<BTreeSet<_>>();
        ensure!(
            !selected.is_empty()
                && self.subset_size().is_none_or(|size| selected.len() == size)
                && files
                    .iter()
                    .copied()
                    .eq(source.files.keys().map(String::as_str)),
            "Missing registered Playwright coordinates"
        );
        Ok(source)
    }

    /// Selection is derived from the registered source on the checking machine.
    /// It never depends on the number, order or names supplied by the tested shell.
    pub(super) fn declarations(self, root: &Path, shell: &Value) -> AnyhowResult<Registration> {
        let file = root.join(FILE);
        ensure!(
            file.canonicalize()? == file
                && bounded_bytes(&file, ORIGINAL.len() as u64)? == ORIGINAL,
            "Changed browser declarations"
        );
        let source = self.registered()?;
        ensure!(
            shell["browser"] == SHELL
                && shell["revision"]
                    .as_str()
                    .is_some_and(|v| v.parse::<u32>().is_ok_and(|n| n > 0))
                && shell["version"].as_str().is_some_and(|v| !v.is_empty())
                && [
                    "executable_sha256",
                    "registry_sha256",
                    "launcher_sha256",
                    "cli_sha256",
                    "node_sha256",
                    "pnpm_sha256"
                ]
                .iter()
                .all(|&key| valid_hash(&shell[key]))
                && source.playwright == shell["package"]
                && source.manager == shell["manager"]
                && source.lock_sha256 == shell["lock_sha256"]
                && source.config_sha256 == shell["config_sha256"]
                && digest(&root.join("ng-gateway-ui/pnpm-lock.yaml"))? == source.lock_sha256
                && digest(&root.join(APP).join("playwright.config.ts"))? == source.config_sha256,
            "Unbound Playwright version, source or selection policy"
        );
        let selected = &source.journeys;
        for &(name, bytes, _) in
            iter::once(&("browser-cases.json", FROZEN, BASELINE)).chain(HISTORY)
        {
            let prior = root.join("ng-gateway-xtask/verification").join(name);
            ensure!(
                prior.canonicalize()? == prior
                    && bounded_bytes(&prior, bytes.len() as u64)? == bytes,
                "Replaced historical Playwright inventory {name}"
            );
        }
        let helpers = root.join(APP).join("tests/e2e");
        let mut names = BTreeSet::new();
        for entry in fs::read_dir(&helpers)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("Non UTF-8 browser input"))?;
            if name.ends_with(".ts") && !name.ends_with(".spec.ts") {
                ensure!(
                    entry.file_type()?.is_file() && names.insert(name),
                    "Aliased or duplicated browser helper"
                );
            }
        }
        ensure!(
            names.iter().eq(source.support.keys()),
            "Unreviewed or missing Playwright dependencies"
        );
        for (name, approved) in &source.support {
            let entry = helpers.join(name);
            ensure!(
                name.ends_with(".ts")
                    && !name.ends_with(".spec.ts")
                    && !name.contains(['/', '\\'])
                    && entry.canonicalize()? == entry
                    && digest(&entry)? == *approved,
                "Unreviewed browser helper {name}"
            );
        }
        let files = source.files.keys().map(String::as_str);
        for name in files {
            let path = root.join(APP).join("tests/e2e").join(name);
            ensure!(
                name.ends_with(".spec.ts")
                    && !name.contains(['/', '\\'])
                    && path.canonicalize()? == path,
                "Changed Playwright source {name}"
            );
            let bytes = bounded_bytes(&path, MAX_BYTES)?;
            ensure!(
                Some(&hex::encode(Sha256::digest(&bytes))) == source.files.get(name),
                "Changed Playwright source {name}"
            );
            let text = from_utf8(&bytes)?;
            let lines = text.lines().collect::<Vec<_>>();
            for (id, case) in selected.iter().filter(|(_, v)| v.file == name) {
                ensure!(
                    case.line > 0
                        && case.column > 0
                        && !id.is_empty()
                        && !case.title.is_empty()
                        && lines
                            .get(case.line - 1)
                            .is_some_and(|line| case.column <= line.chars().count()),
                    "Playwright declaration outside the source file: {id}"
                );
            }
        }
        Ok(source)
    }

    pub(in crate::verify) fn review(
        self,
        root: &Path,
        report: &Value,
    ) -> AnyhowResult<BTreeSet<String>> {
        let registry = self.declarations(root, &report["shell"])?;
        let expected = registry.journeys;
        let discovery = &report["discovery"];
        let listed = BTreeMap::<&str, Case>::deserialize(&discovery["cases"])?;
        let actual = BTreeMap::<&str, ResultRow>::deserialize(&report["journeys"])?;
        let argv = Vec::<&str>::deserialize(&report["command"])?;
        let [program, "exec", "playwright", "test", "--reporter=list,json", "--output", output, selection @ ..] =
            argv.as_slice()
        else {
            anyhow::bail!("Invalid Playwright invocation");
        };
        let program = Path::new(program);
        let result = Path::new(output);
        ensure!(
            program.is_absolute()
                && program.file_name().is_some_and(|name| name == "pnpm")
                && result.is_absolute()
                && result.ends_with("results"),
            "Unbound Playwright paths"
        );
        match self.file() {
            Some(file) => {
                let filter: &[&str] = if self == Self::BrokerTime {
                    &["--grep", "native modbus"]
                } else {
                    &[]
                };
                ensure!(
                    selection.split_first().is_some_and(|(name, tail)| *name
                        == format!("tests/e2e/{file}")
                        && tail == filter)
                        && registry
                            .files
                            .get(file)
                            .is_some_and(|sha| report["fixture_sha256"] == *sha),
                    "Unbound Playwright fixture for {self:?}"
                );
            }
            None => ensure!(
                selection.is_empty() && report.get("fixture_sha256").is_none(),
                "Unexpected Playwright filter"
            ),
        }
        let dir = result
            .parent()
            .context("Missing browser result parent")?
            .join("discovery/results");
        let mut invocation = argv;
        invocation[6] = dir.to_str().context("Invalid discovery directory")?;
        invocation.push("--list");
        let inventory = Fingerprint::try_from(&report["inventory_sha256"])?;
        ensure!(
            ProcessFacts::projection(&discovery["process"])?.verdict(ExitPolicy::Command)?
                == TerminalState::Passed
                && Vec::<&str>::deserialize(&discovery["argv"])? == invocation
                && valid_hash(&discovery["stdout_sha256"])
                && valid_hash(&discovery["stderr_sha256"])
                && inventory == Fingerprint::try_from(&discovery["report_sha256"])?
                && inventory != Fingerprint::try_from(&report["report_sha256"])?
                && listed.len() == expected.len(),
            "Missing or substituted Playwright discovery"
        );
        let wanted = expected.len() as u64;
        Totals::deserialize(&report["stats"])?.verify(wanted, 0)?;
        ensure!(
            u64::deserialize(&report["executed"])? == wanted
                && actual.len() == expected.len()
                && valid_hash(&report["stdout_sha256"])
                && valid_hash(&report["stderr_sha256"])
                && TerminalState::deserialize(&report["state"])? == TerminalState::Passed
                && i32::deserialize(&report["exit_code"])? == 0
                && ProcessFacts::projection(&report["process"])?.verdict(ExitPolicy::Command)?
                    == TerminalState::Passed,
            "Unbound Playwright execution for {self:?}"
        );
        for (id, item) in expected {
            let observed = actual
                .get(id.as_str())
                .context("Missing registered browser result")?;
            ensure!(
                listed.get(id.as_str()) == Some(&item)
                    && observed.status == Status::Passed
                    && observed.retry == 0
                    && observed.case == item,
                "Missing or substituted Playwright result {id}"
            );
        }
        Ok(registry.files.into_keys().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reviewed_upgrade_keeps_all_prior_journeys_even_when_line_numbers_move(
    ) -> AnyhowResult<()> {
        let baseline: Value = decode(FROZEN)?;
        let old = BTreeMap::<String, Case>::deserialize(&baseline["journeys"])?;
        let registration = Selection::Full.registered()?;
        for (id, case) in old {
            let current = registration
                .journeys
                .get(&id)
                .context("Lost reviewed browser case")?;
            ensure!(
                current.file == case.file
                    && current.title == case.title
                    && current.project_name == case.project_name
                    && current.project_id == case.project_id,
                "Changed reviewed journey {id}"
            );
        }
        Ok(())
    }

    #[test]
    fn removing_logs_does_not_allow_another_declaration_or_helper_to_move() -> AnyhowResult<()> {
        for (old, new, file, line) in [
            (SIXTH, SEVENTH, "monitor-delta-recovery.spec.ts", 768),
            (SEVENTH, EIGHTH, "point-constraints.spec.ts", 673),
        ] {
            let prior: Registration = decode(old)?;
            let mut altered: Registration = decode(new)?;
            altered.verify_case_edits(&prior)?;
            let item = altered
                .journeys
                .values_mut()
                .find(|v| v.file == file && v.line == line)
                .context("moved browser journey")?;
            item.line += 1;
            assert!(altered.verify_case_edits(&prior).is_err());
            let mut helper: Registration = decode(new)?;
            helper
                .support
                .remove("gateway.ts")
                .context("gateway fixture")?;
            assert!(helper.verify_case_edits(&prior).is_err());
            let mut unchanged: Registration = decode(new)?;
            unchanged.files = prior.files.clone();
            assert!(unchanged.verify_case_edits(&prior).is_err());
        }
        Ok(())
    }

    #[test]
    fn namespace_panel_wait_keeps_both_publication_loops_and_every_other_case() -> AnyhowResult<()>
    {
        let prior: Registration = decode(EIGHTH)?;
        let reviewed: Registration = decode(NINTH)?;
        reviewed.verify_case_edits(&prior)?;
        let file = "iec61850-publication.spec.ts";
        let mut moved = BTreeMap::new();
        for (id, old) in &prior.journeys {
            let next = reviewed.journeys.get(id).context("Missing journey")?;
            if old.file == file && matches!(old.line, 3124 | 3270) {
                assert_eq!(next.line, old.line + 8);
                *moved.entry(old.line).or_insert(0) += 1;
                let mut partial: Registration = decode(NINTH)?;
                partial.journeys.get_mut(id).context("Loop member")?.line = old.line;
                assert!(partial.verify_case_edits(&prior).is_err());
            } else {
                assert_eq!(old, next);
            }
        }
        assert_eq!(moved, BTreeMap::from([(3124, 2), (3270, 2)]));
        let mut unrelated: Registration = decode(NINTH)?;
        unrelated
            .files
            .get_mut("iec61850-goose-publication.spec.ts")
            .context("GOOSE publication source")?
            .clear();
        assert!(unrelated.verify_case_edits(&prior).is_err());
        Ok(())
    }

    #[test]
    fn engineering_readiness_changes_only_the_reviewed_workspace_helper() -> AnyhowResult<()> {
        let prior: Registration = decode(NINTH)?;
        let current: Registration = decode(TENTH)?;
        current.verify_support_edit(&prior)?;
        for fault in [
            "unrelated",
            "unchanged",
            "missing",
            "moved",
            "runner",
            "case",
        ] {
            let mut altered: Registration = decode(TENTH)?;
            match fault {
                "unrelated" => altered
                    .support
                    .get_mut("gateway.ts")
                    .context("Gateway launcher")?
                    .clear(),
                "unchanged" => altered.support = prior.support.clone(),
                "missing" => {
                    altered
                        .support
                        .remove("commissioning-workspace.ts")
                        .context("workspace")?;
                }
                "moved" => {
                    altered
                        .journeys
                        .values_mut()
                        .next()
                        .context("journey")?
                        .line += 1;
                }
                "runner" => altered.config_sha256.clear(),
                _ => altered
                    .files
                    .get_mut("iec61850-engineering.spec.ts")
                    .context("engineering spec")?
                    .clear(),
            }
            assert!(altered.verify_support_edit(&prior).is_err(), "{fault}");
        }
        Ok(())
    }

    #[test]
    fn meter_admission_keeps_every_journey_and_all_other_inputs() -> AnyhowResult<()> {
        let prior: Registration = decode(TENTH)?;
        let reviewed = authorize(ORIGINAL)?;
        let meter = "cjt188-kernel.spec.ts";
        assert_eq!(reviewed.journeys, prior.journeys);
        assert_eq!(reviewed.support, prior.support);
        for (id, case) in &prior.journeys {
            if case.file == meter {
                let mut moved: Registration = decode(ORIGINAL)?;
                moved.journeys.get_mut(id).context("Meter case")?.line += 1;
                assert!(moved.verify_case_edits(&prior).is_err());
            }
        }
        let mut stale: Registration = decode(ORIGINAL)?;
        stale.files.clone_from(&prior.files);
        assert!(stale.verify_case_edits(&prior).is_err());
        let mut other: Registration = decode(ORIGINAL)?;
        other
            .files
            .get_mut("point-constraints.spec.ts")
            .context("Other meter checks")?
            .clear();
        assert!(other.verify_case_edits(&prior).is_err());
        Ok(())
    }

    #[test]
    fn recalculating_external_digests_cannot_authorize_a_changed_dependency_or_case(
    ) -> AnyhowResult<()> {
        for group in ["journeys", "support"] {
            let mut value: Value = decode(ORIGINAL)?;
            let items = value[group]
                .as_object_mut()
                .context("Missing obligations")?;
            let key = items.keys().next().context("Empty obligations")?.clone();
            items.remove(&key);
            let bytes = serde_json::to_vec(&value)?;
            let outer = hex::encode(Sha256::digest(&bytes));
            assert_ne!(outer, APPROVED);
            assert!(authorize(&bytes).is_err());
        }
        Ok(())
    }
}
