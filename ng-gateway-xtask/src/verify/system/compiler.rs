//! Reconstruct the compiler selection from the checked-out manifests and the registered suite.
use super::live::owner;
use crate::{
    architecture::workspace::Workspace,
    build_artifacts::is_sha256,
    verify::{
        abi::digest,
        cargo::Target as CargoTarget,
        cases::{self, CaseState, Suite},
        evidence::Fingerprint,
        execution::{Interval, ProcessOutcome, LOG_BYTES},
        release::source_hash,
        terminal::TerminalState,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{de::IgnoredAny, Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in crate::verify) struct CompiledUnit {
    name: String,
    kind: Vec<String>,
    features: Vec<String>,
    source: PathBuf,
    manifest: PathBuf,
    pub(super) program: PathBuf,
    pub(super) sha256: String,
}

impl CompiledUnit {
    /// Keep Cargo's original unit, feature selection, and executable together.
    pub(in crate::verify) fn capture(
        root: &Path,
        target: &CargoTarget,
        events: &[Value],
        program: &Path,
    ) -> AnyhowResult<Self> {
        let mut selected = events.iter().filter(|row| {
            row["reason"] == "compiler-artifact"
                && row["package_id"] == target.package_id
                && row["profile"]["test"] == true
                && row["executable"].as_str().map(Path::new) == Some(program)
        });
        let event = selected
            .next()
            .context("Missing selected system executable")?;
        ensure!(
            selected.next().is_none(),
            "Ambiguous system compiler context"
        );
        Ok(Self {
            name: String::deserialize(&target.declaration["name"])?,
            kind: Vec::<String>::deserialize(&target.declaration["kind"])?,
            features: Vec::<String>::deserialize(&event["features"])?,
            source: target.source.strip_prefix(root)?.to_owned(),
            manifest: target.manifest.strip_prefix(root)?.to_owned(),
            program: program.to_owned(),
            sha256: digest(program)?,
        })
    }

    pub(super) fn registered(
        &self,
        root: &Path,
        workspace: &Workspace,
        package: &str,
        target: &str,
        deps: &Path,
    ) -> AnyhowResult<()> {
        let member = workspace
            .first_party()
            .find(|m| m.name == package)
            .context("Unknown declared system package")?;
        let mut declarations = member.targets.iter().filter(|t| {
            t.test
                && if target == "lib" {
                    t.kind.iter().any(|k| {
                        matches!(
                            k.as_str(),
                            "lib" | "rlib" | "cdylib" | "dylib" | "proc-macro" | "staticlib"
                        )
                    })
                } else {
                    t.name == target && t.kind.iter().any(|k| matches!(k.as_str(), "test" | "bin"))
                }
        });
        let declared = declarations
            .next()
            .context("Missing current Cargo declaration")?;
        ensure!(
            declarations.next().is_none()
                && self.source == declared.src_path.strip_prefix(root)?
                && self.manifest == member.manifest_path.strip_prefix(root)?
                && self.name == declared.name
                && self.kind == declared.kind
                && self
                    .features
                    .iter()
                    .all(|name| member.features.contains_key(name))
                && self.features.iter().collect::<BTreeSet<_>>().len() == self.features.len()
                && (!member.features.contains_key("default")
                    || self.features.iter().any(|f| f == "default"))
                && self.program.parent() == Some(deps)
                && is_sha256(&self.sha256),
            "Foreign system compiler unit, feature or ownership"
        );
        Ok(())
    }
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Executable<'a> {
    #[serde(borrow)]
    path: &'a Path,
    #[serde(borrow)]
    sha256: Fingerprint<'a>,
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct External<'a> {
    #[serde(borrow)]
    ui_store: &'a Path,
    #[serde(borrow)]
    ui_tree: Fingerprint<'a>,
    #[serde(borrow)]
    validator: Executable<'a>,
    #[serde(borrow)]
    modbus_peer: Executable<'a>,
    #[serde(borrow)]
    xsd_validator_sha256: Fingerprint<'a>,
}

// Exact shared Release fields. Build and Receipt are independently decoded:
// neither may fill in a missing field in the other.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Build<'a> {
    scope: &'a str,
    #[serde(borrow)]
    receipt_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    artifact_target: &'a Path,
    profile: &'a str,
    feature_selection: &'a str,
    toolchain: &'a str,
    #[serde(borrow)]
    cargo_events_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    source_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    cargo_lock_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    verification_inputs_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    source_bindings_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    external_inputs: External<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt<'a> {
    schema_version: u32,
    suite: Suite,
    system_suite: Suite,
    source_scope: &'a str,
    system_programs: BTreeMap<String, CompiledUnit>,
    executables_sha256: BTreeMap<PathBuf, String>,
    #[serde(borrow)]
    native_images_sha256: BTreeMap<&'a str, Fingerprint<'a>>,
    command: Vec<String>,
    root: PathBuf,
    target: PathBuf,
    artifact_target: PathBuf,
    profile: &'a str,
    feature_selection: &'a str,
    toolchain: &'a str,
    #[serde(borrow)]
    cargo_events_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    source_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    cargo_lock_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    verification_inputs_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    source_bindings_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    external_inputs: External<'a>,
    // The bounded original map is verified by the common Release source hash.
    #[serde(rename = "inputs_sha256")]
    _inputs: IgnoredAny,
}

#[derive(Deserialize)]
struct Selected<'a> {
    toolchain: &'a str,
    #[serde(borrow)]
    source_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    verification_inputs_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    source_bindings_sha256: Fingerprint<'a>,
}

