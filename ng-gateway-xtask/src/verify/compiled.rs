//! Reconstruct the portable compiler inventory from current Cargo declarations.
use super::{
    abi::digest,
    benchmarks::BENCH,
    cargo,
    evidence::{read_json, valid_hash},
    execution::RunContext,
    libtest,
    profiles::{self, Domain},
    release::capture::ReleaseSet,
};
use crate::{
    architecture::workspace::{Target, Workspace},
    build_artifacts::is_sha256,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path},
};

fn fingerprint(value: &Value) -> AnyhowResult<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}

/// The original Release event stream is separate from the HIR-selected owner claims.
pub(super) fn capture(root: &Path, release: &ReleaseSet, run: &RunContext) -> AnyhowResult<Value> {
    let dir = &release.directory;
    let events = dir.join("cargo-artifacts.stdout");
    let actual = cargo::events(&events)?;
    let metadata: Value = read_json(&dir.join("cargo-metadata.stdout"))?;
    let mut packages = BTreeMap::new();
    for row in metadata["packages"]
        .as_array()
        .context("Missing Cargo declarations")?
    {
        ensure!(
            packages
                .insert(row["id"].as_str().context("Missing package ID")?, row)
                .is_none(),
            "Repeated package"
        );
    }
    let mut inventory = BTreeMap::new();
    let mut binaries = BTreeMap::new();
    let mut selected = BTreeMap::new();
    for row in actual.iter().filter(|r| {
        r["reason"] == "compiler-artifact"
            && r["profile"]["test"] == true
            && r["executable"].is_string()
    }) {
        let package = packages
            .get(
                row["package_id"]
                    .as_str()
                    .context("Missing compiled package")?,
            )
            .context("Undeclared test unit")?;
        let target = &row["target"];
        let name = Path::new(
            target["src_path"]
                .as_str()
                .context("Missing compiled source")?,
        )
        .strip_prefix(root)?;
        let executable = Path::new(row["executable"].as_str().context("Missing executable")?);
        ensure!(
            row["manifest_path"] == package["manifest_path"]
                && executable.parent()
                    == Some(release.roots.intermediates.join("release/deps").as_path())
                && executable.canonicalize()? == executable
                && row["profile"]["opt_level"] == "s"
                && row["profile"]["debug_assertions"] == false,
            "Conflicting compiler context"
        );
        let sha = digest(executable)?;
        ensure!(
            selected
                .insert(
                    executable.to_owned(),
                    libtest::Binary {
                        unit: name.to_str().context("Nonportable test path")?.to_owned(),
                        sha256: sha.clone(),
                        proc_macro: target["kind"] == json!(["proc-macro"]),
                    }
                )
                .is_none(),
            "Ambiguous Release executable"
        );
        let entry = json!({"package":package["name"],"name":target["name"],"kind":target["kind"],
            "features":row["features"],"artifact_sha256":sha});
        ensure!(
            binaries.insert(executable.to_owned(), sha).is_none()
                && inventory.insert(name, entry).is_none(),
            "Repeated compiled test unit"
        );
    }
    release.verify(&binaries)?;
    let terminal: Value = read_json(&dir.join("workspace-tests.json"))?;
    let start = terminal["test_stdout_start_bytes"]
        .as_u64()
        .context("No terminal offset")?;
    let (tests, observations) = libtest::capture(root, dir, run, &selected, start)?;
    let output = dir.join("cargo-test.stdout");
    let errors = dir.join("cargo-test.stderr");
    let process: Value = read_json(&dir.join("cargo-terminal.json"))?;
    ensure!(
        process["log"]["sha256"] == digest(&output)?
            && process["log"]["bytes"] == output.metadata()?.len()
            && process["stderr"]["sha256"] == digest(&errors)?
            && terminal["cargo_terminal_sha256"] == digest(&dir.join("cargo-terminal.json"))?,
        "Substituted Release test output, launch order or terminal"
    );
    let index = json!(inventory);
    let compiled = json!({"units":index,"units_sha256":fingerprint(&index)?,"cargo_events_sha256":digest(&events)?,
        "terminal_sha256":terminal["cargo_terminal_sha256"],"workspace_tests_sha256":digest(&dir.join("workspace-tests.json"))?,
        "test_stdout_start_bytes":start,"stdout_bytes":process["log"]["bytes"],"stdout_sha256":process["log"]["sha256"],
        "stderr_sha256":process["stderr"]["sha256"],"suites":observations});
    Ok(json!({"totals":tests,"build":compiled}))
}

