//! Compare two ordinary Release sessions around one isolated, observed SIGABRT.
use crate::{
    package::native::{ImageKind, Target},
    verify::{
        abi::digest,
        cargo,
        evidence::read_json,
        execution::{build_jobs, storage::CargoRoots, CommandSpec, RunContext, ServiceExit},
        peer::Peer,
        terminal::{ExitPolicy, ProcessFacts, TerminalState},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};
use uuid::Uuid;

const TRIGGER: &str = "allow-abort";
const PANIC: &str = "controlled Release panic after readiness";
const DATABASE: &str = "data/ng-gateway.db";
const CLEAN_EXIT: &str = "data/ng-gateway.db.last-exit.json";
const WINDOW: Duration = Duration::from_secs(35);

pub(super) struct Fault {
    path: PathBuf,
    hash: String,
    events: String,
}

impl Fault {
    pub(super) fn build(root: &Path, dir: &Path, run: &RunContext) -> AnyhowResult<Self> {
        let product = dir.join("fault-product");
        fs::create_dir(&product)?;
        let roots = CargoRoots::select(product, root.join("target"))?;
        let mut command = CommandSpec::cargo(root, Duration::from_secs(1800))?;
        roots.configure(&mut command);
        command.inherit(&[
            "NG_UI_ARTIFACT_STORE",
            "NG_UI_ARTIFACT_TREE",
            "PROTOC",
            "PKG_CONFIG_PATH",
            "SDKROOT",
            "CC",
            "CXX",
            "AR",
        ]);
        command.command().args([
            "rustc",
            "--locked",
            "--offline",
            "--profile",
            "fault-injection",
            "-j",
            build_jobs(),
            "-p",
            "ng-gateway-bin",
            "--bin",
            "ng-gateway-bin",
            "--message-format=json-render-diagnostics",
            "--",
            "--cfg",
            "ng_abort_test",
        ]);
        let outcome = command.run(run, &dir.join("fault-compiler"), &[])?;
        outcome.require_success()?;
        let log = outcome.log.context("Fault build produced no events")?;
        Self::inspect(root, &roots.products, &log.path)
    }

    fn inspect(root: &Path, product: &Path, events: &Path) -> AnyhowResult<Self> {
        let sha = digest(events)?;
        let list = cargo::events(events)?;
        let mut targets = list.iter().filter(|r| {
            r["reason"] == "compiler-artifact"
                && r["target"]["name"] == "ng-gateway-bin"
                && r["executable"].is_string()
        });
        let record = targets.next().context("Missing fault executable")?;
        let path = product.join("fault-injection/ng-gateway-bin");
        ensure!(
            targets.next().is_none()
                && record["executable"] == json!(path)
                && record["manifest_path"] == json!(root.join("ng-gateway-bin/Cargo.toml"))
                && record["profile"]["test"] == false
                && record["target"]["src_path"] == json!(root.join("ng-gateway-bin/src/main.rs"))
                && record["target"]["kind"] == json!(["bin"])
                && record["filenames"] == json!([path])
                && path.canonicalize()? == path
                && digest(events)? == sha,
            "Unrelated or untrusted fault executable"
        );
        Target::host()?.verify(&mut File::open(&path)?, ImageKind::Program)?;
        let hash = digest(&path)?;
        Ok(Self {
            path,
            hash,
            events: sha,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Original,
    Aborted,
    Recovered,
}
impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Aborted => "aborted",
            Self::Recovered => "recovered",
        }
    }
}

struct Experiment<'a> {
    work: &'a Path,
    peer: &'a Peer,
    database: PathBuf,
    file_id: (u64, u64),
    config: PathBuf,
    sha256: String,
}

