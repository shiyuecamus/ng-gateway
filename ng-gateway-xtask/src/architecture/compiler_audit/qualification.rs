//! Execute independent normal and audited compiler invocations on the registered RS006 fixture.
use super::{
    receipts::{records, Audit},
    EXECUTABLE_NAME, RECEIPTS_ENV, REGISTRY_ENV, ROOT_ENV,
};
use crate::{
    architecture::fixture_inputs::Fixtures,
    verify::{
        abi::digest,
        evidence::read_json,
        execution::{CommandSpec, RunContext},
        terminal::TerminalState,
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::Path,
    time::Duration,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    name: String,
    argv: Vec<String>,
    environment: BTreeMap<String, String>,
    compiler: Vec<String>,
    clippy: Vec<String>,
    other: Vec<String>,
}

fn settings(data: &[Value]) -> AnyhowResult<Vec<&str>> {
    data.iter()
        .map(|row| row["setting"].as_str().context("Missing compiler finding"))
        .collect()
}

fn compiler(tool: &str, work: &Path) -> AnyhowResult<CommandSpec> {
    let mut spec = CommandSpec::tool(tool, work, Duration::from_secs(90))?;
    spec.inherit(&["HOME", "CARGO_HOME", "RUSTUP_HOME"]);
    spec.command()
        .env("RUSTUP_TOOLCHAIN", env!("CARGO_PKG_RUST_VERSION"))
        .env("CARGO_BUILD_JOBS", "1");
    Ok(spec)
}

const FIXTURE: &str = "ng-gateway-xtask/tests/fixtures/policy/RS006/compiler";

fn scenarios(fixture: &Path) -> AnyhowResult<Vec<Scenario>> {
    let matrix = fixture.join("expected.json");
    let matrix_hash = digest(&matrix)?;
    ensure!(
        matrix_hash == "e39f5a8e6012fd9fda4fef3ed1a7cab2ddc90242d72f7fdd2ead57f7ece5e061",
        "Unreviewed compiler argument matrix"
    );
    let scenarios: Vec<Scenario> = read_json(&matrix)?;
    ensure!(
        scenarios.len() == 7 && digest(&matrix)? == matrix_hash,
        "Compiler qualification matrix changed"
    );
    Ok(scenarios)
}

/// The two positive cases exercise both compilation modes. Each negative stops on its first refusal.
pub(crate) fn expected_invocations(root: &Path) -> AnyhowResult<BTreeMap<String, usize>> {
    let mut expected = BTreeMap::new();
    for case in scenarios(&root.join(FIXTURE))? {
        let clean = case.other.is_empty() && case.compiler.is_empty() && case.clippy.is_empty();
        ensure!(
            expected
                .insert(case.name, if clean { 2 } else { 1 })
                .is_none(),
            "Repeated RS006 registration"
        );
    }
    Ok(expected)
}

/// Use a clean environment even if the parent Cargo job was already audited.
pub(crate) fn run() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let run = RunContext::install()?;
    let fixture = root.join(FIXTURE);
    let scenarios = scenarios(&fixture)?;
    let scratch = tempfile::tempdir()?;
    let work = scratch.path().canonicalize()?;
    let original = Fixtures::read(&root)?.materialize(&fixture, &work)?;
    let response = work.join("audit.rsp");
    fs::write(&response, b"--cap-lints=warn\r\n")?;
    let mut lock = compiler("cargo", &work)?;
    lock.command().args(["generate-lockfile", "--offline"]);
    lock.run(&run, &work.join("lock"), &[])?.require_success()?;
    let mut lint = compiler("rustc", &work)?;
    lint.command().args(["-W", "help", "--color=never"]);
    let help = lint.run(&run, &work.join("registry"), &[])?;
    help.require_success()?;
    let registry = help.log.context("No compiler lint registry")?;
    let driver = work.join(EXECUTABLE_NAME);
    let published = env::current_exe()?;
    fs::copy(&published, &driver)?;
    ensure!(
        digest(&driver)? == digest(&published)?,
        "Wrong compiler audit driver"
    );
    for scenario in scenarios {
        let dir = work.join(&scenario.name);
        let receipts = dir.join("receipts");
        let target = dir.join("observed");
        fs::create_dir(&dir)?;
        fs::create_dir(&receipts)?;
        let (action, args) = scenario
            .argv
            .split_first()
            .context("Missing compiler operation")?;
        let tool = match action.as_str() {
            "check" => "rustc",
            "clippy" => "clippy-driver",
            _ => anyhow::bail!("Unknown compiler command"),
        };
        let build = |out: &Path| -> AnyhowResult<CommandSpec> {
            let mut cmd = compiler("cargo", &work)?;
            cmd.command()
                .arg(action)
                .args(["--locked", "--offline", "--message-format=json"])
                .args(args)
                .envs(&scenario.environment)
                .env("CARGO_TARGET_DIR", out);
            Ok(cmd)
        };
        build(&dir.join("control"))?
            .run(&run, &dir.join("independent"), &[])?
            .require_success()?;
        let mut audited = build(&target)?;
        audited
            .command()
            .env("RUSTC_WRAPPER", &driver)
            .env(ROOT_ENV, &work)
            .env(RECEIPTS_ENV, &receipts)
            .env(REGISTRY_ENV, &registry.path);
        let result = audited.run(&run, &dir.join("observed-cargo"), &[])?;
        let mut expected = scenario.other;
        if !scenario.compiler.is_empty() {
            expected.push("compiler_lint_suppression".into());
        }
        if !scenario.clippy.is_empty() {
            expected.push("clippy_lint_suppression".into());
        }
        expected.sort();
        let refusal = !expected.is_empty();
        if refusal {
            ensure!(
                result.state == TerminalState::Failed
                    && result.facts.exit_code == Some(101)
                    && fs::read_to_string(
                        &result.stderr.as_ref().context("No rejection output")?.path
                    )?
                    .contains("RS006 rejected the compiler arguments"),
                "Compiler rejected {} for another reason",
                scenario.name
            );
        } else {
            result.require_success()?;
        }
        let rows = records(&receipts, &registry.sha256)?;
        ensure!(
            rows.len() == if refusal { 1 } else { 2 },
            "Wrong number of compiler invocations"
        );
        let mut modes = BTreeSet::new();
        for (_, row) in rows.values() {
            let mut findings = row.findings.clone();
            findings.sort();
            ensure!(
                row.package == "lint-receipt-fixture"
                    && row.package_directory.as_os_str().is_empty()
                    && row.crate_name == "lint_receipt_fixture"
                    && row.compiler.file_stem().is_some_and(|name| name == tool)
                    && row.completed != refusal
                    && settings(&row.suppressions)? == scenario.compiler
                    && settings(&row.clippy_suppressions)? == scenario.clippy
                    && findings == expected,
                "Unexpected compiler decision for {}",
                scenario.name
            );
            if scenario.name == "response" {
                ensure!(
                    row.argument_file_sha256 == [digest(&response)?],
                    "Changed response file"
                );
            }
            modes.insert(row.test);
        }
        if !refusal {
            ensure!(
                modes == BTreeSet::from([false, true]),
                "Missing compiler mode"
            );
            let audit = Audit {
                workspace: &work,
                products: &target,
                intermediates: &target,
                compiler: tool,
            };
            let events = result.log.context("Missing compiler fixture output")?;
            let report = audit.verify(&events.path, &receipts, &registry.path)?;
            ensure!(
                report["matched"] == 2 && report["fresh_without_current_invocation"] == 0,
                "The cold fixture did not compile both requested units"
            );
        }
        println!(
            "RS006 {} matched {} actual invocation(s)",
            scenario.name,
            rows.len()
        );
    }
    for (name, sha) in original {
        ensure!(
            sha == digest(&fixture.join(&name))? && sha == digest(&work.join(&name))?,
            "Compiler fixture changed during qualification"
        );
    }
    scratch.close()?;
    run.check_active()
}
