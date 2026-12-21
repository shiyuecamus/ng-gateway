//! Independent policy fixtures exercise the same HIR process as production analysis.
use self::ownership::FunctionRule;
use super::{
    fixture_inputs::Fixtures,
    semantic_capture::{Analyzer, Expected, Query},
};
use crate::{
    verify::{
        abi::digest,
        cases,
        evidence::{decode, read_json},
        execution::{CommandSpec, RunContext},
        receipts,
        release::capture::ReleaseSet,
        terminal::TerminalState,
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use proc_macro2::Span;
use serde_json::{json, Value};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};
use syn::{spanned::Spanned, visit::Visit, ImplItemFn, ItemFn};
use tempfile::Builder as TempBuilder;

pub(crate) mod contexts;
mod conversion;
mod findings;
mod imports;
mod native;
mod ownership;
mod staged;
mod surface;
mod use_sites;

const BASE: &str = "ng-gateway-xtask/semantic/tests/fixtures";

/// Each fixture workspace has its own immutable inputs and numbered command captures.
struct Fixture<'a> {
    analyzer: &'a Analyzer,
    run: &'a RunContext,
    workspace: PathBuf,
    template: PathBuf,
    target: PathBuf,
    output: PathBuf,
    sequence: Cell<u32>,
}

impl<'a> Fixture<'a> {
    fn prepare(
        analyzer: &'a Analyzer,
        run: &'a RunContext,
        registry: &Fixtures,
        source: &Path,
        owner: &Path,
        name: &str,
    ) -> AnyhowResult<Self> {
        let workspace = owner.join(name);
        fs::create_dir(&workspace)?;
        registry.materialize(source, &workspace)?;
        let output = owner.join(format!("{name}-capture"));
        fs::create_dir(&output)?;
        Ok(Self {
            analyzer,
            run,
            workspace,
            template: source.to_owned(),
            target: owner.join("target"),
            output,
            sequence: Cell::new(0),
        })
    }

    fn capture(&self) -> PathBuf {
        let id = self.sequence.get();
        self.sequence.set(id + 1);
        self.output.join(format!("step-{id}"))
    }

    fn environment(&self, mut spec: CommandSpec) -> CommandSpec {
        spec.inherit(&["HOME", "RUSTUP_HOME", "CARGO_HOME", "CARGO_NET_OFFLINE"]);
        spec.command()
            .env("RUSTUP_TOOLCHAIN", env!("CARGO_PKG_RUST_VERSION"))
            .env("CARGO_BUILD_JOBS", "1")
            .env("CARGO_TARGET_DIR", &self.target);
        spec
    }

    fn command(&self, tool: &str, args: &[&str], timeout: u64) -> AnyhowResult<String> {
        let mut spec = self.environment(CommandSpec::tool(
            tool,
            &self.workspace,
            Duration::from_secs(timeout),
        )?);
        spec.command().args(args);
        let output = spec.run(self.run, &self.capture(), &[])?;
        output.require_success()?;
        Ok(fs::read_to_string(
            output.log.context("No fixture output")?.path,
        )?)
    }

    fn query<'q>(
        &self,
        mut request: Value,
        rejection: impl Into<Expected<'q>>,
    ) -> AnyhowResult<Value> {
        request["workspace"] = json!(self.workspace);
        let spec = self.environment(CommandSpec::new(
            &self.analyzer.executable,
            &self.workspace,
            Duration::from_secs(180),
        )?);
        self.analyzer
            .analyze(self.run, spec, &self.capture(), &request, rejection.into())
    }

    fn expected(&self) -> AnyhowResult<Value> {
        read_json(&self.template.join("expected.json"))
    }

    fn metadata(&self) -> AnyhowResult<Value> {
        decode(
            self.compile("metadata", &["--format-version=1"])?
                .as_bytes(),
        )
    }

    fn lock(&self) -> AnyhowResult<()> {
        self.command("cargo", &["generate-lockfile", "--offline"], 45)?;
        Ok(())
    }

    fn compile(&self, action: &str, args: &[&str]) -> AnyhowResult<String> {
        let mut command = vec![action, "--locked", "--offline"];
        command.extend_from_slice(args);
        self.command("cargo", &command, 85)
    }

    fn results(&self, file: &str, queries: Vec<Value>) -> AnyhowResult<Vec<Value>> {
        let mut report = self.query(json!({"files":[{"file":file,"queries":queries}]}), None)?;
        // verify_exchange already matched the one requested file and every answer position.
        let Value::Array(results) = report["files"][0]["results"].take() else {
            anyhow::bail!("Missing semantic results")
        };
        Ok(results)
    }

    /// An unrelated compile failure is never sufficient evidence for a negative fixture.
    fn rejected(&self, args: &[&str], file: &str, code: &str, primary: &str) -> AnyhowResult<()> {
        let mut command = self.environment(CommandSpec::tool(
            "cargo",
            &self.workspace,
            Duration::from_secs(85),
        )?);
        command.command().args(args);
        let attempt = command.run(self.run, &self.capture(), &[])?;
        ensure!(
            attempt.state == TerminalState::Failed && attempt.facts.exit_code == Some(101),
            "Expected rustc rejection {code} at {file}"
        );
        let raw = fs::read_to_string(attempt.log.context("Missing Cargo rejection")?.path)?;
        let mut matched = false;
        let mut finished = false;
        for line in raw.lines() {
            let event: Value = decode(line.as_bytes())?;
            ensure!(!finished, "Output after Cargo terminal");
            if event["reason"] == "build-finished" {
                ensure!(event["success"] == false, "Expected failed compilation");
                finished = true;
            } else if event["reason"] == "compiler-message" {
                let msg = &event["message"];
                if msg["level"] != "error" || msg["code"]["code"] != code {
                    continue;
                }
                for span in rows(msg, "spans")? {
                    if span["is_primary"] != true {
                        continue;
                    }
                    let at = Path::new(
                        span["file_name"]
                            .as_str()
                            .context("Missing diagnostic source")?,
                    );
                    if self.workspace.join(at) == self.workspace.join(file)
                        && rows(span, "text")?
                            .iter()
                            .any(|row| row["text"].as_str().is_some_and(|s| s.contains(primary)))
                    {
                        matched = true;
                    }
                }
            }
        }
        ensure!(
            finished && matched,
            "Expected primary {code} at {file} on {primary}"
        );
        Ok(())
    }

    /// Run the independent behavior before inspecting its interpretation by the analyzer.
    fn behavior(&self, case: &str) -> AnyhowResult<()> {
        self.compile("clippy", &["--all-targets", "--", "-D", "warnings"])?;
        let result = self.compile("test", &["--lib", "--", "--exact", case])?;
        ensure!(
            cases::passed(&result, case),
            "Missing exact behavior {case}"
        );
        Ok(())
    }

    fn source(&self, file: &str) -> AnyhowResult<String> {
        Ok(fs::read_to_string(self.workspace.join(file))?)
    }
}

