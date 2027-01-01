//! Run each registered RS006 command with and without the compiler observer.
use super::receipts::{records, Audit, Driver};
use crate::{
    architecture::fixture_inputs::Fixtures,
    build_artifacts::is_sha256,
    verify::{
        abi::digest,
        evidence::{bounded_bytes, decode, Transcript},
        execution::{CommandSpec, ProcessOutcome, RunContext},
        terminal::ExitPolicy,
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};

const FIXTURE: &str = "ng-gateway-xtask/tests/fixtures/policy/RS006/compiler";
const MATRIX: &str = "e39f5a8e6012fd9fda4fef3ed1a7cab2ddc90242d72f7fdd2ead57f7ece5e061";
const RESPONSE: &[u8] = b"--cap-lints=warn\r\n";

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

impl Scenario {
    fn refusal(&self) -> bool {
        !(self.compiler.is_empty() && self.clippy.is_empty() && self.other.is_empty())
    }

    /// The registry is an approved input, not an arbitrary Cargo command line.
    fn tool(&self) -> AnyhowResult<&'static str> {
        let arguments = self.argv.iter().map(String::as_str).collect::<Vec<_>>();
        let environment = self
            .environment
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect::<Vec<_>>();
        match (arguments.as_slice(), environment.as_slice()) {
            (["check", "--all-targets"], []) if !self.refusal() => Ok("rustc"),
            (["rustc", "--", "--cfg", "ng_measurement"], [])
                if self.other == ["measurement_cfg"]
                    && self.compiler.is_empty()
                    && self.clippy.is_empty() =>
            {
                Ok("rustc")
            }
            (["rustc", "--", "--cfg=ng_abort_test"], [])
                if self.other == ["fault_injection_cfg"]
                    && self.compiler.is_empty()
                    && self.clippy.is_empty() =>
            {
                Ok("rustc")
            }
            (["clippy", "--all-targets", "--", "-D", "warnings"], []) if !self.refusal() => {
                Ok("clippy-driver")
            }
            (["check"], [("RUSTFLAGS" | "CARGO_ENCODED_RUSTFLAGS", value)])
                if !value.is_empty()
                    && !self.compiler.is_empty()
                    && self.clippy.is_empty()
                    && self.other.is_empty() =>
            {
                Ok("rustc")
            }
            (["check"], [("CARGO_BUILD_WARNINGS", "allow")])
                if self.other == ["cargo_warnings_disabled"]
                    && self.compiler.is_empty()
                    && self.clippy.is_empty() =>
            {
                Ok("rustc")
            }
            (["clippy", "--", "-D", "warnings", "-A", lint], [])
                if lint.starts_with("clippy::")
                    && !self.clippy.is_empty()
                    && self.compiler.is_empty()
                    && self.other.is_empty() =>
            {
                Ok("clippy-driver")
            }
            _ => anyhow::bail!(
                "Invalid compiler fixture role or arguments for {}",
                self.name
            ),
        }
    }
}

fn validate(scenarios: &[Scenario]) -> AnyhowResult<()> {
    let mut names = BTreeSet::new();
    let mut commands = BTreeSet::new();
    let mut roles = BTreeSet::new();
    for row in scenarios {
        ensure!(
            !row.name.is_empty()
                && row
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && names.insert(&row.name)
                && commands.insert((&row.argv, &row.environment)),
            "Repeated or conflicting RS006 registration"
        );
        roles.insert((row.tool()?, row.refusal()));
    }
    for tool in ["rustc", "clippy-driver"] {
        ensure!(
            roles.contains(&(tool, false)) && roles.contains(&(tool, true)),
            "Missing RS006 acceptance or refusal for {tool}"
        );
    }
    Ok(())
}

