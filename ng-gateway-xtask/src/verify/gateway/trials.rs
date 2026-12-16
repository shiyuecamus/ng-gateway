//! Keep the runtime schedule, child status, received records and measurement selection together.
use super::{
    assembly::{Artifact, Assembly, Product},
    samples,
    workbook::{Batch, Input},
    Role, Window,
};
use crate::{
    build_artifacts,
    verify::{
        abi::digest,
        evidence::{read_json, valid_hash},
        execution::{CommandSpec, ProcessOutcome, RunContext},
        receipts,
        terminal::{self, TerminalState},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

const DIRECTORY: &str = "ng-gateway-xtask/verification/performance";
const STORAGE: u64 = 512 * 1024 * 1024;

pub(super) fn count(value: &Value) -> AnyhowResult<u64> {
    if let Some(n) = value.as_u64() {
        return Ok(n);
    }
    let text = value
        .as_str()
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .context("Expected a nonnegative counter")?;
    Ok(text.parse()?)
}

pub(super) struct Physical<'a> {
    pub(super) root: &'a Path,
    pub(super) batch: &'a Batch,
    pub(super) run: &'a RunContext,
    pub(super) window: Window,
    period_ms: u64,
    peer: Artifact,
    validator: Artifact,
    actor: PathBuf,
}

impl<'a> Physical<'a> {
    pub(super) fn open(
        root: &'a Path,
        batch: &'a Batch,
        run: &'a RunContext,
        peer: &Path,
        validator: &Path,
    ) -> AnyhowResult<Self> {
        let directory = root.join(DIRECTORY);
        let registry: Value = read_json(&directory.join("workloads.json"))?;
        let window: Window = serde_json::from_value(registry["observation"].clone())?;
        let period_ms =
            count(&registry["workloads"]["zero_rules"]["baseline_topology"]["period_ms"])?;
        ensure!(
            registry["schema_version"] == 1
                && period_ms == 100
                && window.warmup_seconds == 5
                && window.measurement_seconds == 20
                && registry["workloads"]["mapped_json"]["points"] == json!([1, 100, 1000]),
            "Changed physical measurement shape"
        );
        let actor = directory.join("admit-workbooks.mjs");
        ensure!(
            actor.canonicalize()? == actor && actor.is_file(),
            "Invalid physical actor"
        );
        Ok(Self {
            root,
            batch,
            run,
            window,
            period_ms,
            peer: Artifact::open(peer)?,
            validator: Artifact::open(validator)?,
            actor,
        })
    }

    pub(super) fn schedule(
        &self,
        assembly: &Assembly,
        source: &str,
        input: Input,
        points: u32,
    ) -> AnyhowResult<Value> {
        assembly.verify()?;
        self.peer.verify()?;
        self.validator.verify()?;
        ensure!(
            build_artifacts::is_sha256(source),
            "Missing physical source hash"
        );
        let mut schedule = json!({"role":assembly.role,"period_ms":self.period_ms,"points":points,
            "source_sha256":source,"align_peer_start":true,"runtime_storage_bytes":STORAGE,
            "host":assembly.get(Product::Host)?,"image":assembly.get(Product::Modbus)?,
            "peer":self.peer,"validator":self.validator,"channels":self.batch.channels(input)?});
        if assembly.role == Role::Candidate {
            schedule["gateway_contract"] = json!("installed-v2");
        }
        Ok(schedule)
    }

    /// The deployed workload receives fresh state, an exact program path and no personal configuration.
    pub(super) fn command(
        &self,
        dir: &Path,
        schedule: &Value,
        timeout: Duration,
    ) -> AnyhowResult<CommandSpec> {
        ensure!(
            dir.is_dir() && dir.canonicalize()? == dir,
            "Unowned observation directory"
        );
        let plan = dir.join("schedule.json");
        receipts::terminal(&plan, schedule)?;
        let mut spec = CommandSpec::tool("node", self.root, timeout)?;
        spec.command()
            .arg(&self.actor)
            .arg(plan)
            .arg(dir.join("output"))
            .env("HOME", dir)
            .env("TMPDIR", dir)
            .env("TEMP", dir)
            .env("TMP", dir);
        Ok(spec)
    }

    pub(super) fn record(&self, dir: &Path, result: &ProcessOutcome) -> AnyhowResult<()> {
        self.persist(dir, result)?;
        result.require_success()?;
        self.run.check_active()
    }

    /// Keep the original exit and both streams even when a narrowly allowed failure needs replay.
    pub(super) fn persist(&self, dir: &Path, result: &ProcessOutcome) -> AnyhowResult<()> {
        let mut summary = serde_json::to_value(result)?;
        summary["target"] = json!(self.root.join("target"));
        let name = dir.join("terminal.json");
        if let Err(e) = result.require_success() {
            summary["error"] = json!(format!("{e:#}"));
            if let Err(second) = receipts::terminal(&name, &summary) {
                return Err(e).context(format!("Write failed observation: {second:#}"));
            }
            return Ok(());
        }
        receipts::terminal(&name, &summary)
    }

    pub(super) fn verify(
        &self,
        dir: &Path,
        schedule: &Value,
        observed: &ProcessOutcome,
    ) -> AnyhowResult<Value> {
        let out = dir.join("output");
        let terminal = read_terminal(self.root, dir, schedule)?;
        let mut expected = serde_json::to_value(observed)?;
        expected["target"] = json!(self.root.join("target"));
        ensure!(
            terminal == expected && terminal["state"] == "PASSED",
            "Failed or replaced workload process"
        );
        Self::read_output(&out, schedule)
    }

    pub(super) fn read_output(out: &Path, schedule: &Value) -> AnyhowResult<Value> {
        let report: Value = read_json(&out.join("report.json"))?;
        ensure!(
            report["state"] == "PASSED"
                && report["source_sha256"] == schedule["source_sha256"]
                && report["role"] == schedule["role"]
                && report["points"] == schedule["points"]
                && report["configuration_sha256"] == digest(&out.join("gateway.toml"))?
                && valid_hash(&report["source_sha256"]),
            "Wrong role, source or runtime configuration"
        );
        samples::verify_host(out, &report)?;
        let mut artifacts = vec![
            &schedule["host"],
            &schedule["image"],
            &schedule["peer"],
            &schedule["validator"],
        ];
        let channels = schedule["channels"]
            .as_array()
            .context("No physical inputs")?;
        artifacts.extend(channels);
        for key in ["mapping", "dirty", "fanout"] {
            if let Some(image) = schedule[key].get("image") {
                artifacts.push(image);
            }
        }
        ensure!(
            report["artifacts"] == json!(artifacts),
            "The actor observed another artifact selection"
        );
        let retired: Value = read_json(&out.join("process-retirement.json"))?;
        let peers = retired["peers"].as_array().context("No peer retirement")?;
        ensure!(retired["gateway"]==json!({"code":0,"signal":null}) && peers.len()==channels.len()
            && peers.iter().enumerate().all(|(n,row)|*row==json!({"peer":format!("channel-{}-peer",n+1),"code":null,"signal":"SIGTERM","drain":true})),
            "The measured Gateway or physical peer did not retire normally");
        Ok(report)
    }
}

pub(super) fn read_terminal(root: &Path, dir: &Path, schedule: &Value) -> AnyhowResult<Value> {
    let input = dir.join("schedule.json");
    let out = dir.join("output");
    let terminal: Value = read_json(&dir.join("terminal.json"))?;
    TerminalState::read_command(&terminal)?;
    let args = serde_json::from_value::<Vec<String>>(terminal["argv"].clone())?;
    ensure!(
        terminal["target"] == json!(root.join("target"))
            && terminal["cwd"] == json!(root)
            && args.len() == 4
            && Path::new(&args[0]).is_absolute()
            && Path::new(&args[0]).file_name().is_some_and(|p| p == "node")
            && Path::new(&args[1]) == root.join(DIRECTORY).join("admit-workbooks.mjs")
            && Path::new(&args[2]) == input
            && Path::new(&args[3]) == out
            && read_json::<Value>(&input)? == *schedule,
        "Scheduled inputs or Gateway terminal changed"
    );
    for stream in ["log", "stderr"] {
        let log = &terminal[stream];
        let path =
            dir.join("actor")
                .with_extension(if stream == "log" { "stdout" } else { "stderr" });
        ensure!(
            path.canonicalize()? == path
                && path.is_file()
                && log["path"] == json!(path)
                && digest(&path)? == log["sha256"]
                && path.metadata()?.len()
                    == log["bytes"].as_u64().context("No command output length")?,
            "Changed workload process stream"
        );
    }

    terminal::measurement_end(&json!({"terminal":terminal}))?;
    Ok(terminal)
}

pub(super) fn interval(dir: &Path, terminal: &Value) -> AnyhowResult<Value> {
    let times = &terminal["monotonic_ns"];
    Ok(
        json!({"start_ns":times["start"],"end_ns":times["end"],"terminal_sha256":digest(&dir.join("terminal.json"))?}),
    )
}