#[derive(Deserialize)]
struct CaseResult<'a> {
    id: &'a str,
    name: &'a str,
    package: &'a str,
    target: &'a str,
    source: &'a str,
    state: CaseState,
    process: ProcessOutcome,
    artifact: &'a str,
    #[serde(borrow)]
    artifact_sha256: Fingerprint<'a>,
}

#[derive(Deserialize)]
struct Summary<'a> {
    suite: Suite,
    passed: usize,
    component_passed: usize,
    failed_cases: BTreeMap<&'a str, IgnoredAny>,
    missing_source_scenarios: Vec<&'a str>,
    selected_profile: &'a str,
    feature_selection: &'a str,
    source_scope: &'a str,
    toolchain: &'a str,
    #[serde(borrow)]
    component_cases: BTreeMap<&'a str, CaseResult<'a>>,
    #[serde(borrow)]
    modbus_peer_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    xsd_validator_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    ui_tree: Fingerprint<'a>,
    #[serde(borrow)]
    cargo_lock_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    cargo_events_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    build: Build<'a>,
    #[serde(borrow)]
    compiler_receipt: Receipt<'a>,
    #[serde(borrow)]
    compilation: Invocation<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stream<'a> {
    #[serde(borrow)]
    path: &'a Path,
    bytes: u64,
    #[serde(borrow)]
    sha256: Fingerprint<'a>,
}

#[derive(Deserialize)]
struct Invocation<'a> {
    #[serde(borrow)]
    program: &'a Path,
    #[serde(borrow)]
    cwd: &'a Path,
    #[serde(borrow)]
    target: &'a Path,
    #[serde(borrow)]
    cargo_build_dir: &'a Path,
    argv: Vec<&'a str>,
    #[serde(borrow)]
    log: Stream<'a>,
    #[serde(borrow)]
    stderr: Stream<'a>,
    monotonic_ns: Interval,
    elapsed_seconds: f64,
}

impl Receipt<'_> {
    fn registered(
        &self,
        root: &Path,
        suite: Suite,
        results: &BTreeMap<&str, CaseResult<'_>>,
    ) -> AnyhowResult<()> {
        let cases = cases::checked(suite)?;
        ensure!(
            !cases.is_empty() && results.len() == cases.len(),
            "Unexpected system observation count"
        );
        let mut packages = BTreeSet::new();
        let mut selectors = BTreeSet::new();
        let mut keys = BTreeSet::new();
        let mut paths = BTreeSet::new();
        let workspace = Workspace::load(root)?;
        for case in cases {
            let key = format!("{}/{}", case.package, case.target);
            let unit = self
                .system_programs
                .get(&key)
                .with_context(|| format!("Missing system unit {key}"))?;
            let result = results
                .get(case.id.as_str())
                .with_context(|| format!("Missing system observation {}", case.id))?;
            ensure!(
                result.id == case.id
                    && result.name == case.name
                    && result.package == case.package
                    && result.target == case.target
                    && result.source == case.source
                    && result.state == CaseState::Passed
                    && unit.program.as_os_str() == result.artifact
                    && <&str>::from(result.artifact_sha256) == unit.sha256,
                "Unsuccessful system case or substituted executable for {}",
                case.id
            );
            result
                .process
                .successful_case(result.artifact, &case.id, case.name)?;
            if !keys.insert(key) {
                continue;
            }
            packages.insert(case.package);
            unit.registered(
                root,
                &workspace,
                case.package,
                case.target,
                &self.target.join("release/deps"),
            )?;
            ensure!(
                paths.insert(&unit.program)
                    && self.executables_sha256.get(&unit.program) == Some(&unit.sha256),
                "Substituted system executable for {}",
                case.id
            );
            selectors.insert(if case.target == "lib" {
                ("--lib", "")
            } else if unit.kind == ["bin"] {
                ("--bin", case.target)
            } else {
                ("--test", case.target)
            });
        }
        ensure!(
            !keys.is_empty() && keys.len() == self.system_programs.len(),
            "Unexpected system compiler owner"
        );
        let jobs = self
            .command
            .get(5)
            .map(String::as_str)
            .filter(|n| matches!(*n, "1" | "2"))
            .context("Wrong system compilation budget")?;
        let mut wanted = vec![
            "cargo",
            "test",
            "--locked",
            "--release",
            "-j",
            jobs,
            "--no-run",
            "--message-format=json-render-diagnostics",
        ];
        for name in packages {
            wanted.extend(["-p", name]);
        }
        for (flag, name) in selectors {
            wanted.push(flag);
            if !name.is_empty() {
                wanted.push(name);
            }
        }
        ensure!(
            wanted == self.command,
            "Different full system Cargo invocation"
        );
        Ok(())
    }
}

