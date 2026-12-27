//! Wire roots are derived from registered Rust cases, never an independent list of UI files.
use super::{
    abi::digest,
    cases::{self, Case, CaseState, Suite},
    compiler::{self, Stage},
    contract_codegen,
    evidence::read_json,
    execution::RunContext,
    release::capture::ReleaseSet,
    terminal::{self, TerminalState},
};
use crate::workspace_root;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

/// UI consumer forms supported by the registered management tests.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum Format {
    Application,
    Page,
    Shared,
    Logging,
    Binary,
}

#[derive(Clone, Copy)]
pub(super) struct Directional {
    pub(super) resource: &'static str,
    pub(super) module: &'static str,
    pub(super) variable: &'static str,
    pub(super) format: Format,
}

/// Only these source-owned facts cross into generation. A submitted report
/// cannot choose the schema switch, definition module or consumer directory.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Rule {
    pub(super) id: String,
    pub(super) source: &'static str,
    pub(super) name: &'static str,
    pub(super) module: &'static str,
    pub(super) variable: &'static str,
    pub(super) prefix: String,
    pub(super) directory: &'static str,
    pub(super) declarations: Vec<String>,
    pub(super) schemas: Vec<String>,
}

pub(super) type Roots = BTreeMap<&'static str, Rule>;

pub(super) struct Registry {
    pub(super) roots: Roots,
    obligations: BTreeMap<&'static str, Vec<String>>,
}

impl Directional {
    fn bind(self, case: &Case) -> AnyhowResult<Rule> {
        let Self {
            module,
            resource,
            variable,
            format,
        } = self;
        ensure!(
            case.package == "ng-gateway-contracts"
                && case.target == "lib"
                && case.name.starts_with(&format!("management::{module}::"))
                && case.groups.contains(&"CT007")
                && !resource.is_empty()
                && resource
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c == b'-')
                && variable.starts_with("NG_GATEWAY_")
                && variable.ends_with("_SCHEMA_OUTPUT"),
            "Invalid registered wire owner {}",
            case.id
        );
        let directory = match format {
            Format::Shared => "packages/types/src/generated",
            Format::Logging | Format::Binary => {
                "packages/effects/layouts/src/widgets/preferences/blocks/logging/generated"
            }
            Format::Page | Format::Application => "apps/web-antd/src/api/generated",
        };
        let prefix = if format == Format::Page {
            format!("{resource}-page")
        } else {
            resource.to_owned()
        };
        let mut declarations = vec![format!("{prefix}-request.d.ts")];
        let mut schemas = vec![String::from("input.schema.json")];
        if format != Format::Binary {
            declarations.push(format!("{prefix}-view.d.ts"));
            schemas.extend(["output.schema.json", "response.json"].map(str::to_owned));
        }
        Ok(Rule {
            id: case.id.clone(),
            name: case.name,
            source: case.source,
            module,
            variable,
            prefix,
            directory,
            declarations,
            schemas,
        })
    }
}

impl Registry {
    fn collect(cases: Vec<Case>) -> AnyhowResult<Self> {
        let mut roots = Roots::new();
        let mut obligations = BTreeMap::<_, Vec<_>>::new();
        let mut variables = BTreeSet::new();
        for case in cases {
            for &group in case.groups {
                obligations.entry(group).or_default().push(case.id.clone());
            }
            if let Some(key) = case.directional {
                ensure!(
                    variables.insert(key.variable)
                        && roots.insert(key.resource, key.bind(&case)?).is_none(),
                    "Duplicate contract generation role {}",
                    key.resource
                );
            }
        }
        // Reviewed identities, not just cardinality: retire live MMS capture and standalone
        // publish. A missing commissioned workflow cannot be offset by an unrelated new case.
        let expected = BTreeSet::from([
            "action",
            "action-create",
            "action-detail",
            "action-list",
            "action-update",
            "app",
            "app-delete",
            "app-queue-change",
            "app-sub",
            "app-sub-create",
            "app-sub-update",
            "auth-login",
            "auth-password",
            "auth-profile",
            "auth-ticket",
            "certificate",
            "channel",
            "channel-create",
            "channel-detail",
            "channel-list",
            "channel-update",
            "commissioning-access",
            "commissioning-change",
            "commissioning-create",
            "commissioning-draft",
            "commissioning-entries",
            "commissioning-grant",
            "commissioning-inspect",
            "commissioning-list",
            "commissioning-operation",
            "commissioning-options",
            "commissioning-recheck",
            "commissioning-review",
            "commissioning-select",
            "commissioning-source",
            "commissioning-start",
            "commissioning-update",
            "commissioning-verification",
            "commissioning-workbook",
            "commissioning-comparison",
            "commissioning-inventory",
            "commissioning-versions",
            "commissioning-edit",
            "control-cancel",
            "control-detail",
            "control-history",
            "control-reconcile",
            "control-submit",
            "device",
            "device-create",
            "device-detail",
            "device-directory",
            "device-list",
            "device-update",
            "driver",
            "engineering-browse",
            "engineering-commit",
            "engineering-compare",
            "engineering-contract",
            "engineering-mapping",
            "engineering-preview",
            "engineering-publication",
            "engineering-worksheet",
            "lifecycle",
            "network",
            "plugin",
            "point",
            "point-create",
            "point-detail",
            "point-list",
            "point-update",
            "role",
            "system-log-cleanup",
            "system-log-download",
            "system-logs",
            "user",
            "ws-metrics",
            "ws-monitor",
        ]);
        let actual = roots.keys().copied().collect::<BTreeSet<_>>();
        ensure!(
            actual == expected,
            "Changed management contracts: {:?}",
            actual.symmetric_difference(&expected).collect::<Vec<_>>()
        );
        Ok(Self { roots, obligations })
    }

