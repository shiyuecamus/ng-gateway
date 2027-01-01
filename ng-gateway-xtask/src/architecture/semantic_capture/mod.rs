//! Own the pinned HIR executable and its bounded JSON exchange.
use super::{
    semantic_fixtures,
    semantic_layout::Layout,
    semantic_queries::{self, Queries, REGISTRY, TOOL},
    semantic_receipt::{Identity, SourceManifest, Span},
    source_bindings::Selection,
    workspace::Workspace,
};
use crate::verify::{
    abi::digest,
    bindings, cargo, discovery,
    evidence::read_json,
    execution::{build_jobs, CommandSpec, RunContext},
    receipts,
    release::capture::ReleaseSet,
    terminal::{ExitPolicy, TerminalState},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{de::IgnoredAny, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs, mem,
    path::{Path, PathBuf},
    time::Duration,
};

const ANALYZER: &str = "ng-gateway-semantic";

/// Cargo's target and profile are independent of the path chosen by the caller.
/// Unrelated toolchain-specific event fields are allowed.
#[derive(Deserialize)]
struct AnalyzerProduct {
    manifest_path: PathBuf,
    target: AnalyzerTarget,
    profile: AnalyzerProfile,
    executable: PathBuf,
    filenames: [PathBuf; 1],
}

#[derive(Deserialize)]
struct AnalyzerTarget {
    name: String,
    kind: [String; 1],
    crate_types: [String; 1],
    src_path: PathBuf,
}

#[derive(Deserialize)]
struct AnalyzerProfile {
    test: bool,
    debug_assertions: bool,
    opt_level: String,
}

impl AnalyzerProduct {
    fn select(workspace: &Path, target: &Path, events: &[Value]) -> AnyhowResult<PathBuf> {
        let mut candidates = events.iter().filter(|row| {
            row["reason"] == "compiler-artifact" && row["target"]["name"] == ANALYZER
        });
        let row = Self::deserialize(candidates.next().context("No semantic analyzer target")?)
            .context("Invalid semantic analyzer artifact")?;
        let executable = target.join("release").join(ANALYZER);
        ensure!(
            candidates.next().is_none()
                && row.target.name == ANALYZER
                && row.target.kind == ["bin"]
                && row.target.crate_types == ["bin"]
                && !row.profile.test
                && !row.profile.debug_assertions
                && row.profile.opt_level == "3"
                && row.manifest_path == workspace.join("Cargo.toml")
                && row.target.src_path == workspace.join("src/main.rs")
                && row.executable == executable
                && row.filenames[0] == executable
                && executable.canonicalize()? == executable
                && executable.is_file(),
            "Wrong semantic executable, compilation profile or Cargo owner"
        );
        Ok(executable)
    }
}

/// Cargo's selected analyzer is tied to its actual event stream and independent lock.
pub(super) struct Analyzer {
    pub(super) executable: PathBuf,
    pub(super) sha256: String,
    pub(super) events: PathBuf,
    pub(super) events_sha256: String,
}

/// Inactive cfg may leave an unlowered syntax node or remove the module entirely.
#[derive(Debug)]
pub(super) enum Expected<'a> {
    Complete,
    Refused(&'a str),
    InactiveMacro,
    AbsentModule,
}

impl<'a> From<Option<&'a str>> for Expected<'a> {
    fn from(value: Option<&'a str>) -> Self {
        value.map_or(Self::Complete, Self::Refused)
    }
}

impl Analyzer {
    pub(super) fn build(
        root: &Path,
        target: &Path,
        dir: &Path,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        let workspace = root.join(TOOL);
        let manifest = workspace.join("Cargo.toml");
        let lock = workspace.join("Cargo.lock");
        let before = digest(&lock)?;
        let mut build = CommandSpec::cargo(root, Duration::from_secs(1800))?;
        build
            .command()
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .args(["build", "--release", "--locked", "--manifest-path"])
            .arg(&manifest)
            .arg("--target-dir")
            .arg(target)
            .args([
                "--message-format=json-render-diagnostics",
                "-j",
                build_jobs(),
            ]);
        let compiled = build.run(run, &dir.join("semantic-build"), &[])?;
        compiled.require_success()?;
        let events = compiled.log.context("Missing HIR compiler output")?;
        let rows = cargo::events(&events.path)?;
        let executable = AnalyzerProduct::select(&workspace, target, &rows)?;
        ensure!(
            before == digest(&lock)?,
            "Semantic lock changed during compilation"
        );
        Ok(Self {
            sha256: digest(&executable)?,
            executable,
            events: events.path,
            events_sha256: events.sha256,
        })
    }

