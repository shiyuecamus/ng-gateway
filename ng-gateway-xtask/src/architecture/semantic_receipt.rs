//! Bind a prepared default-production semantic report to its live inputs.

use super::{semantic_fixtures, workspace::git_paths};
use crate::verify::{
    evidence::{decode, read_json, valid_hash},
    terminal::TerminalState,
};
use anyhow::{bail, ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{BufReader, ErrorKind as StdErrorKind, Read},
    path::{Component, Path, PathBuf},
    process::Command,
};

const RUST_INPUTS: &[&str] = &[
    "*.rs",
    "*Cargo.toml",
    "*Cargo.lock",
    ".cargo/config",
    ".cargo/config.toml",
    "rust-toolchain.toml",
];
const MAXIMUM_REPORT_BYTES: u64 = 64 * 1024 * 1024;
const QUALIFIER: &str = "ng-gateway-xtask/src/architecture/semantic_fixtures/mod.rs";
const QUALIFIED_RULES: [&str; 17] = [
    "AR002", "AR004", "AR005", "AR006", "AR007", "CT004", "CT005", "FD002", "FD003", "FD004",
    "FD005", "FD006", "FD007", "RS003", "RS004", "RS005", "RS007",
];

#[derive(Clone, Copy, Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(deny_unknown_fields)]
pub(super) struct Span {
    pub(super) start: usize,
    pub(super) end: usize,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Callee {
    Function {
        crate_root: PathBuf,
        definition: String,
    },
    TupleConstructor {
        crate_root: PathBuf,
        definition: String,
    },
    TupleEnumVariant {
        #[serde(rename = "crate_root")]
        _owner: PathBuf,
        #[serde(rename = "definition")]
        _definition: String,
    },
    FunctionPointer,
    Closure,
    CallableTrait,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    source_sha256: BTreeMap<PathBuf, String>,
    semantic_executable_path: PathBuf,
    semantic_executable_sha256: String,
    compiler_run_path: PathBuf,
    compiler_run_sha256: String,
    source_manifest_path: PathBuf,
    source_manifest_sha256: String,
    report: SemanticReport<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SourceManifest {
    suite: String,
    source_scope: String,
    pub(super) inputs_sha256: BTreeMap<PathBuf, Option<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SemanticReport<Query> {
    #[serde(deserialize_with = "Option::deserialize")]
    target: Option<String>,
    features: Vec<String>,
    no_default_features: bool,
    all_targets: bool,
    test_cfg: bool,
    files: Vec<CrateReport<Query>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CrateReport<Query> {
    pub(super) file: PathBuf,
    pub(super) results: Vec<Query>,
}

pub(super) struct Receipt<Query> {
    pub(super) sha256: String,
    pub(super) sources: BTreeSet<PathBuf>,
    pub(super) files: Vec<CrateReport<Query>>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Identity {
    pub(super) compiler_run_sha256: String,
    semantic_executable_sha256: String,
    source_manifest_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QualificationTerminal {
    schema_version: u8,
    owner: String,
    identity: Identity,
    cwd: PathBuf,
    release: PathBuf,
    release_sha256: String,
    state: TerminalState,
    qualifications_sha256: String,
    sdk_use_sites_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FixtureQualifications {
    schema_version: u8,
    rules: Vec<String>,
    cases: Value,
}

impl Identity {
    pub(super) fn executable_sha256(&self) -> &str {
        &self.semantic_executable_sha256
    }
}

struct Run {
    path: PathBuf,
    executable: PathBuf,
    manifest_path: PathBuf,
    identity: Identity,
    manifest: SourceManifest,
    files: BTreeMap<PathBuf, Vec<Value>>,
}

/// Verify all attached semantic scopes against a single actual inference output.
pub(super) struct Assembly {
    directory: Option<PathBuf>,
    run: Option<Run>,
    missing_scopes: Vec<&'static str>,
    mode: CompilationMode,
}

enum CompilationMode {
    Default,
    WorkspaceTests(Vec<String>),
    Measurement(Identity),
}

impl<Query: DeserializeOwned> Receipt<Query> {
    /// Verify the locked source and compilation mode before using resolved policy facts.
    pub(super) fn read(
        root: &Path,
        scope: &'static str,
        assembly: &mut Assembly,
    ) -> AnyhowResult<Option<Self>> {
        Self::read_scope(root, scope, assembly, true)
    }

    /// Bind supplementary facts without adding an absent report to the required scopes.
    pub(super) fn read_optional(
        root: &Path,
        scope: &'static str,
        assembly: &mut Assembly,
    ) -> AnyhowResult<Option<Self>> {
        Self::read_scope(root, scope, assembly, false)
    }

    fn read_scope(
        root: &Path,
        scope: &'static str,
        assembly: &mut Assembly,
        required: bool,
    ) -> AnyhowResult<Option<Self>> {
        let scope_path = assembly
            .directory
            .as_ref()
            .map(|directory| directory.join(scope));
        let path = match scope_path {
            Some(path) if path.try_exists()? => path,
            _ => {
                if required {
                    assembly.missing_scopes.push(scope);
                }
                return Ok(None);
            }
        };
        let path = path.canonicalize()?;
        ensure!(
            path.starts_with(root) && path.is_file(),
            "Semantic report escaped the project"
        );
        ensure!(
            path.metadata()?.len() <= MAXIMUM_REPORT_BYTES,
            "Semantic report exceeds the read limit"
        );
        let bytes = fs::read(path)?;
        let envelope: Envelope =
            decode(bytes.as_slice()).context("Read the compiled semantic evidence")?;
        let report = &envelope.report;
        report.require_context(&assembly.mode)?;
        ensure!(
            !report.files.is_empty(),
            "Semantic report has zero compiled files"
        );
        assembly.bind(root, &envelope)?;
        let sources: BTreeSet<_> = envelope.source_sha256.keys().cloned().collect();
        let receipt = Self {
            sha256: hex::encode(Sha256::digest(bytes)),
            sources,
            files: envelope
                .report
                .files
                .into_iter()
                .map(|f| {
                    let results = f
                        .results
                        .into_iter()
                        .map(serde_json::from_value)
                        .collect::<Result<Vec<_>, _>>()
                        .with_context(|| format!("Decode {scope} for {}", f.file.display()))?;
                    Ok(CrateReport {
                        file: f.file,
                        results,
                    })
                })
                .collect::<AnyhowResult<Vec<_>>>()?,
        };
        for required in [
            "Cargo.lock",
            "rust-toolchain.toml",
            "ng-gateway-xtask/semantic/src/main.rs",
        ] {
            receipt.require_source(Path::new(required))?;
        }
        let mut files = BTreeSet::new();
        for file in &receipt.files {
            receipt.require_source(&file.file)?;
            ensure!(
                !file.results.is_empty() && files.insert(&file.file),
                "Semantic report omits or repeats queries for {}",
                file.file.display()
            );
        }
        Ok(Some(receipt))
    }

    pub(super) fn require_source(&self, relative: &Path) -> AnyhowResult<()> {
        ensure!(
            self.sources.contains(relative),
            "Unbound semantic source: {}",
            relative.display()
        );
        Ok(())
    }
}

impl<Query> SemanticReport<Query> {
    fn require_context(&self, mode: &CompilationMode) -> AnyhowResult<()> {
        let matches = match mode {
            CompilationMode::Default | CompilationMode::Measurement(_) => {
                self.features.is_empty() && !self.all_targets && !self.test_cfg
            }
            CompilationMode::WorkspaceTests(features) => {
                &self.features == features && self.all_targets && self.test_cfg
            }
        };
        ensure!(
            self.target.is_none() && !self.no_default_features && matches,
            "Semantic evidence has a different compilation context"
        );
        Ok(())
    }
}

impl SourceManifest {
    pub(super) fn verify(&self, root: &Path) -> AnyhowResult<()> {
        ensure!(
            self.suite == "foundation" && self.source_scope == "workspace_rust_and_cargo",
            "Unexpected semantic source manifest"
        );
        for name in [
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            ".cargo/config.toml",
        ] {
            ensure!(
                self.inputs_sha256
                    .get(Path::new(name))
                    .is_some_and(Option::is_some),
                "Semantic source manifest lacks required input: {name}"
            );
        }
        let paths = git_paths(root, RUST_INPUTS)?;
        ensure!(!paths.is_empty(), "Semantic compile inventory is empty");
        if let Some(added) = paths
            .iter()
            .find(|path| !self.inputs_sha256.contains_key(*path))
        {
            bail!("Semantic compile inventory changed: {}", added.display());
        }
        for (relative, expected) in &self.inputs_sha256 {
            ensure!(
                !relative.as_os_str().is_empty()
                    && relative
                        .components()
                        .all(|part| matches!(part, Component::Normal(_))),
                "Invalid semantic compile input: {}",
                relative.display()
            );
            if let Some(expected) = expected {
                let source = checked_path(root, relative)?;
                ensure!(
                    digest(&source)? == *expected,
                    "Stale semantic compile source: {}",
                    relative.display()
                );
            } else {
                match root.join(relative).symlink_metadata() {
                    Err(error) if error.kind() == StdErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("Read retired semantic input {}", relative.display())
                        })
                    }
                    Ok(_) => bail!(
                        "Retired semantic compile source exists: {}",
                        relative.display()
                    ),
                }
            }
        }
        Ok(())
    }
}

impl Assembly {
    pub(super) fn discover(root: &Path, evidence: Option<&Path>) -> AnyhowResult<Self> {
        let directory = evidence
            .map(|path| {
                ensure!(
                    path.is_absolute() && path.canonicalize()? == path,
                    "Redirected semantic evidence"
                );
                let path = path.to_path_buf();
                ensure!(
                    path.starts_with(root) && path.is_dir(),
                    "Semantic evidence directory escaped the project"
                );
                Ok::<_, AnyhowError>(path)
            })
            .transpose()?;
        Ok(Self {
            directory,
            run: None,
            missing_scopes: Vec::new(),
            mode: CompilationMode::Default,
        })
    }

    /// Bind optional layout reports to the verified features of the current Cargo test units.
    pub(super) fn for_test_layout(
        root: &Path,
        directory: &Path,
        features: Vec<String>,
    ) -> AnyhowResult<Self> {
        ensure!(
            directory.starts_with(root)
                && directory.canonicalize()? == directory
                && directory.is_dir()
                && !features.is_empty(),
            "Invalid workspace test layout context"
        );
        Ok(Self {
            directory: Some(directory.into()),
            run: None,
            missing_scopes: Vec::new(),
            mode: CompilationMode::WorkspaceTests(features),
        })
    }

    /// Measurement uses the default Cargo features but a distinct compiler process and cfg.
    pub(super) fn for_measurement(
        root: &Path,
        directory: &Path,
        expected: Identity,
    ) -> AnyhowResult<Self> {
        let mut assembly = Self::discover(root, Some(directory))?;
        assembly.mode = CompilationMode::Measurement(expected);
        Ok(assembly)
    }

    fn bind(&mut self, root: &Path, envelope: &Envelope) -> AnyhowResult<()> {
        let path = checked_path(root, &envelope.compiler_run_path)?;
        let executable = checked_path(root, &envelope.semantic_executable_path)?;
        let manifest_path = checked_path(root, &envelope.source_manifest_path)?;
        let identity = Identity {
            compiler_run_sha256: envelope.compiler_run_sha256.clone(),
            semantic_executable_sha256: envelope.semantic_executable_sha256.clone(),
            source_manifest_sha256: envelope.source_manifest_sha256.clone(),
        };
        if let CompilationMode::Measurement(expected) = &self.mode {
            ensure!(
                expected == &identity,
                "Measurement layout came from another compiler run"
            );
        }
        if let Some(prior) = &self.run {
            ensure!(
                prior.path == path
                    && prior.executable == executable
                    && prior.manifest_path == manifest_path
                    && prior.identity == identity,
                "Semantic scopes contain different compilation runs"
            );
        } else {
            ensure!(
                path.metadata()?.len() <= MAXIMUM_REPORT_BYTES,
                "Compiled inference output exceeds the read limit"
            );
            ensure!(
                manifest_path.metadata()?.len() <= MAXIMUM_REPORT_BYTES,
                "Semantic source manifest exceeds the read limit"
            );
            let raw = fs::read(&path)?;
            let raw_manifest = fs::read(&manifest_path)?;
            ensure!(
                hex::encode(Sha256::digest(&raw)) == identity.compiler_run_sha256
                    && digest(&executable)? == identity.semantic_executable_sha256
                    && hex::encode(Sha256::digest(&raw_manifest))
                        == identity.source_manifest_sha256,
                "Semantic compiler, inference output or source manifest changed"
            );
            let manifest: SourceManifest = decode(raw_manifest.as_slice())?;
            manifest.verify(root)?;
            let output: SemanticReport<Value> = decode(raw.as_slice())?;
            output.require_context(&self.mode)?;
            let mut files = BTreeMap::new();
            for file in output.files {
                ensure!(
                    !file.results.is_empty() && files.insert(file.file, file.results).is_none(),
                    "Compiled inference output has an empty or repeated file"
                );
            }
            self.run = Some(Run {
                path,
                executable,
                manifest_path,
                identity,
                manifest,
                files,
            });
        }
        let run = self
            .run
            .as_ref()
            .context("Semantic compilation run is unavailable")?;
        for file in &envelope.report.files {
            let available = run
                .files
                .get(&file.file)
                .context("Semantic scope contains a file outside the captured compilation")?;
            ensure!(
                !file.results.is_empty()
                    && available
                        .windows(file.results.len())
                        .any(|items| items == file.results),
                "Missing, reordered or duplicated semantic observations for {}",
                file.file.display()
            );
        }
        for (relative, expected) in &envelope.source_sha256 {
            ensure!(
                run.manifest
                    .inputs_sha256
                    .get(relative)
                    .and_then(Option::as_ref)
                    == Some(expected),
                "Semantic scope differs from its source manifest: {}",
                relative.display()
            );
        }
        Ok(())
    }

    pub(super) fn identity(&self) -> Option<Identity> {
        self.run.as_ref().map(|run| run.identity.clone())
    }

    pub(super) fn missing_scopes(&self) -> &[&'static str] {
        &self.missing_scopes
    }

    /// Verify independent compiler fixtures from this exact analyzer and source run.
    pub(super) fn qualified_fixture_rules(&self, root: &Path) -> AnyhowResult<BTreeSet<String>> {
        let (Some(directory), Some(run)) = (&self.directory, &self.run) else {
            return Ok(BTreeSet::new());
        };
        let relative = directory.strip_prefix(root)?;
        let name = relative.join("rule-qualification-terminal.json");
        match root.join(&name).symlink_metadata() {
            Err(error) if error.kind() == StdErrorKind::NotFound => return Ok(BTreeSet::new()),
            metadata => {
                metadata?;
            }
        }
        let path = checked_path(root, &name)?;
        ensure!(
            path.metadata()?.len() <= MAXIMUM_REPORT_BYTES,
            "Fixture terminal exceeds its read limit"
        );
        let terminal: QualificationTerminal = read_json(&path)?;
        let output = checked_path(root, &relative.join("rule-qualifications.json"))?;
        let sdk = checked_path(root, &relative.join("sdk-use-sites/terminal.json"))?;
        let release = checked_path(root, &terminal.release.join("build-receipt.json"))?;
        ensure!(
            terminal.schema_version == 2
                && terminal.owner == "architecture::semantic_fixtures::qualify"
                && terminal.identity == run.identity
                && terminal.cwd == root
                && terminal.state == TerminalState::Passed
                && [
                    QUALIFIER,
                    "ng-gateway-xtask/src/architecture/semantic_capture/mod.rs",
                    "ng-gateway-xtask/src/architecture/semantic_fixtures/staged/mod.rs",
                    "ng-gateway-xtask/src/sdk/staging.rs"
                ]
                .iter()
                .all(|file| self.contains_source(Path::new(file)))
                && digest(&release)? == terminal.release_sha256
                && digest(&sdk)? == terminal.sdk_use_sites_sha256
                && digest(&output)? == terminal.qualifications_sha256,
            "Compiler fixtures used another source, analyzer, release or suite"
        );
        let manifest: Value = read_json(&release)?;
        let proof: Value = read_json(&sdk)?;
        ensure!(
            manifest["inputs_sha256"] == serde_json::to_value(&run.manifest.inputs_sha256)?
                && proof["schema_version"] == 2
                && proof["release_sha256"] == terminal.release_sha256
                && proof["archives_sha256"] == manifest["portable_budget"]["archives_sha256"]
                && proof["archives_sha256"]
                    .as_object()
                    .is_some_and(|v| v.len() == 4 && v.values().all(valid_hash))
                && proof["registry"]["exit_code"] == 0
                && proof["registry"]["transfers"]["active"] == 0
                && proof["registry"]["transfers"]["abandoned"] == 0
                && proof["consumers"].as_object().is_some_and(|m| m.len() == 3),
            "Unverified SDK archive or registry exchange"
        );
        for role in ["budget", "northward", "southward"] {
            let consumer = &proof["consumers"][role];
            ensure!(
                consumer["cargo_check_exit"] == 0
                    && [
                        "cargo_check_stdout_sha256",
                        "cargo_check_stderr_sha256",
                        "cargo_lock_sha256"
                    ]
                    .iter()
                    .all(|&key| valid_hash(&consumer[key]))
                    && consumer["modes"].as_object().is_some_and(|m| m.len() == 2)
                    && ["default", "test"].iter().all(|&mode| {
                        let result = &consumer["modes"][mode];
                        result["inspected_paths"].as_u64().is_some_and(|n| n > 0)
                            && valid_hash(&result["report_sha256"])
                    }),
                "Missing staged SDK use-site evidence for {role}"
            );
            for name in ["Cargo.toml", "src/lib.rs"] {
                let source = format!(
                    "ng-gateway-xtask/tests/fixtures/policy/AR005/sdk_installation/{role}/{name}"
                );
                ensure!(
                    valid_hash(&consumer["inputs_sha256"][name])
                        && consumer["inputs_sha256"][name] == manifest["inputs_sha256"][&source],
                    "Unbound consumer {source}"
                );
            }
        }
        let results: FixtureQualifications = read_json(&output)?;
        let rules: BTreeSet<_> = results.rules.iter().map(String::as_str).collect();
        ensure!(
            results.schema_version == 2
                && semantic_fixtures::complete(&results.cases)
                && results.rules.len() == rules.len()
                && rules == BTreeSet::from(QUALIFIED_RULES),
            "Unexpected independent compiler rule fixtures"
        );
        Ok(results.rules.into_iter().collect())
    }

    /// Check a present source in the full, already verified manifest of the selected run.
    pub(super) fn contains_source(&self, relative: &Path) -> bool {
        self.run
            .as_ref()
            .and_then(|run| run.manifest.inputs_sha256.get(relative))
            .is_some_and(Option::is_some)
    }

    /// Check the inputs again after the authored and compiled analysis has completed.
    pub(super) fn verify_current(&self, root: &Path) -> AnyhowResult<()> {
        ensure!(
            self.directory.is_none() || self.run.is_some(),
            "Semantic evidence directory contains zero eligible reports"
        );
        if let Some(run) = &self.run {
            ensure!(
                digest(&run.path)? == run.identity.compiler_run_sha256
                    && digest(&run.executable)? == run.identity.semantic_executable_sha256
                    && digest(&run.manifest_path)? == run.identity.source_manifest_sha256,
                "Semantic compiler, inference output or source manifest changed during inspection"
            );
            run.manifest.verify(root)?;
        }
        Ok(())
    }
}

/// Locate the selected workspace toolchain's standard library definitions.
pub(super) fn standard_library_source(root: &Path) -> AnyhowResult<PathBuf> {
    let output = Command::new("rustc")
        .args(["--print", "sysroot"])
        .current_dir(root)
        .output()
        .context("Identify the selected Rust sysroot")?;
    ensure!(
        output.status.success(),
        "Could not identify the selected Rust sysroot"
    );
    let value = String::from_utf8(output.stdout)?;
    let sysroot = Path::new(value.trim());
    ensure!(
        sysroot.is_absolute(),
        "Compiler sysroot is not an absolute path"
    );
    sysroot
        .join("lib/rustlib/src/rust/library")
        .canonicalize()
        .context("Resolve the standard library source in the selected Rust sysroot")
}

pub(super) fn checked_path(root: &Path, relative: &Path) -> AnyhowResult<PathBuf> {
    ensure!(
        !relative.is_absolute(),
        "Semantic input must be workspace-relative"
    );
    let file = root.join(relative);
    ensure!(
        file.starts_with(root) && file.canonicalize()? == file && file.is_file(),
        "Semantic input escaped or aliased the project: {}",
        relative.display()
    );
    Ok(file)
}

pub(super) fn digest(path: &Path) -> AnyhowResult<String> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut sha = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        sha.update(&buffer[..count]);
    }
    Ok(hex::encode(sha.finalize()))
}