    pub(super) fn check_selection(roots: &Roots) -> AnyhowResult<()> {
        let expected = Self::collect(cases::registered(Suite::Contracts))?;
        ensure!(
            *roots == expected.roots,
            "Different management contract source, schema switch or consumer"
        );
        Ok(())
    }
}

pub(super) fn rules() -> AnyhowResult<Registry> {
    Registry::collect(cases::checked(Suite::Contracts)?)
}

pub(crate) fn obligations(actual: &Value) -> AnyhowResult<Value> {
    ensure!(
        *actual == serde_json::to_value(rules()?.obligations)?,
        "Invalid contract obligation assignment"
    );
    Ok(Value::Null)
}

fn checked(path: &Path) -> AnyhowResult<String> {
    ensure!(
        path.is_file() && path.canonicalize()? == path && path.metadata()?.len() > 0,
        "Missing or redirected wire input {}",
        path.display()
    );
    digest(path)
}

fn stage(path: &Path, cwd: &Path, argv: &Value) -> AnyhowResult<()> {
    let evidence = path.with_extension("json");
    let record: Value = read_json(&evidence)?;
    let supplied = record["argv"].as_array().context("No executed command")?;
    let expected = argv.as_array().context("No expected command")?;
    let program = Path::new(
        supplied
            .first()
            .and_then(Value::as_str)
            .context("Missing program")?,
    );
    let selected = Path::new(
        expected
            .first()
            .and_then(Value::as_str)
            .context("Missing expected program")?,
    );
    ensure!(
        program.is_absolute()
            && program.is_file()
            && (if selected.is_absolute() {
                program == selected
            } else {
                program.file_name() == Some(selected.as_os_str())
            })
            && record["program_sha256"] == digest(program)?
            && supplied[1..] == expected[1..]
            && evidence.canonicalize()? == evidence
            && TerminalState::read_command(&record)? == TerminalState::Passed
            && record["cwd"] == json!(cwd),
        "Wrong directional contract invocation or status: {}",
        path.display()
    );
    for (key, suffix) in [("log", "stdout"), ("stderr", "stderr")] {
        let log = path.with_extension(suffix);
        ensure!(
            log.canonicalize()? == log
                && record[key]
                    == json!({"path":log,"sha256":digest(&log)?,"bytes":log.metadata()?.len()}),
            "Stale directional diagnostics at {}",
            log.display()
        );
    }
    Ok(())
}

fn generator(root: &Path, directory: &Path) -> AnyhowResult<(PathBuf, String)> {
    let locked =
        root.join("ng-gateway-xtask/tests/fixtures/policy/CT007/directional_schema/package.json");
    let package: Value = read_json(&locked)?;
    let pnpm = package["packageManager"]
        .as_str()
        .filter(|name| name.starts_with("pnpm@"))
        .context("No pinned schema tool")?;
    let install = directory.join("tool-install");
    let terminal: Value = read_json(&install.with_extension("json"))?;
    let tool = PathBuf::from(
        terminal["cwd"]
            .as_str()
            .context("Missing generator install path")?,
    );
    ensure!(
        tool.parent() == Some(directory)
            && tool
                .file_name()
                .and_then(|v| v.to_str())
                .is_some_and(|name| name.starts_with("tool-")),
        "Directional generator escaped the worker directory"
    );
    stage(
        &install,
        &tool,
        &json!([
            "corepack",
            pnpm,
            "install",
            "--frozen-lockfile",
            "--ignore-scripts"
        ]),
    )?;
    Ok((tool, pnpm.to_owned()))
}