fn text<'a>(source: &'a str, span: &Value) -> AnyhowResult<&'a str> {
    let start = usize::try_from(span["start"].as_u64().context("Missing span start")?)?;
    let end = usize::try_from(span["end"].as_u64().context("Missing span end")?)?;
    ensure!(start < end, "Empty semantic span");
    source
        .get(start..end)
        .context("Semantic span escaped its original source")
}

/// An authored token selects a UTF-8 range only. The analyzer must establish the definition.
fn token(source: &str, needle: &str, kind: Query) -> AnyhowResult<Value> {
    let start = source
        .rfind(needle)
        .with_context(|| format!("Missing original fixture token {needle}"))?;
    Ok(json!({"kind":kind,"span":{"start":start,"end":start+needle.len()}}))
}

/// Collect each authored function once per immutable fixture source. The existing
/// exchange still binds every query to a file, an ordered response and its exact span.
#[derive(Default)]
struct Functions {
    free: BTreeMap<String, Vec<Span>>,
    associated: BTreeMap<String, Vec<Span>>,
}

impl<'ast> Visit<'ast> for Functions {
    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        self.free
            .entry(item.sig.ident.to_string())
            .or_default()
            .push(item.span());
    }

    fn visit_impl_item_fn(&mut self, item: &'ast ImplItemFn) {
        self.associated
            .entry(item.sig.ident.to_string())
            .or_default()
            .push(item.span());
    }
}

impl Functions {
    fn read(source: &str) -> AnyhowResult<Self> {
        let mut functions = Self::default();
        functions.visit_file(&syn::parse_file(source)?);
        Ok(functions)
    }

    fn query(&self, name: &str, associated: bool, kind: Query) -> AnyhowResult<Value> {
        let items = if associated {
            &self.associated
        } else {
            &self.free
        };
        let [span] = items
            .get(name)
            .with_context(|| format!("Missing fixture function {name}"))?
            .as_slice()
        else {
            anyhow::bail!("Ambiguous fixture function {name}")
        };
        let range = span.byte_range();
        ensure!(!range.is_empty(), "Empty fixture function {name}");
        Ok(json!({"kind":kind,"span":{"start":range.start,"end":range.end}}))
    }
}

fn rows<'a>(container: &'a Value, field: &str) -> AnyhowResult<&'a [Value]> {
    container[field]
        .as_array()
        .map(Vec::as_slice)
        .with_context(|| format!("Missing semantic field {field}"))
}

fn one<'a>(container: &'a Value, field: &str) -> AnyhowResult<&'a Value> {
    let [only] = rows(container, field)? else {
        anyhow::bail!("Ambiguous semantic field {field}")
    };
    Ok(only)
}

