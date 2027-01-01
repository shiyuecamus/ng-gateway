//! Observe only the privately supervised gateway process. Thermal counters span the window.
use super::{
    super::thermal::{self, History, Probe},
    Coordinate,
};
use crate::{
    package::native::Target,
    verify::{
        evidence::{bounded_bytes, read_json},
        execution::{now_ns, CommandSpec, RunContext},
        terminal,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Serialize;
use serde_json::{json, Value};
use std::{fs, path::Path, str, thread, time::Duration};

fn output(
    run: &RunContext,
    dir: &Path,
    tag: &str,
    tool: &str,
    args: &[&str],
) -> AnyhowResult<String> {
    let mut cmd = CommandSpec::tool(tool, dir, Duration::from_secs(5))?;
    cmd.command().args(args);
    let answer = cmd.run(run, &dir.join(tag), &[])?;
    answer.require_success()?;
    terminal::log(&answer.log.context("Missing resource log")?.path)
}

/// One sample is an interval. The subprocesses used to observe CPU, descriptors
/// and thermal state may run for substantially longer than one scheduler tick.
#[derive(Serialize)]
pub(super) struct Snapshot {
    pub at_ns: u64,
    pub complete_ns: u64,
    pub rss_bytes: u64,
    pub threads: usize,
    pub file_descriptors: usize,
    cpu_ns: u64,
    thermal: Probe,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<&'static str>,
}

/// CPU and thermal counters must cover the same ordered, nonoverlapping reads.
pub(super) fn check_history(records: &[Snapshot]) -> AnyhowResult<()> {
    let (first, rest) = records.split_first().context("No process readings")?;
    ensure!(
        first.at_ns <= first.complete_ns,
        "Inverted initial process reading"
    );
    let mut history = History::open(&first.thermal, Target::host()?)?;
    let mut previous = first;
    for current in rest {
        ensure!(
            previous.complete_ns <= current.at_ns && current.at_ns <= current.complete_ns,
            "Overlapping or inverted process readings"
        );
        ensure!(previous.cpu_ns <= current.cpu_ns, "CPU time went backwards");
        history.observe(&current.thermal.state)?;
        previous = current;
    }
    Ok(())
}

pub(super) fn sample(
    run: &RunContext,
    root: &Path,
    dir: &Path,
    pid: u32,
) -> AnyhowResult<Snapshot> {
    fs::create_dir(dir)?;
    let id = pid.to_string();
    let at = now_ns()?;
    let work = output(run, dir, "status", "ps", &["-p", &id, "-o", "time=,rss="])?;
    let mut fields = work.split_ascii_whitespace();
    let cpu = fields
        .next()
        .context("Missing CPU time")?
        .split(':')
        .try_fold(0.0, |prior, s| {
            s.parse::<f64>().map(|value| prior * 60.0 + value)
        })?;
    let rss = fields
        .next()
        .context("Missing process RSS")?
        .parse::<u64>()?;
    ensure!(
        cpu.is_finite() && cpu >= 0.0 && rss > 0 && fields.next().is_none(),
        "Invalid resource evidence"
    );
    let (threads, descriptors) = if cfg!(target_os = "macos") {
        let names = output(run, dir, "threads", "ps", &["-M", "-p", &id])?;
        let descriptors = output(
            run,
            dir,
            "descriptors",
            "lsof",
            &["-n", "-P", "-p", &id, "-Ff"],
        )?;
        (
            names.lines().count().saturating_sub(1),
            descriptors
                .lines()
                .filter(|s| {
                    s.strip_prefix('f')
                        .and_then(|v| v.parse::<u32>().ok())
                        .is_some()
                })
                .count(),
        )
    } else {
        (
            fs::read_dir(format!("/proc/{pid}/task"))?.count(),
            fs::read_dir(format!("/proc/{pid}/fd"))?.count(),
        )
    };
    ensure!(
        threads != 0 && descriptors != 0,
        "Failed to sample the managed process"
    );
    let probe = thermal::capture(root, dir, run)?;
    Ok(Snapshot {
        at_ns: at,
        complete_ns: now_ns()?,
        rss_bytes: rss.checked_mul(1024).context("RSS overflow")?,
        cpu_ns: (cpu * 1e9).round() as u64,
        threads,
        file_descriptors: descriptors,
        thermal: probe,
        stage: None,
    })
}

pub(super) fn measure(
    run: &RunContext,
    root: &Path,
    dir: &Path,
    pid: u32,
    command: CommandSpec,
    payload: &[u8],
    config: Coordinate,
) -> AnyhowResult<Value> {
    let end = if config.events == super::CHANNELS {
        25
    } else {
        26
    };
    let stages = [2_u64, 8, 15, 20, end];
    let output = dir.join("client");
    let clock_file = dir.join("cadence-start");
    let (outcome, records) = thread::scope(|scope| -> AnyhowResult<_> {
        let worker = scope.spawn(|| command.run(run, &output, payload));
        let mut records = Vec::new();
        while !worker.is_finished() {
            run.check_active()?;
            if clock_file.try_exists()? {
                let start = str::from_utf8(&bounded_bytes(&clock_file, 32)?)?
                    .trim()
                    .parse::<u64>()?;
                for second in stages {
                    let due = start
                        .checked_add(second * 1_000_000_000)
                        .context("Invalid cadence origin")?;
                    while !worker.is_finished() && now_ns()? < due {
                        run.check_active()?;
                        thread::sleep(Duration::from_millis(10));
                    }
                    if worker.is_finished() {
                        break;
                    }
                    records.push(sample(
                        run,
                        root,
                        &dir.join(format!("resources-{second}")),
                        pid,
                    )?);
                }
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        Ok((
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("Client owner panicked"))??,
            records,
        ))
    })?;
    if let Err(error) = outcome.require_success() {
        let path = outcome
            .stderr
            .context("Missing commissioning client diagnostic")?
            .path;
        let message = terminal::log(&path)?;
        return Err(error).context(message.chars().take(2048).collect::<String>());
    }
    let client: Value = read_json(&outcome.log.context("Missing client report")?.path)?;
    let first = client["origin_ns"]
        .as_u64()
        .context("Missing cadence clock")?;
    let origin = bounded_bytes(&clock_file, 32)?;
    ensure!(
        str::from_utf8(&origin)?.trim().parse::<u64>()? == first
            && records.len() == stages.len()
            && records[0]
                .complete_ns
                .checked_sub(first)
                .is_some_and(|v| v < 5_000_000_000)
            && records.iter().zip(stages).all(|(sample, second)| sample
                .at_ns
                .checked_sub(first)
                .is_some_and(|v| v >= second * 1_000_000_000)),
        "Incomplete resource window: origin={first}, observed={:?}",
        records
            .iter()
            .map(|item| (item.at_ns, item.complete_ns))
            .collect::<Vec<_>>()
    );
    check_history(&records)?;
    Ok(json!({"process":outcome.facts,"samples":records}))
}