    pub(super) fn current(&self) -> AnyhowResult<()> {
        ensure!(
            self.executable.canonicalize()? == self.executable
                && digest(&self.executable)? == self.sha256
                && self.events.canonicalize()? == self.events
                && digest(&self.events)? == self.events_sha256,
            "Semantic analyzer or producing Cargo stream changed"
        );
        Ok(())
    }

    /// The selected executable is the only process allowed to produce definitions.
    pub(super) fn analyze(
        &self,
        run: &RunContext,
        mut command: CommandSpec,
        capture: &Path,
        request: &Value,
        expected: Expected<'_>,
    ) -> AnyhowResult<Value> {
        run.check_active()?;
        ensure!(
            command.command().get_program() == self.executable,
            "Unrelated semantic executable"
        );
        let input = serde_json::to_vec(request)?;
        let output = command.run(run, capture, &input)?;
        let mut terminal = serde_json::to_value(&output)?;
        terminal["request_sha256"] = json!(hex::encode(Sha256::digest(&input)));
        receipts::terminal(&capture.with_extension("terminal.json"), &terminal)?;
        let log = output.log.as_ref().context("No analyzer stdout")?;
        if !matches!(expected, Expected::Complete)
            && !(matches!(expected, Expected::InactiveMacro)
                && output.state == TerminalState::Passed)
        {
            let err =
                fs::read_to_string(&output.stderr.as_ref().context("No analyzer stderr")?.path)?;
            let identified = match expected {
                Expected::Complete => false,
                Expected::Refused(why) => err.contains(why),
                Expected::InactiveMacro => {
                    err.contains("Expand ") || err.contains("Expected a macro invocation")
                }
                Expected::AbsentModule => {
                    err.contains("no module in the selected Cargo graph")
                        || err.contains("absent from the Cargo graph")
                }
            };
            ensure!(
                output.state == TerminalState::Failed
                    && output.facts.exit_code.is_some_and(|status| status > 0)
                    && log.bytes == 0
                    && identified,
                "Expected HIR refusal {expected:?}, got {:?}: {}",
                output.facts.exit_code,
                err.chars().take(1024).collect::<String>()
            );
            return Ok(Value::Null);
        }
        output.require_success()?;
        let stem = capture.file_name().context("Missing semantic invocation")?;
        output.confirmed_exit(Path::new(stem), ExitPolicy::Command)?;
        output.original_logs(capture)?;
        let report: Value = read_json(&log.path)?;
        verify_exchange(request, &report)?;
        ensure!(digest(&log.path)? == log.sha256, "Replaced semantic output");
        Ok(report)
    }
}

/// An analyzer report is ordered. Check the wire identity of each answer before
/// any fixture or product scope may interpret its domain-specific content.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Query {
    CrateModules,
    CrateModuleLayouts,
    CrateRustUseSites,
    PublicSurface,
    ModuleContexts,
    AuthoredImportGlobs,
    ResolveModuleBinding,
    ResolvePath,
    ResolveLocal,
    ResolveType,
    ResolveMethod,
    ResolveCall,
    InspectFunctionBody,
    InspectSerdeFlow,
    InspectErrorConversion,
    ExpandMacro,
    ExpandAttribute,
    ExpandDerive,
}