struct Declaration<'a> {
    manifest: &'a Path,
    package: &'a str,
    target: &'a Target,
    first_party: bool,
    features: &'a BTreeMap<String, Vec<String>>,
}

impl Declaration<'_> {
    fn matches(&self, case: &Value) -> bool {
        case["package"] == self.package
            && case["name"] == self.target.name
            && case["kind"] == json!(self.target.kind)
            && case["features"].as_array().is_some_and(|names| {
                names
                    .iter()
                    .all(|n| n.as_str().is_some_and(|s| self.features.contains_key(s)))
                    && names
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<BTreeSet<_>>()
                        .len()
                        == names.len()
            })
    }

    fn id(&self) -> String {
        let role = if self
            .target
            .kind
            .iter()
            .any(|k| matches!(k.as_str(), "test" | "bin" | "example" | "bench"))
        {
            self.target.name.as_str()
        } else {
            "lib"
        };
        format!("{}/{role}", self.package)
    }
}

fn release_graph(release: &Value, registry: &BTreeMap<&Path, Declaration<'_>>) -> AnyhowResult<()> {
    let facts = &release["compiled"];
    let units = facts["units"]
        .as_object()
        .context("No compiled Cargo test evidence")?;
    // Reconstruct the exact compact workspace record from separately verified
    // source, launch and terminal fields, independently of the original writer.
    let test_record = json!({"schema_version":1,"source_sha256":release["source_sha256"],
        "cargo_terminal_sha256":facts["terminal_sha256"],"build_finished_success":true,
        "test_stdout_start_bytes":facts["test_stdout_start_bytes"],
        "command_state":release["state"],"command_exit_code":release["exit_code"]});
    ensure!(
        facts["workspace_tests_sha256"] == fingerprint(&test_record)?,
        "Workspace test record differs from the command or source"
    );
    ensure!(
        facts["cargo_events_sha256"] == release["cargo_events_sha256"]
            && valid_hash(&facts["terminal_sha256"])
            && facts["units_sha256"] == fingerprint(&facts["units"])?,
        "Unbound compiler event selection"
    );
    let mut current = BTreeMap::new();
    let mut tests = BTreeMap::new();
    let mut doctests = BTreeSet::new();
    for (path, declaration) in registry.iter().filter(|(_, v)| v.package != BENCH) {
        if declaration.target.doctest {
            ensure!(
                doctests.insert(declaration.target.name.replace('-', "_")),
                "Ambiguous documentation target"
            );
        }
        if !declaration.target.test {
            continue;
        }
        let entry = units
            .get(path.to_str().context("Invalid source path")?)
            .with_context(|| format!("No compiler event for {}", path.display()))?;
        ensure!(
            declaration.matches(entry)
                && entry["features"]
                    .as_array()
                    .is_some_and(|items| items.len() == declaration.features.len())
                && valid_hash(&entry["artifact_sha256"]),
            "Wrong data for compiled {}",
            path.display()
        );
        ensure!(
            tests
                .insert(
                    path.to_str().context("Invalid source path")?.to_owned(),
                    entry["artifact_sha256"]
                        .as_str()
                        .context("Missing executable hash")?
                        .to_owned()
                )
                .is_none(),
            "Duplicate executable source"
        );
        if declaration.first_party {
            ensure!(
                current
                    .insert(declaration.id(), &entry["artifact_sha256"])
                    .is_none(),
                "Duplicate compiled first-party key"
            );
        }
    }
    ensure!(
        units.len() == tests.len()
            && release["units"] == json!(current)
            && valid_hash(&facts["stdout_sha256"])
            && valid_hash(&facts["stderr_sha256"]),
        "Unknown, missing or substituted Release unit"
    );
    libtest::verify(
        &release["tests"],
        &facts["suites"],
        facts["test_stdout_start_bytes"]
            .as_u64()
            .context("No compiler prefix")?,
        facts["stdout_bytes"]
            .as_u64()
            .context("Missing original output length")?,
        tests,
        doctests,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompilerAudit<'a> {
    compiler: &'a str,
    events_sha256: &'a str,
    matches_sha256: &'a str,
    lint_registry_sha256: &'a str,
    matched: usize,
    fresh_without_current_invocation: usize,
}

impl CompilerAudit<'_> {
    fn verify(&self, compiler: &str, events: &Value) -> AnyhowResult<()> {
        ensure!(
            self.compiler == compiler
                && self.matched > 0
                && is_sha256(self.lint_registry_sha256)
                && is_sha256(self.matches_sha256)
                && is_sha256(self.events_sha256)
                && events == self.events_sha256,
            "Missing or different {compiler} audit evidence"
        );
        Ok(())
    }
}