fn scenarios(fixture: &Path) -> AnyhowResult<Vec<Scenario>> {
    let matrix = fixture.join("expected.json");
    let bytes = bounded_bytes(&matrix, 1024 * 1024)?;
    ensure!(
        hex::encode(Sha256::digest(&bytes)) == MATRIX,
        "Unreviewed compiler argument matrix"
    );
    let mut scenarios = decode::<Vec<Scenario>>(bytes.as_slice())?;
    // Keep the frozen lint matrix intact. The last crate's rustc tail can
    // activate a private build without changing RUSTFLAGS or Cargo features.
    for (name, tail, reason) in [
        (
            "measurement-tail",
            &["--cfg", "ng_measurement"][..],
            "measurement_cfg",
        ),
        (
            "fault-tail",
            &["--cfg=ng_abort_test"][..],
            "fault_injection_cfg",
        ),
    ] {
        scenarios.push(Scenario {
            name: name.into(),
            argv: ["rustc", "--"]
                .into_iter()
                .chain(tail.iter().copied())
                .map(String::from)
                .collect(),
            environment: BTreeMap::new(),
            compiler: Vec::new(),
            clippy: Vec::new(),
            other: vec![reason.into()],
        });
    }
    validate(&scenarios)?;
    Ok(scenarios)
}

/// Keep the decision from the actual wrapper, including the source and argument-file identities.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    receipt_sha256: String,
    source_sha256: String,
    compiler: PathBuf,
    test: bool,
    completed: bool,
    arguments: Vec<String>,
    suppressions: Vec<String>,
    clippy_suppressions: Vec<String>,
    findings: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Trial {
    name: String,
    control: ProcessOutcome,
    audited: ProcessOutcome,
    #[serde(deserialize_with = "Option::deserialize")]
    rejection: Option<String>,
    decisions: Vec<Decision>,
}

/// A versioned CLI result. Both isolated lanes must supply actual ordered command observations.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Report {
    schema_version: u8,
    trials: Vec<Trial>,
}

impl Report {
    /// Verify the observed roles before discarding machine-specific paths and clocks for comparison.
    pub(crate) fn review(&self, root: &Path) -> AnyhowResult<String> {
        let fixture = root.join(FIXTURE);
        let registered = scenarios(&fixture)?;
        self.reconcile(&registered, &digest(&fixture.join("src/lib.rs"))?)
    }