/// Join every exact process with its compiler unit before admitting live work or a replay.
pub(super) fn compilation(
    root: &Path,
    suite: Suite,
    report: &Value,
    inputs: &Value,
) -> AnyhowResult<()> {
    let (name, _) = owner(suite)?;
    let data =
        Summary::deserialize(report).with_context(|| format!("Invalid {name} compiler receipt"))?;
    ensure!(
        data.suite == suite
            && data.passed == data.component_cases.len()
            && data.component_passed == data.passed
            && data.failed_cases.is_empty()
            && data.missing_source_scenarios.is_empty(),
        "Incomplete {name} cases"
    );
    let expected = Selected::deserialize(inputs).context("Missing trusted system inputs")?;
    let raw = &report["compiler_receipt"];
    let terminal = &report["compilation"];
    let build = &data.build;
    let receipt = &data.compiler_receipt;
    let command = &data.compilation;
    command.monotonic_ns.duration(command.elapsed_seconds)?;
    ensure!(
        TerminalState::read_command(terminal)? == TerminalState::Passed
            && terminal.get("error").is_none()
            && report.get("error").is_none()
            && receipt.root.is_absolute()
            && receipt.target.is_absolute()
            && receipt.artifact_target.is_absolute()
            && receipt.artifact_target != receipt.target
            && command.cwd == receipt.root
            && command.target == receipt.artifact_target
            && command.cargo_build_dir == receipt.target
            && command.argv == receipt.command
            && command.program.is_absolute()
            && command.program.ends_with("cargo")
            && command.log.path.is_absolute()
            && command.log.path.ends_with("cargo-artifacts.stdout")
            && command.stderr.path == command.log.path.with_extension("stderr")
            && (1..=LOG_BYTES).contains(&command.log.bytes)
            && command.stderr.bytes <= LOG_BYTES
            && command.log.sha256 == build.cargo_events_sha256
            && data.cargo_events_sha256 == build.cargo_events_sha256,
        "System compiler or successful execution is missing"
    );
    let manifest = &raw["inputs_sha256"];
    ensure!(
        receipt.system_suite == suite
            && build.scope == "gate_release_build"
            && receipt.schema_version == 1
            && receipt.source_scope == "workspace_rust_and_cargo"
            && receipt.suite == Suite::Foundation
            && data.source_scope == receipt.source_scope
            && receipt.native_images_sha256.is_empty()
            && <&str>::from(build.receipt_sha256)
                == hex::encode(Sha256::digest(serde_json::to_vec(raw)?))
            && receipt.profile == "release"
            && receipt.feature_selection == "default"
            && data.selected_profile == receipt.profile
            && data.feature_selection == receipt.feature_selection
            && source_hash(manifest)? == <&str>::from(expected.source_sha256)
            && Fingerprint::try_from(&manifest["Cargo.lock"])? == data.cargo_lock_sha256
            && data.cargo_lock_sha256 == build.cargo_lock_sha256
            && !expected.toolchain.is_empty()
            && data.toolchain == expected.toolchain
            && build.toolchain == expected.toolchain
            && build.source_sha256 == expected.source_sha256
            && build.verification_inputs_sha256 == expected.verification_inputs_sha256
            && build.source_bindings_sha256 == expected.source_bindings_sha256
            && build.profile == receipt.profile
            && build.source_sha256 == receipt.source_sha256
            && build.verification_inputs_sha256 == receipt.verification_inputs_sha256
            && build.source_bindings_sha256 == receipt.source_bindings_sha256
            && build.cargo_events_sha256 == receipt.cargo_events_sha256
            && build.cargo_lock_sha256 == receipt.cargo_lock_sha256
            && build.feature_selection == receipt.feature_selection
            && build.artifact_target == receipt.artifact_target
            && build.toolchain == receipt.toolchain
            && build.external_inputs == receipt.external_inputs,
        "Substituted system compilation or Release receipt"
    );
    let external = &receipt.external_inputs;
    ensure!(
        external.ui_store.is_absolute()
            && external.validator.path.is_absolute()
            && external.modbus_peer.path.is_absolute()
            && external.validator.path != external.modbus_peer.path
            && data.ui_tree == external.ui_tree
            && data.xsd_validator_sha256 == external.xsd_validator_sha256
            && data.xsd_validator_sha256 == external.validator.sha256
            && data.modbus_peer_sha256 == external.modbus_peer.sha256,
        "Changed system input artifacts"
    );
    receipt.registered(root, suite, &data.component_cases)
}