/// A dependency can appear in more than one profile. Match its actual role
/// before counting either an ordinary or a test compilation.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClippyContext<'a> {
    manifest: &'a Path,
    source: &'a Path,
    package: &'a str,
    name: &'a str,
    #[serde(borrow)]
    kind: Vec<&'a str>,
    #[serde(borrow)]
    features: Vec<&'a str>,
    domain: profiles::Domain,
    test: bool,
    fresh: bool,
    dep_info_sha256: &'a str,
}

/// Resolve unconditional workspace build dependencies from their declared package paths.
/// Host products are additional to the metadata emitted when linting the same source.
fn linked_libraries(workspace: &Workspace) -> AnyhowResult<BTreeSet<&str>> {
    let mut packages = BTreeMap::new();
    for member in workspace.first_party() {
        let dir = member
            .manifest_path
            .parent()
            .context("Missing package directory")?;
        ensure!(
            packages.insert(dir, member).is_none(),
            "Duplicate workspace package directory"
        );
    }
    let mut linked = BTreeSet::new();
    let mut work = Vec::new();
    for member in workspace.first_party() {
        work.push((member, false));
    }
    while let Some((member, host)) = work.pop() {
        for dependency in &member.dependencies {
            if dependency.optional
                || dependency.target.is_some()
                || (host && dependency.kind.as_deref() == Some("dev"))
            {
                continue;
            }
            let Some(target) = dependency
                .path
                .as_deref()
                .and_then(|p| packages.get(p))
                .copied()
            else {
                continue;
            };
            if !host
                && dependency.kind.as_deref() != Some("build")
                && !target
                    .targets
                    .iter()
                    .any(|t| t.kind.iter().any(|k| k == "proc-macro"))
            {
                continue;
            }
            if linked.insert(target.name.as_str()) {
                work.push((target, true));
            }
        }
    }
    Ok(linked)
}

fn clippy_graph(
    report: &Value,
    registry: &BTreeMap<&Path, Declaration<'_>>,
    expected_registry: &str,
    linked: &BTreeSet<&str>,
) -> AnyhowResult<()> {
    let audit = CompilerAudit::deserialize(&report["compiler_audit"])?;
    ensure!(
        audit.lint_registry_sha256 == expected_registry,
        "Different Release and Clippy lint registries"
    );
    for selection in profiles::SELECTIONS {
        let name = selection.name();
        let profile = &report["profiles"][name];
        let units = profile["contexts"]
            .as_object()
            .context("No strict compiler contexts")?;
        ensure!(
            !units.is_empty()
                && profile["units"] == units.len()
                && profile["command_sha256"] == fingerprint(&json!(selection.command()))?
                && valid_hash(&profile["events_sha256"]),
            "Clippy command or actual unit count changed for {name}"
        );
        let mut required = BTreeSet::new();
        let mut roots = 0usize;
        for (source, owner) in registry
            .iter()
            .filter(|(_, owner)| owner.first_party && selection.selects(owner.package))
        {
            roots += 1;
            let kinds = &owner.target.kind;
            if kinds.iter().any(|k| k == "custom-build") {
                required.insert((*source, Domain::Host, false));
            } else if !kinds.iter().any(|k| matches!(k.as_str(), "test" | "bench")) {
                required.insert((*source, Domain::Target, false));
                if kinds
                    .iter()
                    .any(|k| matches!(k.as_str(), "lib" | "rlib" | "proc-macro"))
                    && linked.contains(owner.package)
                {
                    required.insert((*source, Domain::Host, false));
                }
            }
            if owner.target.test || owner.target.kind.iter().any(|k| k == "bench") {
                required.insert((*source, Domain::Target, true));
            }
        }
        let mut seen = BTreeSet::new();
        let mut fresh = 0usize;
        let mut compiled = false;
        for (dep, row) in units {
            let file = Path::new(dep);
            let unit = ClippyContext::deserialize(row)?;
            let owner = registry
                .get(unit.source)
                .context("Foreign Clippy compilation root")?;
            let kinds = &owner.target.kind;
            let domain_allowed = match unit.domain {
                Domain::Target => !kinds.iter().any(|k| k == "custom-build"),
                Domain::Host => {
                    !unit.test
                        && kinds.iter().any(|k| {
                            k == "custom-build"
                                || (matches!(k.as_str(), "lib" | "rlib" | "proc-macro")
                                    && linked.contains(owner.package))
                        })
                }
            };
            let features = unit.features.iter().copied().collect::<BTreeSet<_>>();
            ensure!(
                owner.first_party
                    && owner.manifest == unit.manifest
                    && owner.package == unit.package
                    && unit.name == owner.target.name
                    && unit.kind == owner.target.kind
                    && domain_allowed
                    && (!unit.test
                        || owner.target.test
                        || owner.target.kind.iter().any(|k| k == "bench"))
                    && features.len() == unit.features.len()
                    && features.iter().all(|&f| owner.features.contains_key(f))
                    && !file.as_os_str().is_empty()
                    && file
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
                    && file.extension().is_some_and(|ext| ext == "d")
                    && is_sha256(unit.dep_info_sha256)
                    && seen.insert((unit.source, unit.domain, unit.test, features)),
                "Invalid or repeated strict compiler context at {dep}"
            );
            fresh += usize::from(unit.fresh);
            if selection.selects(unit.package) {
                if let Some(driver) = selection.driver() {
                    ensure!(unit.features == [driver], "Wrong driver graph in {name}");
                } else if selection == profiles::Selection::AllFeatures {
                    ensure!(
                        unit.features.len() == owner.features.len(),
                        "Missing features for {dep}"
                    );
                } else if owner.features.contains_key("default") {
                    ensure!(
                        unit.features.contains(&"default"),
                        "Default feature missing for {dep}"
                    );
                }
                required.remove(&(unit.source, unit.domain, unit.test));
                compiled |= !unit.fresh;
            }
        }
        ensure!(
            compiled && roots > 0 && profile["roots"] == roots && required.is_empty(),
            "No current invocation or missing Clippy context in {name}: {:?}",
            required.first()
        );
        if selection == profiles::Selection::AllFeatures {
            audit.verify("clippy-driver", &profile["events_sha256"])?;
            ensure!(
                audit.matched == units.len() - fresh
                    && audit.fresh_without_current_invocation == fresh,
                "Clippy receipts do not match the fresh and compiled units"
            );
        }
    }
    Ok(())
}