    fn reconcile(&self, registered: &[Scenario], source: &str) -> AnyhowResult<String> {
        ensure!(
            self.schema_version == 1 && self.trials.len() == registered.len(),
            "Incomplete RS006 execution"
        );
        let mut seen = BTreeSet::new();
        let mut previous = 0;
        let mut behavior = Transcript::default();
        for (trial, expected) in self.trials.iter().zip(registered) {
            let tool = expected.tool()?;
            let (operation, args) = expected.argv.split_first().context("No Cargo operation")?;
            let (program, command) = trial
                .control
                .argv
                .split_first()
                .context("No Cargo launch")?;
            let cargo = Path::new(program);
            ensure!(
                trial.name == expected.name
                    && cargo.is_absolute()
                    && cargo.ends_with("cargo")
                    && command.iter().map(String::as_str).eq([
                        operation.as_str(),
                        "--locked",
                        "--offline",
                        "--message-format=json"
                    ]
                    .into_iter()
                    .chain(args.iter().map(String::as_str)))
                    && trial.control.argv == trial.audited.argv
                    && trial.control.cwd == trial.audited.cwd,
                "Wrong command or order for RS006 {}",
                expected.name
            );
            trial
                .control
                .confirmed_exit(Path::new("independent"), ExitPolicy::Command)?;
            if expected.refusal() {
                trial
                    .audited
                    .confirmed_refusal(Path::new("observed-cargo"), 101)?;
            } else {
                trial
                    .audited
                    .confirmed_exit(Path::new("observed-cargo"), ExitPolicy::Command)?;
            }
            for command in [&trial.control, &trial.audited] {
                ensure!(
                    command.monotonic_ns.start >= previous
                        && command.log.as_ref().and_then(|log| log.path.parent())
                            == Some(&command.cwd.join(&expected.name)),
                    "Replayed, overlapping or foreign RS006 process for {}",
                    expected.name
                );
                previous = command.monotonic_ns.end;
            }
            let mut findings = expected.other.clone();
            if !expected.compiler.is_empty() {
                findings.push("compiler_lint_suppression".into());
            }
            if !expected.clippy.is_empty() {
                findings.push("clippy_lint_suppression".into());
            }
            let response = expected
                .environment
                .get("RUSTFLAGS")
                .is_some_and(|s| s == "@audit.rsp");
            let files = response
                .then(|| hex::encode(Sha256::digest(RESPONSE)))
                .into_iter()
                .collect::<Vec<_>>();
            let mut modes = BTreeSet::new();
            for row in &trial.decisions {
                ensure!(
                    is_sha256(&row.receipt_sha256)
                        && seen.insert(&row.receipt_sha256)
                        && row.source_sha256 == source
                        && row.compiler.is_absolute()
                        && row.compiler.ends_with(tool)
                        && trial.rejection.as_ref()
                            == expected.refusal().then_some(&row.receipt_sha256)
                        && row.completed != expected.refusal()
                        && row.suppressions == expected.compiler
                        && row.clippy_suppressions == expected.clippy
                        && row.arguments == files
                        && row.findings == findings
                        && modes.insert(row.test),
                    "Unbound or repeated compiler decision for {}",
                    expected.name
                );
            }
            ensure!(
                modes.contains(&false) && modes.contains(&true) != expected.refusal(),
                "Missing or unexpected compiler mode for {}",
                expected.name
            );
            // The two compilers may finish normal and test units in either order.
            // All suppression and source fields have already matched the independent registry.
            serde_json::to_writer(
                &mut behavior,
                &(
                    &trial.name,
                    command,
                    trial.control.facts.exit_code,
                    trial.audited.facts.exit_code,
                    modes,
                    &findings,
                    source,
                ),
            )?;
        }
        Ok(behavior.finish())
    }
}

