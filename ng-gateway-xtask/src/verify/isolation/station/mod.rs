//! The commissioning test requires real root ownership and two private tmpfs mounts.
//! Never run it in the unprivileged compiler or against a developer installation.
use self::journey::Journey;
use super::{
    experiment::Environment,
    invocation::Invocation,
    origin::{Captured, Phase},
    trace::{self, Scope},
};
use crate::{
    build_artifacts::is_sha256,
    verify::{
        abi::digest,
        cargo,
        execution::{CommandSpec, RunContext},
        terminal::{self, ExitPolicy, ProcessFacts, TerminalState},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use rustix::process as unix_process;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{env, fs, os::unix::fs::PermissionsExt, path::Path, time::Duration};

mod journey;

pub(super) const PROGRAM: &str = "ng-gateway-device-label";
const SUITE: &str = "commissioning";
const TEST: &str = "private_station_cli";
const TOOL: &str = "ng-gateway-xtask";

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    program: String,
    harness: String,
    verifier: String,
}

impl Selection {
    fn read(dir: &Path) -> AnyhowResult<Self> {
        let file = |name: &str| -> AnyhowResult<String> {
            let path = dir.join(name);
            ensure!(
                path.canonicalize()? == path
                    && path.is_file()
                    && path.metadata()?.permissions().mode() & 0o111 != 0,
                "Missing or redirected QA artifact"
            );
            digest(&path)
        };
        ensure!(
            dir.read_dir()?.count() == 3,
            "Unexpected material in private station"
        );
        Ok(Self {
            program: file(PROGRAM)?,
            harness: file(SUITE)?,
            verifier: file(TOOL)?,
        })
    }

    pub(super) fn stage(root: &Path, events: &Path, tool: &Path, out: &Path) -> AnyhowResult<Self> {
        let crate_dir = root.join("deploy/linux/scripts/factory/device-label");
        let manifest = crate_dir.join("Cargo.toml");
        let built = cargo::events(events)?;
        fs::create_dir(out)?;
        for (name, kind, src) in [
            (PROGRAM, "bin", "src/main.rs"),
            (SUITE, "test", "tests/commissioning.rs"),
        ] {
            let mut programs = built.iter().filter(|record| {
                record["reason"] == "compiler-artifact"
                    && record["manifest_path"] == json!(manifest)
                    && record["target"]["name"] == name
                    && record["target"]["src_path"] == json!(crate_dir.join(src))
                    && record["target"]["kind"] == json!([kind])
                    && record["profile"]["test"] == (kind == "test")
            });
            let record = programs.next().context("No selected QA artifact")?;
            let path = Path::new(
                record["executable"]
                    .as_str()
                    .context("No executable QA tool")?,
            );
            ensure!(
                programs.next().is_none()
                    && path.starts_with(root.join("target/debug"))
                    && path.canonicalize()? == path
                    && path.is_file(),
                "Ambiguous or foreign QA tool"
            );
            fs::copy(path, out.join(name))?;
            ensure!(
                digest(path)? == digest(&out.join(name))?,
                "Changed QA artifact"
            );
        }
        fs::copy(tool, out.join(TOOL))?;
        ensure!(
            digest(tool)? == digest(&out.join(TOOL))?,
            "Replaced QA verifier"
        );
        Self::read(out)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    environment: Environment,
    run: String,
    attempt: String,
    selection: Selection,
    command: Vec<String>,
    process: ProcessFacts,
    stdout: String,
    trace: Captured,
    journey: Journey,
}

fn arguments() -> [&'static str; 5] {
    [
        "/tool/commissioning",
        "--ignored",
        "--exact",
        TEST,
        "--test-threads=1",
    ]
}

impl Record {
    fn check(&self) -> AnyhowResult<()> {
        let mut lines = self.stdout.lines().filter(|line| !line.is_empty());
        ensure!(
            self.command == arguments()
                && self.process.verdict(ExitPolicy::Command)? == TerminalState::Passed
                && lines.next() == Some("running 1 test")
                && lines.next() == Some("test private_station_cli ... ok")
                && lines.next().is_some_and(|s| s.starts_with(
                    "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;"
                ))
                && lines.next().is_none(),
            "Missing exact private station execution"
        );
        self.trace.verify(
            Phase::Station,
            self.environment,
            self.trace.instance(),
            &self.selection.verifier,
        )?;
        let history = &self.trace.history;
        history.verify(Scope::Core)?;
        ensure!(
            history.programs.len() == 2
                && history.programs.get(SUITE) == Some(&1)
                && history.attempts == history.completed
                && history.inspected == 2,
            "Unrelated commissioning child, hidden interpreter or missing CLI"
        );
        self.journey.verify(history)
    }
}

pub(super) fn execute(environment: Environment, batch: &Invocation) -> AnyhowResult<Value> {
    let dir = Path::new("/tool");
    ensure!(
        cfg!(target_os = "linux")
            && unix_process::geteuid().is_root()
            && Path::new("/.dockerenv").is_file()
            && !Path::new("/var/run/docker.sock").try_exists()?
            && env::current_exe()?.canonicalize()? == dir.join(TOOL)
            && fs::read_dir("/sys/class/net")?
                .all(|item| item.is_ok_and(|e| e.file_name() == "lo")),
        "Commissioning requires a disconnected private Linux QA guest"
    );
    let mounts = fs::read_to_string("/proc/self/mountinfo")?;
    for name in ["/", "/tool", "/var/lib/ng-gateway", "/qa"] {
        let mut matching = mounts
            .lines()
            .filter(|l| l.split_ascii_whitespace().nth(4) == Some(name));
        let mount = matching.next().context("Missing private mount")?;
        let flags = mount
            .split_ascii_whitespace()
            .nth(5)
            .context("Missing QA mount options")?;
        ensure!(
            matching.next().is_none()
                && match name {
                    "/" | "/tool" => flags.split(',').any(|flag| flag == "ro"),
                    _ => mount.contains(" - tmpfs ") && fs::read_dir(name)?.next().is_none(),
                },
            "Unsafe or occupied QA mount"
        );
    }
    let selection = Selection::read(dir)?;
    let run = RunContext::install()?;
    let scratch = tempfile::tempdir_in("/tmp")?;
    let base = scratch.path().canonicalize()?;
    let traces = base.join("processes");
    fs::create_dir(&traces)?;
    let mut spec = CommandSpec::tool("strace", &base, Duration::from_secs(60))?;
    spec.command()
        .args(["-ff", "-v", "-s", "131072", "-e", "trace=%process", "-o"])
        .arg(traces.join("exec"))
        .arg("--")
        .args(arguments())
        .env("CARGO_BIN_EXE_ng-gateway-device-label", dir.join(PROGRAM));
    let observed = spec.run(&run, &base.join("run"), &[])?;
    ensure!(
        observed.state == TerminalState::Passed,
        "Private commissioning process failed"
    );
    let (log, stderr) = observed.original_logs(&base.join("run"))?;
    let stdout = terminal::log(&log.path)?;
    ensure!(
        log.bytes <= 4096 && log.sha256 == digest(&log.path)? && selection == Selection::read(dir)?,
        "Replaced station tool or terminal"
    );
    let trace = Captured::read(&traces, Phase::Station, environment, &run)?;
    let journey = Journey::capture(&traces, &stderr.path, &trace.history)?;
    let proof = Record {
        environment,
        run: batch.run.clone(),
        attempt: batch.attempt.clone(),
        selection,
        command: arguments().into_iter().map(str::to_owned).collect(),
        process: observed.facts,
        stdout,
        trace,
        journey,
    };
    proof.check()?;
    scratch.close()?;
    Ok(serde_json::to_value(proof)?)
}

pub(super) fn verify(item: &Value, environment: Environment) -> AnyhowResult<()> {
    let evidence = Record::deserialize(&item["station"])?;
    let core = &item["core"];
    ensure!(
        evidence.environment == environment
            && core["run"] == evidence.run
            && core["attempt"] == evidence.attempt
            && Selection::deserialize(&core["station"])? == evidence.selection
            && [
                &evidence.selection.program,
                &evidence.selection.harness,
                &evidence.selection.verifier
            ]
            .iter()
            .all(|id| is_sha256(id))
            && evidence.selection.program != evidence.selection.harness
            && core["verifier_sha256"] == evidence.selection.verifier,
        "Unrelated commissioning binary, caller or attempt"
    );
    evidence.check()
}

#[cfg(test)]
#[path = "../../../../tests/unit/commissioning_order.rs"]
mod tests;
