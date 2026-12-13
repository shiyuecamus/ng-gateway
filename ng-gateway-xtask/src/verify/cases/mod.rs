//! Register behavior, select the Cargo test executable and require an exact libtest verdict.
use super::abi::digest;
use crate::workspace_root;
use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use syn::Item;

mod collection;
mod contracts;
mod delivery;
mod foundation;
mod lifecycle;
mod schema;

#[derive(Clone, Copy, ValueEnum, Debug)]
pub(crate) enum Suite {
    Contracts,
    Schema,
    Foundation,
    Lifecycle,
    Collection,
    Delivery,
}

#[derive(Serialize)]
struct Case {
    package: &'static str,
    target: &'static str,
    source: &'static str,
    id: String,
    name: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    invariant: Option<&'static str>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    groups: &'static [&'static str],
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
            name,
            invariant,
            groups,
        }
    }
}

#[derive(Deserialize)]
struct Target {
    package: String,
    target: String,
    package_id: String,
    manifest: PathBuf,
    source: PathBuf,
    programs: BTreeMap<String, PathBuf>,
}

#[derive(Serialize)]
struct Outcome {
    #[serde(flatten)]
    case: Case,
    artifact: PathBuf,
    artifact_sha256: String,
    state: &'static str,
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
                ("CT007", 58),
                ("CT008", 34),
            ] {
                ensure!(
                    bindings.get(rule).is_some_and(|ids| ids.len() == expected),
                    "Unexpected number of wire tests for {rule}"
                );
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
            let expected: BTreeSet<_> = (1..=15).map(|n| format!("INV{n:02}")).collect();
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

fn checked(suite: Suite) -> AnyhowResult<Vec<Case>> {
    let cases = match suite {
        Suite::Contracts => contracts::cases(),
        Suite::Schema => schema::cases(),
        Suite::Foundation => foundation::cases(),
        Suite::Lifecycle => lifecycle::cases(),
        Suite::Collection => collection::cases(),
        Suite::Delivery => delivery::cases(),
    };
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

fn artifacts(
    directory: &Path,
    targets: &[Target],
) -> AnyhowResult<BTreeMap<(String, String), PathBuf>> {
    let build =
        PathBuf::from(env::var_os("CARGO_TARGET_DIR").context("Missing Cargo target directory")?)
            .canonicalize()?;
    let mut paths = BTreeMap::new();
    let mut finished = false;
    for line in BufReader::new(File::open(directory.join("cargo-artifacts.stdout"))?).lines() {
        let row: Value = serde_json::from_str(&line?)?;
        ensure!(!finished, "Output after Cargo completed");
        if row["reason"] == "build-finished" {
            ensure!(row["success"] == true, "Test build failed");
            finished = true;
        }
        if row["reason"] != "compiler-artifact" || row["profile"]["test"] != true {
            continue;
        }
        let Some(executable) = row["executable"].as_str() else {
            continue;
        };
        for target in targets {
            if row["package_id"] != target.package_id
                || row["target"]["src_path"].as_str() != target.source.to_str()
            {
                continue;
            }
            ensure!(
                row["manifest_path"].as_str() == target.manifest.to_str(),
                "Unexpected test package manifest"
            );
            let path = PathBuf::from(executable);
            ensure!(
                path.is_file()
                    && path.canonicalize()? == path
                    && path.starts_with(&build)
                    && path
                        .parent()
                        .is_some_and(|dir| dir.ends_with("release/deps")),
                "Unbound test executable"
            );
            let key = (target.package.clone(), target.target.clone());
            ensure!(
                paths.insert(key, path.clone()).is_none_or(|p| p == path),
                "Multiple test artifacts"
            );
        }
    }
    ensure!(
        finished && paths.len() == targets.len(),
        "Missing or unsuccessful Cargo test outputs"
    );
    Ok(paths)
}

fn invoke(
    target: &Target,
    executable: &Path,
    args: &[&str],
    out: &Path,
) -> AnyhowResult<(&'static str, String)> {
    let stdout = out.with_extension("stdout");
    let stderr = out.with_extension("stderr");
    let mut command = Command::new(executable);
    command
        .args(args)
        .current_dir(target.manifest.parent().context("No package directory")?)
        .stdout(Stdio::from(File::create_new(&stdout)?))
        .stderr(Stdio::from(File::create_new(&stderr)?));
    for (name, _) in env::vars_os() {
        if name.to_string_lossy().starts_with("CARGO_BIN_EXE_") {
            command.env_remove(name);
        }
    }
    for (name, path) in &target.programs {
        ensure!(
            path.is_file() && path.canonicalize()? == *path,
            "Invalid binary binding"
        );
        command.env(format!("CARGO_BIN_EXE_{name}"), path);
    }
    let start = Instant::now();
    let mut child = command.spawn()?;
    let state = loop {
        if let Some(status) = child.try_wait()? {
            break if status.success() { "PASSED" } else { "FAILED" };
        }
        if start.elapsed() >= Duration::from_secs(120) {
            child.kill()?;
            child.wait()?;
            break "TIMEOUT";
        }
        thread::sleep(Duration::from_millis(10));
    };
    ensure!(
        fs::metadata(&stdout)?.len() <= 64 * 1024 * 1024
            && fs::metadata(&stderr)?.len() <= 64 * 1024 * 1024,
        "Oversized test evidence"
    );
    Ok((state, fs::read_to_string(stdout)?))
}

fn passed(log: &str, name: &str) -> bool {
    let mut started = false;
    let mut labelled = false;
    let mut ok = false;
    let mut finished = false;
    let prefix = format!("test {name} ... ");
    let panic = format!("test {name} - should panic ... ");
    for line in log.lines() {
        if line == "running 1 test" {
            if started {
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
        } else if line == "ok" && labelled && !finished {
            if ok {
                return false;
            }
            ok = true;
        } else if line.starts_with("test result: ") {
            if !ok
                || finished
                || !line.starts_with("test result: ok. 1 passed; 0 failed; 0 ignored; ")
            {
                return false;
            }
            finished = true;
        } else if labelled && !finished && (line == "FAILED" || line.starts_with("ignored")) {
            return false;
        }
    }
    finished
}

pub(super) fn run(suite: Suite, run_dir: Option<PathBuf>) -> AnyhowResult<()> {
    let cases = checked(suite)?;
    let Some(directory) = run_dir else {
        println!("{}", serde_json::to_string(&cases)?);
        return Ok(());
    };
    let directory = directory.canonicalize()?;
    let targets: Vec<Target> =
        serde_json::from_reader(File::open(directory.join("bindings.json"))?)?;
    let paths = artifacts(&directory, &targets)?;
    let mut inventory = BTreeMap::new();
    for t in &targets {
        let key = (t.package.clone(), t.target.clone());
        ensure!(
            cases
                .iter()
                .any(|c| c.package == t.package && c.target == t.target),
            "Unexpected test target"
        );
        let path = paths.get(&key).context("Missing bound artifact")?;
        let sha = digest(path)?;
        let (state, listing) = invoke(
            t,
            path,
            &["--list", "--format", "terse"],
            &directory.join(format!("list-{}-{}", t.package, t.target)),
        )?;
        let mut names = BTreeSet::new();
        for name in listing.lines().filter_map(|s| s.strip_suffix(": test")) {
            ensure!(names.insert(name.to_string()), "Repeated libtest name");
        }
        ensure!(
            state == "PASSED" && !names.is_empty(),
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
                target,
                path,
                &[case.name, "--exact", "--test-threads=1"],
                &directory.join(format!("case-{}", case.id)),
            )?;
            if result == "PASSED" && !passed(&log, case.name) {
                "NO_PASS"
            } else {
                result
            }
        } else {
            "MISSING"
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
    println!("{}", serde_json::to_string(&outcomes)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{checked, passed, test_declarations, Suite};
    use anyhow::Result as AnyhowResult;
    use std::collections::BTreeSet;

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
        let mut system = BTreeSet::new();
        for (suite, count) in [
            (Suite::Foundation, 55),
            (Suite::Lifecycle, 68),
            (Suite::Collection, 57),
            (Suite::Delivery, 52),
        ] {
            let rows = checked(suite)?;
            assert_eq!(rows.len(), count);
            system.extend(rows.iter().map(|row| (row.package, row.target, row.name)));
        }
        assert_eq!(system.len(), 215);
        assert_eq!(checked(Suite::Contracts)?.len(), 107);
        assert_eq!(checked(Suite::Schema)?.len(), 9);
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