impl Experiment<'_> {
    fn runs(&self, run: &RunContext, stage: Stage) -> AnyhowResult<Value> {
        let file = self.database.symlink_metadata()?;
        let (device, inode) = self.file_id;
        ensure!(
            file.is_file() && (file.dev(), file.ino()) == self.file_id,
            "Replacement lifecycle database"
        );
        let mut command = self.peer.command(self.work, Duration::from_secs(5))?;
        command.command().arg("gateway-runs");
        let outcome = command.run(
            run,
            &self.work.join(format!("{}-journal", stage.name())),
            &serde_json::to_vec(&json!({"device":device,"inode":inode}))?,
        )?;
        outcome.require_success()?;
        read_json(&outcome.log.context("Missing live journal")?.path)
    }

    fn observe(&self, run: &RunContext, stage: Stage, program: &Path) -> AnyhowResult<Value> {
        let trigger = self.work.join(TRIGGER);
        let sha = digest(program)?;
        let source = stage.name();
        let mut command = CommandSpec::new(program, self.work, Duration::from_secs(70))?;
        command.command().arg("--config").arg(&self.config);
        let exit = if stage == Stage::Aborted {
            command
                .command()
                .env("NG_GATEWAY_ISOLATED_ABORT_TRIGGER", &trigger);
            ServiceExit::Abort(&trigger, WINDOW)
        } else {
            command.service_grace(WINDOW)?;
            ServiceExit::Success
        };
        let ((pid, rows), terminal) =
            command.with_service(run, &self.work.join(source), &[], exit, |scope, pid| {
                let ready = scope.bounded(Duration::from_secs(25))?;
                for i in 0..250 {
                    ready.check_active()?;
                    let mut probe = self.peer.command(self.work, Duration::from_secs(4))?;
                    probe.command().args(["gateway-health", "ready"]);
                    let state =
                        probe.run(&ready, &self.work.join(format!("{source}-ready-{i}")), &[])?;
                    state.require_success()?;
                    if read_json::<bool>(&state.log.context("No health response")?.path)? {
                        let rows = self.runs(&ready, stage)?;
                        ensure!(
                            rows[0][0] == 0 && rows[0][1].is_string() && rows[0][2].is_null(),
                            "Unconfirmed live installation"
                        );
                        return Ok((pid, rows));
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                anyhow::bail!("No scoped Gateway readiness")
            })?;
        let stderr = terminal
            .stderr
            .as_ref()
            .context("Missing termination output")?;
        let stdout = terminal.log.as_ref().context("Missing host output")?;
        if stage == Stage::Aborted {
            let text = fs::read(&stderr.path)?;
            ensure!(
                trigger.is_file() && text.windows(PANIC.len()).any(|w| w == PANIC.as_bytes()),
                "Missing deliberate panic marker"
            );
        }
        ensure!(
            sha == digest(program)? && self.sha256 == digest(&self.config)?,
            "Changed lifecycle executable or configuration"
        );
        Ok(
            json!({"pid":pid,"readback":rows,"executable_sha256":sha,"exit":terminal.facts.exit_code,
            "stdout_sha256":stdout.sha256,"stderr_sha256":stderr.sha256,"process":terminal.facts,"state":terminal.state}),
        )
    }
}

fn readback(slot: &Value, expected: u64) -> AnyhowResult<Uuid> {
    ensure!(
        slot.as_array().is_some_and(|r| r.len() == 3) && slot[0] == expected,
        "Missing process slot"
    );
    Ok(Uuid::parse_str(
        slot[1].as_str().context("No run identity")?,
    )?)
}

/// Only the original binary may recover the unconfirmed run. A normal exit 6 is not a signal.
pub(in crate::verify) fn verify(record: &Value, host: &str) -> AnyhowResult<()> {
    let rows = &record["processes"];
    for stage in [Stage::Original, Stage::Aborted, Stage::Recovered] {
        let item = &rows[stage.name()];
        let process = ProcessFacts::deserialize(&item["process"])?;
        let (policy, state, code) = if stage == Stage::Aborted {
            ensure!(
                item["executable_sha256"] != host
                    && crate::verify::evidence::valid_hash(&item["executable_sha256"])
                    && process.termination_signal == Some(libc::SIGABRT),
                "Missing real SIGABRT"
            );
            (ExitPolicy::Command, TerminalState::Failed, -libc::SIGABRT)
        } else {
            ensure!(
                item["executable_sha256"] == host,
                "Ordinary host was substituted"
            );
            (ExitPolicy::Service, TerminalState::Passed, 0)
        };
        ensure!(
            item["exit"] == code
                && process.exit_code == Some(code)
                && process.verdict(policy)? == state
                && item["state"] == json!(state)
                && item["pid"].as_u64().is_some_and(|p| p > 1)
                && crate::verify::evidence::valid_hash(&item["stdout_sha256"])
                && crate::verify::evidence::valid_hash(&item["stderr_sha256"]),
            "Wrong termination during {}",
            stage.name()
        );
    }
    let original = &rows["original"]["readback"];
    let fault = &rows["aborted"]["readback"];
    let after = &rows["recovered"]["readback"];
    let first = readback(&original[0], 0)?;
    let aborted = readback(&fault[0], 0)?;
    let recovered = readback(&after[0], 0)?;
    ensure!(
        original.as_array().is_some_and(|v| v.len() == 1)
            && fault.as_array().is_some_and(|v| v.len() == 2)
            && after.as_array().is_some_and(|v| v.len() == 2)
            && original[0][2].is_null()
            && fault[0][2].is_null()
            && after[0][2].is_null()
            && readback(&fault[1], 1)? == first
            && fault[1][2].is_u64()
            && readback(&after[1], 1)? == aborted
            && after[1][2].is_null()
            && first != aborted
            && first != recovered
            && aborted != recovered
            && record["db_inode"].as_u64().is_some_and(|n| n > 0)
            && record["original_exit"]["outcome"] == "clean"
            && record["original_exit"]["run_id"] == first.to_string()
            && record["final_exit"]["outcome"] == "clean"
            && record["final_exit"]["run_id"] == recovered.to_string()
            && crate::verify::evidence::valid_hash(&record["validator_sha256"])
            && crate::verify::evidence::valid_hash(&record["cargo_events_sha256"]),
        "Unconfirmed process run lost or incorrectly sealed"
    );
    Ok(())
}

pub(super) fn exercise(
    dir: &Path,
    host: &Path,
    validator: &Path,
    fault: &Fault,
    peer: &Peer,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let budget = run.bounded(Duration::from_secs(240))?;
    let host_sha = digest(host)?;
    let validator_sha = digest(validator)?;
    ensure!(
        host_sha != fault.hash && fault.hash == digest(&fault.path)?,
        "Untrusted fault host"
    );
    fs::create_dir(dir)?;
    let port = peer.select_port(dir, &budget)?;
    let config = dir.join("gateway.toml");
    fs::write(&config,format!("[general]\nruntime_dir={}\n[general.engineering]\nvalidator_path={}\n[web]\nhost=\"127.0.0.1\"\nport={port}\n[web.ui]\nenabled=false\n",
        serde_json::to_string(dir)?,serde_json::to_string(validator)?))?;
    let sha256 = digest(&config)?;
    let mut init = CommandSpec::new(host, dir, Duration::from_secs(35))?;
    init.command()
        .args(["--init-empty", "--config"])
        .arg(&config);
    init.run(&budget, &dir.join("init"), &[])?
        .require_success()?;
    let database = dir.join(DATABASE);
    let meta = database.symlink_metadata()?;
    ensure!(
        meta.is_file() && database.canonicalize()? == database,
        "Foreign database"
    );
    let experiment = Experiment {
        work: dir,
        peer,
        database,
        file_id: (meta.dev(), meta.ino()),
        config,
        sha256,
    };
    let path = dir.join(CLEAN_EXIT);
    let original = experiment.observe(&budget, Stage::Original, host)?;
    let exit: Value = read_json(&path)?;
    ensure!(
        exit["outcome"] == "clean" && exit["run_id"] == original["readback"][0][1],
        "Original host did not seal the right run"
    );
    let sha = digest(&path)?;
    let aborted = experiment.observe(&budget, Stage::Aborted, &fault.path)?;
    ensure!(
        digest(&path)? == sha,
        "An abort must not synthesize a new clean exit"
    );
    let recovered = experiment.observe(&budget, Stage::Recovered, host)?;
    let final_exit: Value = read_json(&path)?;
    let identity = experiment.database.symlink_metadata()?;
    ensure!(
        identity.is_file()
            && (identity.dev(), identity.ino()) == experiment.file_id
            && digest(validator)? == validator_sha
            && host_sha == digest(host)?
            && fault.hash == digest(&fault.path)?,
        "Lifecycle inputs changed"
    );
    let report = json!({"db_inode":meta.ino(),"db_device":meta.dev(),"config_sha256":experiment.sha256,
        "cargo_events_sha256":fault.events,"validator_sha256":validator_sha,"original_exit":exit,
        "processes":{"original":original,"aborted":aborted,"recovered":recovered},"final_exit":final_exit});
    verify(&report, &host_sha)?;
    budget.check_active()?;
    Ok(report)
}