pub(crate) fn outputs(facts: &Value) -> AnyhowResult<Value> {
    let root = workspace_root()?;
    let directory = Path::new(
        facts["directory"]
            .as_str()
            .context("No generated contract directory")?,
    );
    let report = &facts["report"];
    let cases = report["cases"]
        .as_array()
        .context("No generated contracts")?;
    let contract = rules()?;
    let roots = &contract.roots;
    ensure!(
        report["profile"] == "release"
            && cases.len() == roots.len()
            && report["roots"] == json!(roots.keys().collect::<Vec<_>>()),
        "Missing or out-of-order directional roots"
    );
    let inputs = report["inputs_sha256"]
        .as_object()
        .context("Missing contract input digests")?;
    ensure!(!inputs.is_empty(), "Empty contract input");
    for (name, hash) in inputs {
        let path = root.join(name);
        ensure!(
            path.starts_with(&root) && hash == &digest(&path)? && path.canonicalize()? == path,
            "Direction input changed: {name}"
        );
    }
    ensure!(
        *inputs
            == *serde_json::to_value(contract_codegen::inputs(&root, roots)?)?
                .as_object()
                .context("Missing directional inputs")?,
        "Missing or changed actual TypeScript consumer, tool or management module"
    );
    let (tool, pnpm) = generator(&root, directory)?;
    let ui = root.join("ng-gateway-ui");
    let mut outputs = BTreeMap::new();
    let mut artifacts = BTreeSet::new();
    for ((resource, rule), case) in roots.iter().zip(cases) {
        ensure!(
            case["resource"] == *resource
                && case["id"] == rule.id
                && case["name"] == rule.name
                && case["schema_output_variable"] == rule.variable,
            "Wrong directional case: {resource}"
        );
        let file = case["artifact"]
            .as_str()
            .context("Missing Rust generator executable")?;
        let sha = case["artifact_sha256"]
            .as_str()
            .context("Missing generator digest")?;
        if artifacts.insert((file, sha)) {
            ensure!(
                checked(Path::new(file))? == sha,
                "Replaced directional test artifact"
            );
        }
        let resource_dir = directory.join(resource);
        let source = case["name"].as_str().context("Missing source test")?;
        let variable = rule.variable;
        let prefix = &rule.prefix;
        let consumer = ui
            .join("apps/web-antd/tests/types")
            .join(format!("{prefix}.ts"));
        let declarations = ui.join(rule.directory);
        let schema = resource_dir.join("schema");
        let rust = resource_dir.join("rust");
        let invocation: Value = read_json(&rust.with_extension("json"))?;
        ensure!(
            invocation["schema_export"] == json!({(variable):schema}),
            "Missing exact schema output binding for {resource}"
        );
        stage(
            &rust,
            &root.join("ng-gateway-contracts"),
            &json!([file, source, "--exact", "--test-threads=1"]),
        )?;
        stage(
            &resource_dir.join("generator"),
            &ui,
            &json!([
                "node",
                tool.join("page_contract_codegen.mjs"),
                resource,
                schema,
                resource_dir.join("typescript"),
                declarations
            ]),
        )?;
        stage(
            &resource_dir.join("consumer"),
            &tool,
            &json!([
                "corepack",
                pnpm,
                "exec",
                "tsc",
                "--strict",
                "--noEmit",
                "--target",
                "es2022",
                "--module",
                "esnext",
                "--moduleResolution",
                "bundler",
                consumer
            ]),
        )?;
        let bound = facts["cases"]
            .as_array()
            .context("Missing bound contract cases")?;
        let mut actual = bound.iter().filter(|row| row["id"] == case["id"]);
        let selected = actual.next().context("Missing generating case")?;
        ensure!(
            actual.next().is_none()
                && selected["package"] == "ng-gateway-contracts"
                && selected["target"] == "lib"
                && CaseState::deserialize(&selected["state"])? == CaseState::Passed
                && selected["name"] == source
                && selected["artifact"] == file
                && selected["artifact_sha256"] == sha,
            "Unbound directional generation: {resource}"
        );

        for stage in ["rust", "generator", "consumer"] {
            let log = terminal::log(&resource_dir.join(format!("{stage}.stdout")))?;
            if stage == "rust" {
                ensure!(
                    cases::passed(&log, rule.name),
                    "Rust did not execute {resource}"
                );
            } else {
                let stderr = terminal::log(&resource_dir.join(format!("{stage}.stderr")))?;
                for line in log.lines().chain(stderr.lines()) {
                    ensure!(
                        !line.contains("error TS") && !line.trim_start().starts_with("Error:"),
                        "Unresolved TypeScript diagnostic for {resource}"
                    );
                }
            }
        }
        for (kind, names) in [
            ("schema", &rule.schemas),
            ("typescript", &rule.declarations),
        ] {
            let location = resource_dir.join(kind);
            ensure!(
                fs::read_dir(&location)?.count() == names.len(),
                "Additional or missing outputs for {resource}/{kind}"
            );
            for file in names {
                let hash = checked(&location.join(file))?;
                if kind == "typescript" {
                    let published = root.join("ng-gateway-ui").join(rule.directory).join(file);
                    ensure!(
                        checked(&published)? == hash
                            && inputs
                                .get(
                                    published
                                        .strip_prefix(&root)?
                                        .to_str()
                                        .context("Invalid declaration path")?
                                )
                                .is_some_and(|v| v == &hash),
                        "Directional declaration differs from its UI consumer: {file}"
                    );
                }
                outputs.insert(format!("{resource}/{kind}/{file}"), hash);
            }
        }
    }
    ensure!(artifacts.len() == 1, "Mixed contract test artifacts");
    Ok(serde_json::to_value(outputs)?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SortDiagnostic {
    pub(super) code: String,
    line: usize,
    source: String,
    message: String,
}

pub(super) enum Consumer<'a> {
    Opcua,
    Sort {
        expected: Option<&'a SortDiagnostic>,
        libraries: &'a BTreeMap<&'a str, &'a Path>,
    },
}

pub(super) fn compiler(
    source: &Path,
    raw: &Path,
    status: i32,
    role: Consumer<'_>,
) -> AnyhowResult<Value> {
    let source_sha256 = checked(source)?;
    let errors = compiler::rejections(source, raw)?;
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .context("Missing compiler input name")?;
    match role {
        Consumer::Sort {
            expected,
            libraries,
        } => {
            match (expected, errors.as_slice()) {
                (None, []) => ensure!(status == 0, "Pure sorting API did not compile"),
                (Some(expectation), [error]) => ensure!(
                    status == 1
                        && error.code.as_deref() == Some(expectation.code.as_str())
                        && !expectation.message.is_empty()
                        && error.message.contains(&expectation.message)
                        && error.line == expectation.line
                        && error.text.contains(&expectation.source)
                        && expectation.source.contains(&error.highlight),
                    "Wrong primary sorting diagnostic in {name}"
                ),
                _ => anyhow::bail!("Unexpected sorting result for {name}"),
            }
            Ok(
                json!({"source_sha256":source_sha256, "exit_code":status, "file":name, "libraries":libraries,
                "diagnostics":errors.iter().map(|e| &e.code).collect::<Vec<_>>(), "stderr_sha256":digest(raw)?}),
            )
        }
        Consumer::Opcua => {
            let root = workspace_root()?;
            let relative = source.strip_prefix(&root)?;
            ensure!(
                relative.parent() == Some(Path::new(compiler::OPCUA_DIR))
                    && compiler::OPCUA.contains(&(name, status)),
                "Unexpected OPC UA compiler input or exit"
            );
            let metadata = raw.with_extension("rmeta");
            let mut result = json!({"source_sha256":source_sha256,"exit_code":status,"source":relative,
                "diagnostics":errors.iter().map(|e| &e.message).collect::<Vec<_>>()});
            match (status, errors.as_slice()) {
                (0, []) => result["metadata_sha256"] = json!(checked(&metadata)?),
                (1, [error]) => ensure!(
                    !metadata.try_exists()?
                        && !metadata.is_symlink()
                        && error.message
                            == "OPC UA Binary structures support at most 32 optional fields"
                        && error.code.is_none()
                        && error.highlight == "field_32",
                    "Unexpected optional-field diagnostic or metadata"
                ),
                _ => anyhow::bail!("Unexpected optional-field diagnostic count for {name}"),
            }
            Ok(result)
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/wire_obligations.rs"]
mod obligation_tests;

/// Compile real consumer programs after all exact wire test coordinates have been selected.
pub(super) fn measure(
    root: &Path,
    dir: &Path,
    release: &ReleaseSet,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let mut report = cases::measure(Suite::Contracts, dir, release, run)?;
    let registry = rules()?;
    report["case_obligations"] = serde_json::to_value(&registry.obligations)?;
    let sort = dir.join("sort-ownership");
    let opcua = dir.join("opcua-macro-compile");
    fs::create_dir(&sort)?;
    fs::create_dir(&opcua)?;
    report["sort_ownership"] = compiler::sort(root, release, &sort, Stage::Compile(run))?;
    report["opcua_macro_compile"] = compiler::opcua(root, release, &opcua, Stage::Compile(run))?;
    if report["cases"]
        .as_array()
        .is_some_and(|rows| !rows.is_empty() && report["passed"] == rows.len())
        && report["missing_source_scenarios"] == json!([])
    {
        report["schema_codegen"] = contract_codegen::qualify(
            root,
            &dir.join("schema-typescript"),
            release,
            run,
            &report["cases"],
            &registry,
        )?;
    }
    ensure!(
        report["sort_ownership"] == compiler::sort(root, release, &sort, Stage::Replay)?
            && report["opcua_macro_compile"]
                == compiler::opcua(root, release, &opcua, Stage::Replay)?,
        "Independent compiler replay changed"
    );
    obligations(&report["case_obligations"])?;
    Ok(report)
}
