//! Bind a prepared default-production semantic report to its live inputs.

use super::workspace::git_paths;
use anyhow::{bail, ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::{BufReader, ErrorKind as StdErrorKind, Read},
    path::{Component, Path, PathBuf},
    process::Command,
};

const REPORT_DIRECTORY_ENV: &str = "NG_GATEWAY_SEMANTIC_EVIDENCE";
const RUST_INPUTS: &[&str] = &[
    "*.rs",
    "*Cargo.toml",
    "*Cargo.lock",
    ".cargo/config",
    ".cargo/config.toml",
    "rust-toolchain.toml",
];
const MAXIMUM_REPORT_BYTES: u64 = 64 * 1024 * 1024;
const QUALIFIER: &str = "ng-gateway-xtask/semantic/tests/qualify.py";
const QUALIFIED_RULES: [&str; 17] = [
    "AR002", "AR004", "AR005", "AR006", "AR007", "CT004", "CT005", "FD002", "FD003", "FD004",
    "FD005", "FD006", "FD007", "RS003", "RS004", "RS005", "RS007",
];

#[derive(Clone, Copy, Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Span {
    pub(super) start: usize,
    pub(super) end: usize,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Callee {
    Function {
        crate_root: PathBuf,
        definition: String,
    },
    TupleConstructor,
    TupleEnumVariant,
    FunctionPointer,
    Closure,
    CallableTrait,
}

#[derive(Deserialize)]
struct Envelope {
    source_sha256: BTreeMap<PathBuf, String>,
    semantic_executable_path: PathBuf,
    semantic_executable_sha256: String,
    compiler_run_path: PathBuf,
    compiler_run_sha256: String,
    source_manifest_path: PathBuf,
    source_manifest_sha256: String,
    report: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SourceManifest {
    suite: String,
    source_scope: String,
    pub(super) inputs_sha256: BTreeMap<PathBuf, Option<String>>,
}

#[derive(Deserialize)]
struct SemanticReport<Query> {
    target: Option<String>,
    features: Vec<String>,
    no_default_features: bool,
    all_targets: bool,
    test_cfg: bool,
    files: Vec<CrateReport<Query>>,
}

#[derive(Deserialize)]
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
    compiler_run_sha256: String,
    semantic_executable_sha256: String,
    source_manifest_sha256: String,
}

#[derive(Deserialize)]
struct QualificationTerminal {
    #[serde(flatten)]
    identity: Identity,
    argv: Vec<PathBuf>,
    cwd: PathBuf,
    exit_code: Option<i32>,
    stdout_sha256: String,
    stderr_sha256: String,
    qualifications_sha256: Option<String>,
    sdk_use_sites_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FixtureQualifications {
    schema_version: u8,
    rules: Vec<String>,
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
            serde_json::from_slice(&bytes).context("Read the compiled semantic evidence")?;
        let report = SemanticReport::<Query>::deserialize(&envelope.report)?;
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
            files: report.files,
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
            CompilationMode::Default => {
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
    pub(super) fn discover(root: &Path) -> AnyhowResult<Self> {
        let directory = env::var_os(REPORT_DIRECTORY_ENV)
            .map(|path| {
                let path = root.join(path).canonicalize()?;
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

    fn bind(&mut self, root: &Path, envelope: &Envelope) -> AnyhowResult<()> {
        let path = checked_path(root, &envelope.compiler_run_path)?;
        let executable = checked_path(root, &envelope.semantic_executable_path)?;
        let manifest_path = checked_path(root, &envelope.source_manifest_path)?;
        let identity = Identity {
            compiler_run_sha256: envelope.compiler_run_sha256.clone(),
            semantic_executable_sha256: envelope.semantic_executable_sha256.clone(),
            source_manifest_sha256: envelope.source_manifest_sha256.clone(),
        };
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
            let manifest: SourceManifest = serde_json::from_slice(&raw_manifest)?;
            manifest.verify(root)?;
            let output: SemanticReport<Value> = serde_json::from_slice(&raw)?;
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
        let selection = envelope.report["files"]
            .as_array()
            .context("Semantic scope lacks a file selection")?;
        for file in selection {
            let relative = file["file"]
                .as_str()
                .context("Semantic scope's file is absent")?;
            let available = run
                .files
                .get(Path::new(relative))
                .context("Semantic scope contains a file outside the captured compilation")?;
            let facts = file["results"]
                .as_array()
                .context("Missing semantic facts")?;
            ensure!(
                facts.iter().all(|fact| available.contains(fact)),
                "Semantic scope contains facts absent from the captured compilation"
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
        let terminal: QualificationTerminal = serde_json::from_slice(&fs::read(path)?)?;
        let script = Path::new(QUALIFIER);
        let output = directory.join("rule-qualifications.json");
        let sdk = directory.join("sdk-use-sites");
        let expected = [
            PathBuf::from("-B"),
            checked_path(root, script)?,
            run.executable.clone(),
            PathBuf::from("--suite"),
            PathBuf::from("complete"),
            PathBuf::from("--rule-results"),
            output.clone(),
            PathBuf::from("--sdk-use-sites"),
            sdk.clone(),
        ];
        ensure!(
            terminal.identity == run.identity
                && terminal.cwd == root
                && terminal
                    .argv
                    .first()
                    .and_then(|path| path.file_name())
                    .is_some_and(|name| name == "python3.13")
                && terminal.argv.get(1..) == Some(expected.as_slice())
                && self.contains_source(script)
                && self.contains_source(Path::new(
                    "ng-gateway-xtask/verification/release/sdk_staging.py"
                )),
            "Compiler fixtures used another source, analyzer or suite"
        );
        for (name, expected) in [
            ("rule-qualification.stdout", terminal.stdout_sha256),
            ("rule-qualification.stderr", terminal.stderr_sha256),
        ] {
            ensure!(
                digest(&checked_path(root, &relative.join(name))?)? == expected,
                "Compiler fixture output changed: {name}"
            );
        }
        if terminal.exit_code != Some(0) {
            return Ok(BTreeSet::new());
        }
        let sdk_result = checked_path(root, &sdk.strip_prefix(root)?.join("terminal.json"))?;
        ensure!(
            sdk_result.metadata()?.len() <= MAXIMUM_REPORT_BYTES
                && terminal.sdk_use_sites_sha256.as_deref() == Some(digest(&sdk_result)?.as_str()),
            "Staged SDK consumer use-site results are missing or changed"
        );
        let output = checked_path(root, output.strip_prefix(root)?)?;
        ensure!(
            output.metadata()?.len() <= MAXIMUM_REPORT_BYTES
                && terminal.qualifications_sha256.as_deref() == Some(digest(&output)?.as_str()),
            "Compiler fixture results are missing or changed"
        );
        let results: FixtureQualifications = serde_json::from_slice(&fs::read(output)?)?;
        let rules: BTreeSet<_> = results.rules.iter().map(String::as_str).collect();
        ensure!(
            results.schema_version == 1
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