const POLICY: &str = "ng-gateway-xtask/tests/fixtures/policy";
type Check = fn(&Fixture<'_>) -> AnyhowResult<()>;
const CHECKS: [(&str, Check); 17] = [
    ("AR002/public_surface", surface::public),
    ("AR004/runtime_fields", surface::runtime),
    ("AR005/external_paths", surface::consumers),
    ("AR006/ambient_calls", surface::ambient),
    ("AR007/macro_dependencies", surface::macros),
    ("CT004/serde_flow", conversion::flows),
    ("CT005/error_causes", conversion::errors),
    ("FD002/factory_owner", |f| {
        ownership::functions(f, FunctionRule::Factory)
    }),
    ("FD003/unary_owner", |f| {
        ownership::functions(f, FunctionRule::Unary)
    }),
    ("FD004/multi_owner", |f| {
        ownership::functions(f, FunctionRule::Multiple)
    }),
    ("FD006/conversion_traits", |f| {
        ownership::functions(f, FunctionRule::Conversion)
    }),
    ("FD007/persistence_ports", ownership::persistence),
    ("RS003/source_origins", imports::origins),
    ("RS004/aliases", imports::aliases),
    ("RS004/use_sites", use_sites::verify),
    ("RS005/method_identity", imports::fallible),
    ("RS007/macro_arguments", native::verify),
];

/// A successful rule needs all of its registered workspaces, including both RS004 inputs.
pub(super) fn qualify(
    root: &Path,
    run: &RunContext,
    analyzer: &Analyzer,
    release: &ReleaseSet,
    output: &Path,
    identity: &Value,
) -> AnyhowResult<()> {
    let scope = run.bounded(Duration::from_secs(1200))?;
    let storage = TempBuilder::new()
        .prefix("ng-semantic-qualification-")
        .tempdir()?;
    let owner = storage.path().canonicalize()?;
    let inventory = Fixtures::read(root)?;
    let inputs = &release.manifest["inputs_sha256"];
    let sdk = release
        .sdk
        .as_ref()
        .context("Compiler qualification needs the shared SDK")?;
    let peer = release
        .peer
        .as_ref()
        .context("No Release peer for staged SDK consumers")?;
    let mut proof = sdk.use_sites(peer, &scope, inputs, |ctx, source| {
        staged::inspect(analyzer, ctx, source)
    })?;
    ensure!(
        proof["archives_sha256"] == release.manifest["portable_budget"]["archives_sha256"],
        "The release and HIR consumers installed different SDK archives"
    );
    proof["schema_version"] = json!(2);
    proof["release_sha256"] = release.identity["receipt_sha256"].clone();
    let sdk_dir = output.join("sdk-use-sites");
    fs::create_dir(&sdk_dir)?;
    let sdk_terminal = sdk_dir.join("terminal.json");
    receipts::terminal(&sdk_terminal, &proof)?;
    let compiler = Fixture::prepare(
        analyzer,
        &scope,
        &inventory,
        &root.join(BASE),
        &owner,
        "compiler",
    )?;
    contexts::verify(&compiler, None)?;
    let mut rules = BTreeSet::from(["FD005"]);
    let mut completed = json!({"compiler":compiler.sequence.get()});
    for (source, check) in CHECKS {
        let (rule, _) = source.split_once('/').context("Missing policy owner")?;
        let fixture = Fixture::prepare(
            analyzer,
            &scope,
            &inventory,
            &root.join(POLICY).join(source),
            &owner,
            &source.replace('/', "-"),
        )?;
        if !fixture.workspace.join("Cargo.lock").try_exists()? {
            fixture.lock()?;
        }
        check(&fixture).with_context(|| format!("Compiler qualification failed at {source}"))?;
        completed[source] = json!(fixture.sequence.get());
        rules.insert(rule);
    }
    analyzer.current()?;
    storage.close()?;
    scope.check_active()?;
    let facts = output.join("rule-qualifications.json");
    receipts::terminal(
        &facts,
        &json!({"schema_version":2,"rules":rules,"cases":completed}),
    )?;
    let terminal = json!({"schema_version":2,"owner":"architecture::semantic_fixtures::qualify",
        "identity":identity,"cwd":root,"release":release.directory.strip_prefix(root)?,
        "release_sha256":release.identity["receipt_sha256"],"state":"PASSED",
        "qualifications_sha256":digest(&facts)?,"sdk_use_sites_sha256":digest(&sdk_terminal)?});
    receipts::terminal(&output.join("rule-qualification-terminal.json"), &terminal)
}

pub(super) fn complete(cases: &Value) -> bool {
    cases.as_object().is_some_and(|rows| {
        rows.len() == CHECKS.len() + 1
            && CHECKS
                .iter()
                .map(|(name, _)| *name)
                .chain(["compiler"])
                .all(|key| {
                    rows.get(key)
                        .and_then(Value::as_u64)
                        .is_some_and(|n| n >= 2)
                })
    })
}

pub(crate) fn compiler(cross_target: &str) -> AnyhowResult<()> {
    ensure!(
        cross_target == "aarch64-unknown-linux-gnu",
        "Unexpected fixture target"
    );
    let root = workspace_root()?;
    let run = RunContext::install()?;
    let temp = tempfile::tempdir()?;
    let owner = temp.path().canonicalize()?;
    let target = env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let analyzer = Analyzer::build(&root, &target, &owner, &run)?;
    let inventory = Fixtures::read(&root)?;
    let fixture = Fixture::prepare(
        &analyzer,
        &run,
        &inventory,
        &root.join(BASE),
        &owner,
        "compiler",
    )?;
    contexts::verify(&fixture, Some(cross_target))?;
    analyzer.current()?;
    temp.close()?;
    run.check_active()
}
