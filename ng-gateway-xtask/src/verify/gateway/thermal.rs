//! Reconstruct host thermal observations without querying the signoff machine.
use super::{number, staging::catalog::hash};
use crate::{
    package::native::Target,
    verify::{
        abi::digest,
        evidence::decode,
        execution::{CommandSpec, RunContext},
        terminal::{self, ExitPolicy, ProcessFacts, TerminalState},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, env::consts, fs, path::Path, time::Duration};

const ACTOR: &str = "ng-gateway-xtask/verification/performance/admit-workbooks.mjs";
const ONLINE: &str = "/sys/devices/system/cpu/online";
const LIMIT: usize = 256 * 1024;
type Counters = [u64; 4];

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Probe {
    command: Vec<String>,
    platform: String,
    arch: String,
    #[serde(deserialize_with = "Option::deserialize")]
    online_before: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    online_after: Option<String>,
    output: String,
    pub(super) state: String,
    sha256: String,
    process: ProcessFacts,
}

fn online(target: Target) -> AnyhowResult<Option<String>> {
    target
        .linux()
        .then(|| fs::read_to_string(ONLINE))
        .transpose()
        .map_err(Into::into)
}

pub(super) fn capture(root: &Path, work: &Path, scope: &RunContext) -> AnyhowResult<Probe> {
    let target = Target::host()?;
    let before = online(target)?;
    let mut command = if target.linux() {
        let mut spec = CommandSpec::tool("node", root, Duration::from_secs(15))?;
        spec.command().args([ACTOR, "--check-thermal"]);
        spec
    } else {
        let mut spec = CommandSpec::tool("pmset", root, Duration::from_secs(5))?;
        spec.command().args(["-g", "therm"]);
        spec
    };
    command.limit_output(LIMIT as u64)?;
    let measured = command.run(scope, &work.join("thermal"), &[])?;
    let after = online(target)?;
    measured.require_success()?;
    let log = measured.log.context("No host thermal probe")?;
    let raw = terminal::log(&log.path)?;
    ensure!(digest(&log.path)? == log.sha256, "Changed thermal probe");
    let mut argv = measured.argv;
    let tool = argv.first_mut().context("Missing thermal command")?;
    *tool = Path::new(tool)
        .file_name()
        .and_then(|n| n.to_str())
        .context("Invalid thermal command")?
        .to_owned();
    let result = Probe {
        command: argv,
        platform: consts::OS.to_owned(),
        arch: consts::ARCH.to_owned(),
        online_before: before,
        online_after: after,
        state: raw.trim().to_owned(),
        output: raw,
        sha256: log.sha256,
        process: measured.facts,
    };
    History::open(&result, target)?;
    Ok(result)
}

/// Linux counters are cumulative for a fixed set of logical processors. Bound the
/// expansion by the actual number of submitted rows, even for a hostile CPU range.
fn topology(raw: &str, rows: usize) -> AnyhowResult<BTreeMap<String, Counters>> {
    let mut cpus = BTreeMap::new();
    let mut last = None;
    let ids = raw
        .strip_suffix('\n')
        .context("Unterminated online CPU list")?;
    for span in ids.split(',') {
        let (first, end) = span.split_once('-').unwrap_or((span, span));
        let (a, b) = (number(first)?, number(end)?);
        ensure!(
            first == a.to_string()
                && end == b.to_string()
                && b >= a
                && b - a < rows as u64
                && last.is_none_or(|p| a > p),
            "Incorrect online CPU range"
        );
        last = Some(b);
        for cpu in a..=b {
            ensure!(cpus.len() < rows, "Missing online processor");
            cpus.insert(format!("cpu{cpu}"), [0; 4]);
        }
    }
    ensure!(
        !cpus.is_empty() && cpus.len() == rows,
        "Missing or extra online processors"
    );
    Ok(cpus)
}

fn linux(raw: &str) -> AnyhowResult<Vec<[String; 5]>> {
    let text = raw
        .strip_prefix("linux-throttle ")
        .context("Unrecognized Linux thermal source")?;
    let rows: Vec<[String; 5]> = decode(text.as_bytes())?;
    ensure!(
        !rows.is_empty() && serde_json::to_string(&rows)? == text,
        "No canonical Linux thermal measurements"
    );
    Ok(rows)
}

fn macos(raw: &str) -> AnyhowResult<()> {
    let mut lines = raw.lines();
    for (absent, prefix) in [
        (
            "Note: No thermal warning level has been recorded",
            "Thermal Warning Level = ",
        ),
        (
            "Note: No performance warning level has been recorded",
            "Performance Warning Level = ",
        ),
    ] {
        let value = lines.next().context("Missing pmset warning reading")?;
        if value != absent {
            let level = value
                .strip_prefix(prefix)
                .context("Missing pmset warning level")?;
            ensure!(number(level)? <= u32::MAX as u64, "Invalid pmset level");
        }
    }
    let status = lines.next().context("Missing CPU power reading")?;
    if status != "Note: No CPU power status has been recorded" {
        ensure!(status == "CPU Power notify", "Invalid CPU power status");
        let mut values = BTreeMap::new();
        for line in lines.by_ref() {
            let (name, reading) = line
                .trim()
                .split_once(" = ")
                .context("Unrecognized CPU power reading")?;
            let n = number(reading)?;
            ensure!(
                match name {
                    "CPU_Scheduler_Limit" | "CPU_Speed_Limit" => n <= 100,
                    "CPU_Available_CPUs" => n > 0,
                    _ => false,
                } && values.insert(name, n).is_none(),
                "Invalid CPU power measurement"
            );
        }
        ensure!(values.len() == 3, "Incomplete CPU power measurement");
    }
    ensure!(lines.next().is_none(), "Trailing pmset output");
    Ok(())
}

pub(super) enum History {
    Linux(BTreeMap<String, Counters>),
    Mac,
}

impl History {
    pub(super) fn read(raw: &Value, target: Target) -> AnyhowResult<Self> {
        Self::open(&Probe::deserialize(raw)?, target)
    }

    pub(super) fn open(probe: &Probe, target: Target) -> AnyhowResult<Self> {
        ensure!(
            probe.output.len() <= LIMIT
                && probe.output.ends_with('\n')
                && probe.state == probe.output.trim()
                && hash(probe.output.as_bytes()) == probe.sha256
                && target.triple().split('-').next() == Some(probe.arch.as_str())
                && probe.process.verdict(ExitPolicy::Command)? == TerminalState::Passed,
            "Unverified thermal command, output or host"
        );
        let mut history = if target.linux() {
            ensure!(
                probe.platform == "linux"
                    && probe.command == ["node", ACTOR, "--check-thermal"]
                    && probe.online_before == probe.online_after,
                "Changed CPU topology or thermal command"
            );
            let cpus = probe
                .online_before
                .as_deref()
                .context("No online CPU sample")?;
            Self::Linux(topology(cpus, linux(&probe.state)?.len())?)
        } else {
            ensure!(
                probe.platform == "macos"
                    && probe.command == ["pmset", "-g", "therm"]
                    && probe.online_before.is_none()
                    && probe.online_after.is_none(),
                "Wrong pmset invocation"
            );
            Self::Mac
        };
        history.observe(&probe.state)?;
        Ok(history)
    }

    pub(super) fn observe(&mut self, state: &str) -> AnyhowResult<()> {
        ensure!(
            state.len() <= LIMIT && !state.is_empty() && state.trim() == state,
            "Invalid thermal sample"
        );
        match self {
            Self::Linux(cpus) => {
                let rows = linux(state)?;
                ensure!(rows.len() == cpus.len(), "Online thermal coverage changed");
                for ((name, previous), [cpu, a, b, c, d]) in cpus.iter_mut().zip(rows) {
                    let current = [number(&a)?, number(&b)?, number(&c)?, number(&d)?];
                    ensure!(
                        cpu == *name && current.iter().zip(previous.iter()).all(|(v, p)| v >= p),
                        "Wrong processor or reversed thermal counter"
                    );
                    *previous = current;
                }
                Ok(())
            }
            Self::Mac => macos(state),
        }
    }
}