fn compiler(tool: &str, work: &Path) -> AnyhowResult<CommandSpec> {
    let mut spec = CommandSpec::tool(tool, work, Duration::from_secs(90))?;
    spec.inherit(&["HOME", "CARGO_HOME", "RUSTUP_HOME"]);
    spec.command()
        .env("RUSTUP_TOOLCHAIN", env!("CARGO_PKG_RUST_VERSION"))
        .env("CARGO_BUILD_JOBS", "1");
    Ok(spec)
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
    fs::write(&response, RESPONSE)?;
    let mut lock = compiler("cargo", &work)?;
    lock.command().args(["generate-lockfile", "--offline"]);
    lock.run(&run, &work.join("lock"), &[])?.require_success()?;
    let driver = Driver::prepare(&root, &work, &run)?;
    let mut trials = Vec::with_capacity(scenarios.len());
    for scenario in &scenarios {
        let dir = work.join(&scenario.name);
        let receipts = dir.join("receipts");
        let target = dir.join("observed");
        fs::create_dir(&dir)?;
        let (action, args) = scenario
            .argv
            .split_first()
            .context("Missing compiler operation")?;
        let tool = scenario.tool()?;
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
        let control = build(&dir.join("control"))?.run(&run, &dir.join("independent"), &[])?;
        control.require_success()?;
        control.original_logs(&dir.join("independent"))?;
        let mut audited = build(&target)?;
        driver.attach(&work, &receipts, &mut audited)?;
        let result = audited.run(&run, &dir.join("observed-cargo"), &[])?;
        let (events, stderr) = result.original_logs(&dir.join("observed-cargo"))?;
        let (rows, rejection) = if scenario.refusal() {
            let rows = records(&receipts, &driver.registry.sha256)?;
            let (path, (hash, _)) = rows.first_key_value().context("Missing compiler refusal")?;
            let diagnostic = format!(
                "RS006 rejected the compiler arguments of lint-receipt-fixture (receipt {})",
                path.display()
            );
            ensure!(
                fs::read_to_string(&stderr.path)?
                    .lines()
                    .any(|line| line.ends_with(&diagnostic)),
                "Compiler rejected {} for another reason",
                scenario.name
            );
            let refusal = hash.clone();
            (rows, Some(refusal))
        } else {
            result.require_success()?;
            let audit = Audit {
                workspace: &work,
                products: &target,
                intermediates: &target,
                compiler: tool,
            };
            let verified = audit.verify(&events.path, &receipts, &driver.registry.path)?;
            ensure!(
                verified.fresh == 0,
                "The cold fixture did not compile the registered units"
            );
            (verified.receipts, None)
        };
        let mut decisions = Vec::with_capacity(rows.len());
        for (receipt_sha256, row) in rows.into_values() {
            ensure!(
                row.package == "lint-receipt-fixture"
                    && row.package_directory.as_os_str().is_empty()
                    && row.crate_name == "lint_receipt_fixture"
                    && row.crate_root == work.join("src/lib.rs")
                    && row.compiler.canonicalize()? == row.compiler,
                "Wrong compiler or fixture owner for {}",
                scenario.name
            );
            decisions.push(Decision {
                receipt_sha256,
                source_sha256: row.crate_root_sha256,
                compiler: row.compiler,
                completed: row.completed,
                test: row.test,
                arguments: row.argument_file_sha256,
                suppressions: row
                    .suppressions
                    .into_iter()
                    .map(|item| item.setting)
                    .collect(),
                clippy_suppressions: row
                    .clippy_suppressions
                    .into_iter()
                    .map(|item| item.setting)
                    .collect(),
                findings: row.findings,
            });
        }
        trials.push(Trial {
            name: scenario.name.clone(),
            control,
            audited: result,
            rejection,
            decisions,
        });
    }
    let report = Report {
        schema_version: 1,
        trials,
    };
    report.reconcile(
        &scenarios,
        original
            .get(Path::new("src/lib.rs"))
            .context("No compiler source")?,
    )?;
    driver.verify()?;
    ensure!(
        digest(&response)? == hex::encode(Sha256::digest(RESPONSE)),
        "Changed compiler argument file"
    );
    for (name, sha) in original {
        ensure!(
            sha == digest(&fixture.join(&name))? && sha == digest(&work.join(&name))?,
            "Compiler fixture changed during qualification"
        );
    }
    scratch.close()?;
    run.check_active()?;
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &report)?;
    output.write_all(b"\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Normal and refused compiler exits have independent expectations and non-overlapping clocks.
    use super::{scenarios, validate, Report, Scenario, FIXTURE};
    use crate::{verify::evidence::decode, workspace_root};
    use anyhow::{Context, Result as AnyhowResult};
    use serde_json::{json, Value};

    #[test]
    fn registration_requires_unique_commands_and_both_compiler_roles() -> AnyhowResult<()> {
        let fixture = workspace_root()?.join(FIXTURE);
        let mut cases = scenarios(&fixture)?;
        assert!(validate(&[]).is_err());
        let mut extra: Scenario = decode(br#"{"name":"warning","argv":["check"],
            "environment":{"RUSTFLAGS":"--cap-lints=allow"},"compiler":["--cap-lints=allow"],"clippy":[],"other":[]}"#.as_slice())?;
        cases.push(extra);
        validate(&cases)?;
        extra = cases.pop().context("No extension")?;
        extra.name = "direct".into();
        cases.push(extra);
        assert!(validate(&cases).is_err());
        cases.pop();
        cases.retain(|row| row.name != "clippy");
        assert!(validate(&cases).is_err());
        let mut cases = scenarios(&fixture)?;
        let first = cases.first_mut().context("Empty registration")?;
        first.argv.push("--help".into());
        assert!(validate(&cases).is_err());
        Ok(())
    }

    /// An independent pair of known original scenarios suffices to exercise the decision boundary.
    #[test]
    fn compiler_processes_cannot_be_reordered_reused_or_relabelled() -> AnyhowResult<()> {
        let mut cases = scenarios(&workspace_root()?.join(FIXTURE))?;
        cases.retain(|row| matches!(row.name.as_str(), "direct" | "cap"));
        let hash = "a".repeat(64);
        let command = |name: &str, role: &str, second: u64, exit: i32| {
            let mut argv = vec![
                "/bin/cargo",
                "check",
                "--locked",
                "--offline",
                "--message-format=json",
            ];
            if name == "direct" {
                argv.push("--all-targets");
            }
            let stem = format!("/run/{name}/{role}");
            json!({"state":if exit==0 {"PASSED"}else{"FAILED"},"exit_code":exit,"termination_signal":null,
                "external_signal":null,"environment_stop":null,"runner_error":null,"cleanup_error":null,
                "unretired_group_members_after_leader_exit":[],"term_sent":false,"kill_sent":false,
                "argv":argv,"cwd":"/run","at_utc":"2026-12-17T01:00:00Z","elapsed_seconds":1.0,
                "monotonic_ns":{"start":second*1_000_000_000,"end":(second+1)*1_000_000_000},
                "free_bytes_at_start":null,"minimum_free_bytes":null,
                "log":{"bytes":100,"path":format!("{stem}.stdout"),"sha256":hash},
                "stderr":{"bytes":120,"path":format!("{stem}.stderr"),"sha256":hash}})
        };
        let decision = |id: &str, test: bool| {
            json!({"receipt_sha256":id.repeat(64),"source_sha256":hash,"compiler":"/tools/rustc",
            "test":test,"completed":true,"arguments":[],"suppressions":[],"clippy_suppressions":[],"findings":[]})
        };
        let mut refused = decision("3", false);
        refused["completed"] = json!(false);
        refused["suppressions"] = json!(["--cap-lints=warn"]);
        refused["findings"] = json!(["compiler_lint_suppression"]);
        let original = json!({"schema_version":1,"trials":[
            {"name":"direct","control":command("direct","independent",1,0),
                "audited":command("direct","observed-cargo",2,0),"rejection":null,
                "decisions":[decision("1",false),decision("2",true)]},
            {"name":"cap","control":command("cap","independent",3,0),
                "audited":command("cap","observed-cargo",4,101),"rejection":"3".repeat(64),"decisions":[refused]}
        ]});
        let verify = |row: &Value| -> AnyhowResult<String> {
            let report: Report = decode(serde_json::to_vec(row)?.as_slice())?;
            report.reconcile(&cases, &hash)
        };
        let expected = verify(&original)?;
        let mut parallel = original.clone();
        parallel["trials"][0]["decisions"]
            .as_array_mut()
            .context("No modes")?
            .reverse();
        assert_eq!(verify(&parallel)?, expected);
        for (path, value) in [
            ("/trials/0/name", json!("another")),
            ("/trials/0/decisions/0/test", json!(true)),
            (
                "/trials/0/decisions/1/receipt_sha256",
                json!("1".repeat(64)),
            ),
            ("/trials/0/decisions", json!([decision("1", false)])),
            ("/trials/0/audited/argv/1", json!("clippy")),
            (
                "/trials/0/audited",
                command("direct", "observed-cargo", 1, 0),
            ),
            ("/trials/1/audited", command("cap", "observed-cargo", 4, 0)),
            ("/trials/1/control/cleanup_error", json!("failed")),
            ("/trials/1/decisions/0/source_sha256", json!("b".repeat(64))),
            (
                "/trials/1/decisions/0/findings",
                json!(["cargo_warnings_disabled"]),
            ),
            ("/trials/1/rejection", Value::Null),
        ] {
            let mut altered = original.clone();
            *altered.pointer_mut(path).context("Missing fixture field")? = value;
            assert!(verify(&altered).is_err(), "{path}");
        }
        Ok(())
    }
}