impl Query {
    fn check(self, request: &Value, answer: &Value) -> AnyhowResult<()> {
        let kind = match self {
            Self::CrateModules => "module_graph",
            Self::CrateModuleLayouts => "crate_module_layouts",
            Self::CrateRustUseSites => "crate_rust_use_sites",
            Self::PublicSurface => "public_surface",
            Self::ModuleContexts => "module_contexts",
            Self::AuthoredImportGlobs => "authored_import_globs",
            Self::ResolveModuleBinding => {
                let name = request["name"]
                    .as_str()
                    .context("Missing requested binding")?;
                ensure!(
                    !name.is_empty() && answer["name"] == name,
                    "Wrong module binding"
                );
                match request.get("expect") {
                    None => "module_bindings",
                    Some(v) if v == "present" => "module_bindings",
                    Some(v) if v == "absent" => "module_binding_absent",
                    _ => anyhow::bail!("Invalid binding expectation"),
                }
            }
            Self::ResolveLocal => {
                let binding = Span::deserialize(&request["binding"])?;
                ensure!(
                    binding.start < binding.end
                        && binding == Span::deserialize(&answer["binding"])?,
                    "Replaced HIR local binding"
                );
                "resolved_local"
            }
            Self::ResolvePath => "resolved_path",
            Self::ResolveType => "resolved_type",
            Self::ResolveMethod => "resolved_method",
            Self::ResolveCall => "resolved_call",
            Self::InspectFunctionBody => "function_body",
            Self::InspectSerdeFlow => "serde_flow",
            Self::InspectErrorConversion => "error_conversion",
            Self::ExpandMacro | Self::ExpandAttribute | Self::ExpandDerive => "expanded_macro",
        };
        ensure!(answer["kind"] == kind, "Expected HIR response {kind}");
        match self {
            Self::CrateModules
            | Self::CrateModuleLayouts
            | Self::CrateRustUseSites
            | Self::PublicSurface
            | Self::ModuleContexts
            | Self::AuthoredImportGlobs
            | Self::ResolveModuleBinding => {
                ensure!(
                    answer.get("span").is_none() && request.get("span").is_none(),
                    "Unexpected span in module query"
                );
            }
            Self::ResolvePath
            | Self::ResolveLocal
            | Self::ResolveType
            | Self::ResolveMethod
            | Self::ResolveCall
            | Self::InspectFunctionBody
            | Self::InspectSerdeFlow
            | Self::InspectErrorConversion
            | Self::ExpandMacro
            | Self::ExpandAttribute
            | Self::ExpandDerive => {
                let span = Span::deserialize(&request["span"])?;
                let original = Span::deserialize(&answer["span"])?;
                ensure!(
                    span == original && span.start < span.end && u32::try_from(span.end).is_ok(),
                    "Different authored range for {kind}"
                );
            }
        }
        Ok(())
    }
}

/// Only a request can omit a Cargo option. The analyzer always returns the
/// complete selection, including an explicit null for the native target.
#[derive(Deserialize)]
struct Requested<'a> {
    #[serde(default)]
    target: Option<&'a str>,
    #[serde(default)]
    features: Vec<&'a str>,
    #[serde(default)]
    no_default_features: bool,
    #[serde(default)]
    all_targets: bool,
    #[serde(default)]
    test_cfg: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observed<'a> {
    #[serde(borrow, deserialize_with = "Option::deserialize")]
    target: Option<&'a str>,
    features: Vec<&'a str>,
    no_default_features: bool,
    all_targets: bool,
    test_cfg: bool,
    #[serde(rename = "files")]
    _files: IgnoredAny,
}

