//! Compare two ordinary Release sessions around one isolated, observed SIGABRT.
use super::{
    injection::{FaultInput, Staged},
    Retirement, Slot,
};
use crate::{
    build_artifacts::is_sha256,
    package::native::{ImageKind, Target},
    verify::{
        abi::digest,
        cargo,
        evidence::{self, read_json, Fingerprint},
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

const TRIGGER: &str = "allow-abort";
const PANIC: &str = "controlled Release panic after readiness";
const DATABASE: &str = "data/ng-gateway.db";
const CLEAN_EXIT: &str = "data/ng-gateway.db.last-exit.json";
const WINDOW: Duration = Duration::from_secs(35);

pub(super) struct Fault {
    path: PathBuf,
    hash: String,
    events: String,
    input: FaultInput,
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
        ]);
        let staged = Staged::prepare(root, &mut command)?;
        let outcome = command.run(run, &dir.join("fault-compiler"), &[])?;
        outcome.require_success()?;
        let log = outcome.log.context("Fault build produced no events")?;
        let input = staged.finish(root)?;
        Self::inspect(root, &roots.products, &log.path, input)
    }

    fn inspect(
        root: &Path,
        product: &Path,
        events: &Path,
        input: FaultInput,
    ) -> AnyhowResult<Self> {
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
                && record["profile"]["debug_assertions"] == false
                && record["profile"]["opt_level"] == "s"
                && record["features"] == json!([])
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
            input,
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
                            matches!(Slot::deserialize(&rows[0])?, Slot(0, _, None)),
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Process<'a> {
    pid: i32,
    readback: Vec<Slot>,
    #[serde(borrow)]
    executable_sha256: Fingerprint<'a>,
    #[serde(rename = "stdout_sha256")]
    _stdout: Fingerprint<'a>,
    #[serde(rename = "stderr_sha256")]
    _stderr: Fingerprint<'a>,
    exit: i32,
    process: ProcessFacts,
    state: TerminalState,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sessions<'a> {
    #[serde(borrow)]
    original: Process<'a>,
    aborted: Process<'a>,
    recovered: Process<'a>,
}

/// Only the original binary may recover the unconfirmed run. A normal exit 6 is not a signal.
pub(in crate::verify) fn verify(record: &Value, host: &str) -> AnyhowResult<()> {
    let input = FaultInput::deserialize(&record["fault_input"])?;
    input.verify(&crate::workspace_root()?.canonicalize()?)?;
    u64::deserialize(&record["db_device"])?;
    ensure!(
        u64::deserialize(&record["db_inode"])? > 0
            && is_sha256(host)
            && ["config_sha256", "cargo_events_sha256"]
                .iter()
                .all(|&k| evidence::valid_hash(&record[k])),
        "Missing lifecycle inputs"
    );
    let rows = Sessions::deserialize(&record["processes"])?;
    for (stage, item) in [
        (Stage::Original, &rows.original),
        (Stage::Aborted, &rows.aborted),
        (Stage::Recovered, &rows.recovered),
    ] {
        let executable = <&str>::from(item.executable_sha256);
        let (policy, state, code) = if stage == Stage::Aborted {
            ensure!(
                executable != host && item.process.termination_signal == Some(libc::SIGABRT),
                "Missing real SIGABRT"
            );
            (ExitPolicy::Command, TerminalState::Failed, -libc::SIGABRT)
        } else {
            ensure!(executable == host, "Ordinary host was substituted");
            (ExitPolicy::Service, TerminalState::Passed, 0)
        };
        ensure!(
            item.exit == code
                && item.process.exit_code == Some(code)
                && item.process.verdict(policy)? == state
                && item.state == state
                && item.pid > 1,
            "Wrong termination during {}",
            stage.name()
        );
    }
    // A zero publication count is sealed. An interrupted predecessor has no watermark.
    let (
        [Slot(0, first, None)],
        [Slot(0, fault, None), Slot(1, prior, Some(_))],
        [Slot(0, recovered, None), Slot(1, unconfirmed, None)],
    ) = (
        rows.original.readback.as_slice(),
        rows.aborted.readback.as_slice(),
        rows.recovered.readback.as_slice(),
    )
    else {
        anyhow::bail!("Unexpected lifecycle journal rotation")
    };
    ensure!(
        first == prior
            && fault == unconfirmed
            && first != fault
            && first != recovered
            && fault != recovered,
        "Unconfirmed process run lost or incorrectly sealed"
    );
    Retirement::deserialize(&record["original_exit"])?.verify(*first)?;
    Retirement::deserialize(&record["final_exit"])?.verify(*recovered)
}