pub(super) fn verify(root: &Path, report: &Value) -> AnyhowResult<()> {
    let workspace = Workspace::load(root)?;
    let mut owners = BTreeMap::new();
    for package in workspace.members() {
        let first_party = !package
            .manifest_path
            .strip_prefix(root)?
            .starts_with("third-party");
        for target in &package.targets {
            let relative = target.src_path.strip_prefix(root)?;
            ensure!(
                owners
                    .insert(
                        relative,
                        Declaration {
                            manifest: package.manifest_path.strip_prefix(root)?,
                            package: &package.name,
                            target,
                            first_party,
                            features: &package.features,
                        }
                    )
                    .is_none(),
                "Ambiguous Cargo source {}",
                relative.display()
            );
        }
    }
    let release = &report["release"];
    release_graph(release, &owners)?;
    let audit = CompilerAudit::deserialize(&release["compiler_audit"])?;
    audit.verify("rustc", &release["cargo_events_sha256"])?;
    let selected = release["units"]
        .as_object()
        .context("Missing selected Release targets")?
        .len();
    ensure!(
        audit
            .matched
            .checked_add(audit.fresh_without_current_invocation)
            .is_some_and(|n| n >= selected),
        "More Release units than actual compiler artifacts"
    );
    let clippy = &report["cargo_profiles"];
    clippy_graph(
        clippy,
        &owners,
        audit.lint_registry_sha256,
        &linked_libraries(&workspace)?,
    )?;
    // Rebuild the pre-existing profiles.json consumed independently by the
    // architecture gate while Cargo's dep-info files were still available.
    let original = BTreeMap::from([
        ("release_sha256", &release["receipt_sha256"]),
        ("iec_assets", &clippy["iec_assets"]),
        ("profiles", &clippy["profiles"]),
    ]);
    ensure!(
        clippy["iec_assets"]
            .as_object()
            .is_some_and(|m| !m.is_empty()
                && m.values()
                    .all(|item| item["count"].as_u64().is_some_and(|n| n > 0)
                        && valid_hash(&item["depfile_sha256"])))
            && clippy["original_sha256"]
                == hex::encode(Sha256::digest(serde_json::to_vec(&original)?)),
        "Clippy command or dep-info differs from the original compiler record"
    );
    Ok(())
}