fn verify_exchange(request: &Value, report: &Value) -> AnyhowResult<()> {
    let expected = Requested::deserialize(request)?;
    let selected = Observed::deserialize(report)?;
    ensure!(
        expected.target == selected.target
            && expected.features == selected.features
            && expected.no_default_features == selected.no_default_features
            && expected.all_targets == selected.all_targets
            && expected.test_cfg == selected.test_cfg,
        "Wrong HIR compilation mode"
    );
    let requested = request["files"]
        .as_array()
        .context("Missing source queries")?;
    let files = report["files"]
        .as_array()
        .context("Missing HIR responses")?;
    ensure!(
        !requested.is_empty() && files.len() == requested.len(),
        "Wrong semantic file count"
    );
    for (input, observed) in requested.iter().zip(files) {
        let path = input["file"].as_str().context("Missing source path")?;
        let queries = input["queries"].as_array().context("Missing queries")?;
        let results = observed["results"]
            .as_array()
            .context("Missing HIR results")?;
        ensure!(
            !path.is_empty()
                && observed["file"] == path
                && !queries.is_empty()
                && results.len() == queries.len(),
            "Wrong HIR source or query count for {path}"
        );
        for (index, (query, reply)) in queries.iter().zip(results).enumerate() {
            Query::deserialize(&query["kind"])?
                .check(query, reply)
                .with_context(|| format!("{path} query {}", index + 1))?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../tests/unit/semantic_exchange.rs"]
mod exchange;

enum Invocation {
    Ordinary,
    Tests(Value),
    Measurement,
}

const MEASUREMENT_FLAGS: &str = "--cfg ng_measurement";

/// The analyzer and all compiler contexts travel with one Release input manifest.
pub(crate) struct Capture {
    pub(super) analyzer: Analyzer,
    pub(super) directory: PathBuf,
    pub(super) tests: PathBuf,
    pub(super) measurement: PathBuf,
    pub(super) measurement_identity: Identity,
    pub(super) layout: Layout,
    pub(super) source_bindings: Selection,
    pub(crate) summary: Value,
    pub(crate) products: Value,
}

impl Analyzer {
    /// HIR must see the selected Rust toolchain and build prerequisites but never a developer wrapper.
    pub(super) fn workspace(&self, root: &Path, target: &Path) -> AnyhowResult<CommandSpec> {
        let mut spec = CommandSpec::new(&self.executable, root, Duration::from_secs(750))?;
        spec.inherit(&[
            "HOME",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "NG_UI_ARTIFACT_STORE",
            "NG_UI_ARTIFACT_TREE",
            "PKG_CONFIG_PATH",
            "PKG_CONFIG_LIBDIR",
            "PKG_CONFIG_SYSROOT_DIR",
            "PROTOC",
            "CC",
            "AR",
            "CXX",
            "SDKROOT",
        ]);
        // ProjectWorkspace runs a locked Cargo check inside the analysis deadline.
        // It owns the same slots as its caller, including single-slot lab runs.
        spec.command()
            .env("CARGO_BUILD_JOBS", build_jobs())
            .env("CARGO_NET_OFFLINE", "true")
            .env("RUSTUP_TOOLCHAIN", env!("CARGO_PKG_RUST_VERSION"))
            .env("CARGO_TARGET_DIR", target);
        Ok(spec)
    }

    /// Tie each scope to the exact raw process output before any of its facts may be used.
    fn capture(
        &self,
        work: &Material<'_>,
        run: &RunContext,
        output: &Path,
        registry: Value,
        invocation: Invocation,
    ) -> AnyhowResult<Value> {
        let Material { root, release, .. } = *work;
        let inputs = &release.manifest["inputs_sha256"];
        let plan = Queries::select(root, registry)?;
        let mut spec = self.workspace(root, &release.roots.intermediates)?;
        let mode = match &invocation {
            Invocation::Ordinary => json!({}),
            Invocation::Tests(mode) => mode.clone(),
            Invocation::Measurement => {
                spec.command().env("RUSTFLAGS", MEASUREMENT_FLAGS);
                json!({})
            }
        };
        let request = plan.request(root, inputs, mode)?;
        let manifest = output.join("workspace-inputs.json");
        let selection = json!({"suite":"foundation","source_scope":"workspace_rust_and_cargo","inputs_sha256":inputs});
        receipts::terminal(&manifest, &selection)?;
        let source: SourceManifest = serde_json::from_value(selection)?;
        source.verify(root)?;
        let request_path = output.join("request.json");
        receipts::terminal(&request_path, &request)?;
        let report = self.analyze(
            run,
            spec,
            &output.join("inference"),
            &request,
            Expected::Complete,
        )?;
        let raw = output.join("inference.stdout");
        let terminal: Value = read_json(&output.join("inference.terminal.json"))?;
        ensure!(
            TerminalState::read_command(&terminal)? == TerminalState::Passed
                && terminal["argv"] == json!([self.executable])
                && terminal["request_sha256"] == digest(&request_path)?
                && terminal["cwd"] == json!(root)
                && terminal["log"]["sha256"] == digest(&raw)?
                && terminal["log"]["path"] == json!(raw)
                && read_json::<Value>(&request_path)? == request,
            "Compiler input, terminal or raw output changed"
        );
        let selected = Requested::deserialize(&request)?;
        ensure!(
            selected.target.is_none() && !selected.no_default_features,
            "Unexpected workspace compilation scope"
        );
        let identity = json!({"compiler_run_path":raw.strip_prefix(root)?,"compiler_run_sha256":terminal["log"]["sha256"],
            "semantic_executable_path":self.executable.strip_prefix(root)?,"semantic_executable_sha256":self.sha256,
            "source_manifest_path":manifest.strip_prefix(root)?,"source_manifest_sha256":digest(&manifest)?});
        plan.publish(root, output, inputs, &identity, &report)?;
        if matches!(invocation, Invocation::Ordinary) {
            semantic_fixtures::qualify(root, run, self, release, output, &identity)?;
        }
        source.verify(root)?;
        self.current()?;
        ensure!(
            identity["compiler_run_sha256"] == digest(&raw)?
                && identity["source_manifest_sha256"] == digest(&manifest)?,
            "Semantic evidence changed during qualification"
        );
        Ok(identity)
    }
}

struct Material<'a> {
    root: &'a Path,
    release: &'a ReleaseSet,
}

fn counts(directory: &Path, name: &str, skip: usize) -> AnyhowResult<(usize, usize)> {
    let evidence: Value = read_json(&directory.join(name))?;
    let files = evidence["report"]["files"]
        .as_array()
        .context("No compiler report")?;
    let mut total = 0usize;
    for file in files {
        total += file["results"]
            .as_array()
            .context("Missing results")?
            .len()
            .checked_sub(skip)
            .context("Missing module context")?;
    }
    ensure!(total > 0, "Empty compiler selection");
    Ok((files.len(), total))
}

impl Capture {
    /// Resolve each compiler context against the same current Release inputs.
    pub(crate) fn collect(
        root: &Path,
        run: &RunContext,
        release: &ReleaseSet,
        base: &Path,
    ) -> AnyhowResult<Self> {
        ensure!(
            base.starts_with(root) && base.canonicalize()? == base && base.is_dir(),
            "Compiler capture escaped this workspace"
        );
        let analyzer = Analyzer::build(root, &release.roots.intermediates, base, run)?;
        let directory = base.join("compiled-scopes");
        let tests = base.join("compiled-test-layout");
        let measurement = base.join("compiled-measurement-layout");
        fs::create_dir(&directory)?;
        fs::create_dir(&tests)?;
        fs::create_dir(&measurement)?;
        let workspace = Workspace::capture(root, run, &base.join("product-members"))?;
        let tools = Workspace::capture(&root.join(TOOL), run, &base.join("tool-members"))?;
        let work = Material { root, release };
        let mut configuration = discovery::registered(root, &root.join(REGISTRY))?;
        let source_bindings = bindings::selection(root)?;
        ensure!(
            configuration["scopes"].get("source-bindings").is_none(),
            "Reserved source scope"
        );
        configuration["scopes"]["source-bindings"] = source_bindings.scope();
        semantic_queries::extend(root, &mut configuration, &workspace, &tools, None)?;
        let primary = analyzer.capture(
            &work,
            &run.bounded(Duration::from_secs(2050))?,
            &directory,
            configuration,
            Invocation::Ordinary,
        )?;
        let (_, calls) = counts(&directory, "function-callers.json", 0)?;
        let mut layout = Layout::select(root, &workspace, release)?;
        let mut cases = layout.configuration.take();
        cases["scopes"]["source-bindings"] = source_bindings.scope();
        semantic_queries::extend(
            root,
            &mut cases,
            &workspace,
            &tools,
            Some(layout.unit_features.keys().cloned().collect()),
        )?;
        receipts::terminal(&tests.join("test-layout-mode.json"), &layout.identity)?;
        let compiled = analyzer.capture(
            &work,
            &run.bounded(Duration::from_secs(870))?,
            &tests,
            cases,
            Invocation::Tests(layout.identity["mode"].clone()),
        )?;
        layout.verify(root, &tests)?;
        let (files, sites) = counts(&tests, "layout-in-tests.json", 1)?;
        let measured = analyzer.capture(
            &work,
            &run.bounded(Duration::from_secs(870))?,
            &measurement,
            layout.measurement.take(),
            Invocation::Measurement,
        )?;
        let (observers, measured_sites) = counts(&measurement, "layout-in-measurement.json", 1)?;
        let measurement_identity: Identity = serde_json::from_value(measured)?;
        let summary = json!({"state":"PASSED","exit_code":0,"inference_sha256":primary["compiler_run_sha256"],
            "cargo_events_sha256":analyzer.events_sha256,"reviewed_call_sites":calls,"fixture_qualification_exit":0,
            "measurement_layout":{"state":"PASSED","exit_code":0,"files":observers,"rustflags":MEASUREMENT_FLAGS,
                "macro_sites":measured_sites,"inference_sha256":measurement_identity.compiler_run_sha256,
                "receipt_sha256":digest(&measurement.join("layout-in-measurement.json"))?},
            "test_layout":{"state":"PASSED","exit_code":0,"files":files,"cargo_test_roots":layout.unit_features.len(),
                "macro_sites":sites,"inference_sha256":compiled["compiler_run_sha256"]}});
        run.check_active()?;
        let products = Value::Object(
            mem::take(&mut layout.products)
                .into_iter()
                .map(|(unit, hash)| (unit, Value::String(hash)))
                .collect(),
        );
        Ok(Self {
            analyzer,
            directory,
            tests,
            measurement,
            measurement_identity,
            layout,
            source_bindings,
            summary,
            products,
        })
    }
}