pub(super) fn exercise(
    dir: &Path,
    host: &Path,
    fault: &Fault,
    peer: &Peer,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let budget = run.bounded(Duration::from_secs(240))?;
    let host_sha = digest(host)?;
    ensure!(
        host_sha != fault.hash && fault.hash == digest(&fault.path)?,
        "Untrusted fault host"
    );
    fs::create_dir(dir)?;
    let port = peer.select_port(dir, &budget)?;
    let config = dir.join("gateway.toml");
    fs::write(&config,format!("[general]\nruntime_dir={}\n[web]\nhost=\"127.0.0.1\"\nport={port}\n[web.ui]\nenabled=false\n",
        serde_json::to_string(dir)?))?;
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
    let Slot(_, first, _) = Slot::deserialize(&original["readback"][0])?;
    Retirement::deserialize(&exit)?.verify(first)?;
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
            && host_sha == digest(host)?
            && fault.hash == digest(&fault.path)?,
        "Lifecycle inputs changed"
    );
    let report = json!({"db_inode":meta.ino(),"db_device":meta.dev(),"config_sha256":experiment.sha256,
        "cargo_events_sha256":fault.events,"fault_input":fault.input,"original_exit":exit,
        "processes":{"original":original,"aborted":aborted,"recovered":recovered},"final_exit":final_exit});
    verify(&report, &host_sha)?;
    budget.check_active()?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::{super::injection::tests, verify};
    use anyhow::{Context, Result as AnyhowResult};
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn a_signal_cannot_seal_an_aborted_run_or_supply_another_retirement() -> AnyhowResult<()> {
        let host = "a".repeat(64);
        let hash = "b".repeat(64);
        let [first, fault, last] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let command = |pid: u32, abort: bool, readback| {
            let code = if abort { -libc::SIGABRT } else { 0 };
            json!({"pid":pid,"readback":readback,"executable_sha256":if abort { &hash } else { &host },
                "exit":code,"stdout_sha256":hash,"stderr_sha256":hash,"state":if abort {"FAILED"} else {"PASSED"},
                "process":{"exit_code":code,"term_sent":!abort,"kill_sent":false,"runner_error":null,
                    "cleanup_error":null,"environment_stop":null,"termination_signal":abort.then_some(libc::SIGABRT),
                    "external_signal":null,"unretired_group_members_after_leader_exit":[]}})
        };
        let input = tests::example()?;
        let record = json!({"db_inode":9,"db_device":8,"config_sha256":hash,"fault_input":input,
            "cargo_events_sha256":hash,
            "original_exit":{"run_id":first,"outcome":"clean","deliveries":null},
            "final_exit":{"run_id":last,"outcome":"clean","deliveries":{"captured":1,
                "applied_locally":1,"broker_acknowledged":0,"transport_flushed":0,
                "not_applicable":0,"rejected":0,"unconfirmed":0}},
            "processes":{
                "original":command(101,false,json!([[0,first,null]])),
                "aborted":command(102,true,json!([[0,fault,null],[1,first,0]])),
                "recovered":command(103,false,json!([[0,last,null],[1,fault,null]]))}});
        verify(&record, &host)?;
        let mut accepted = Vec::new();
        for (field, value) in [
            ("/fault_input", json!(null)),
            ("/fault_input/staged_sha256", json!(hash)),
            ("/fault_input/module_sha256", json!(hash)),
            ("/fault_input/arguments/1", json!("ng_driver_iec61850")),
            ("/final_exit/run_id", json!(fault)),
            ("/final_exit/deliveries/unconfirmed", json!(1)),
            ("/original_exit/deliveries", json!([])),
            ("/processes/aborted/exit", json!(6)),
            ("/processes/aborted/readback/1/2", json!(null)),
            ("/processes/recovered/readback/1/2", json!(0)),
            (
                "/processes/recovered/readback/1/1",
                json!(fault.simple().to_string()),
            ),
            ("/processes/original/pid", json!(u64::MAX)),
            ("/db_device", json!(null)),
            ("/config_sha256", json!(null)),
        ] {
            let mut changed = record.clone();
            *changed.pointer_mut(field).context("No abort field")? = value;
            if verify(&changed, &host).is_ok() {
                accepted.push(field);
            }
        }
        assert!(
            accepted.is_empty(),
            "Accepted unrelated process facts: {accepted:?}"
        );
        Ok(())
    }
}
