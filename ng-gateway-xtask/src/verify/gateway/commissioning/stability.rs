//! One uninterrupted software run on a published filesystem-UI cohort.
//! Keep the acquisition clock and physical station independent of the HTTP client.
use super::{
    delivery::{self, Destination},
    images::Inputs,
    install,
    oracle::quantiles,
    resources, TrialHost,
};
use crate::{
    verify::{
        abi::digest,
        evidence::{bounded_bytes, read_json, records},
        execution::{now_ns, CommandSpec, RunContext, ServiceExit},
        gateway::queues::commissioning::Trends,
        peer::Peer,
        receipts,
        system::cohort::Native,
        terminal,
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use chrono::Utc;
use clap::{Args, ValueEnum};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    env::{self, consts},
    fs::{self, File},
    io::{BufRead, BufReader, Read},
    ops::Range,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    str, thread,
    time::Duration,
};
use tempfile::Builder;
use uuid::Uuid;

#[derive(Args)]
pub(crate) struct Options {
    /// Directory published by verify prepare-peers.
    #[arg(long)]
    peers: PathBuf,
    /// Explicit selection prevents an implicit day-long job.
    #[arg(long, value_enum)]
    duration: Window,
}

#[derive(Clone, Copy, ValueEnum)]
enum Window {
    Diagnostic,
    Short,
    Day,
}

impl Window {
    fn seconds(self) -> u64 {
        match self {
            Self::Diagnostic => 90,
            Self::Short => 1800,
            Self::Day => 86400,
        }
    }

    /// Use the actor's monotonic origin for every interval. Scheduling the
    /// next sample from the previous wakeup loses minutes over a full day.
    fn process_windows(self, start: u64) -> AnyhowResult<impl Iterator<Item = Range<u64>>> {
        let seconds = self.seconds();
        let period = match self {
            Self::Diagnostic => 10,
            Self::Short | Self::Day => 60,
        };
        start
            .checked_add(seconds * 1_000_000_000)
            .context("Invalid stability origin")?;
        let step = period * 1_000_000_000;
        Ok((0..seconds / period).map(move |index| {
            let at = start + index * step;
            at..at + step
        }))
    }
}

#[derive(Deserialize)]
struct Ready {
    mode: String,
    library: String,
    port: u16,
}

/// Only the known libmodbus product can supply the listening endpoint.
fn ready(scope: &RunContext, file: &Path) -> AnyhowResult<u16> {
    let until = scope.bounded(Duration::from_secs(12))?;
    loop {
        until.check_active()?;
        if file.try_exists()? {
            let mut line = String::new();
            BufReader::new(File::open(file)?.take(256)).read_line(&mut line)?;
            if line.ends_with('\n') {
                let station: Ready = serde_json::from_str(&line)?;
                ensure!(
                    station.mode == "tcp" && station.library == "3.2.0" && station.port > 0,
                    "Unexpected reference peer"
                );
                return Ok(station.port);
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

struct Exercise<'a> {
    root: &'a Path,
    dir: &'a Path,
    inputs: &'a Inputs,
    owner: &'a str,
    cohort: &'a Native,
    client: &'a Peer,
    window: Window,
}

impl Exercise<'_> {
    fn run(&self, run: &RunContext, destination: &Destination) -> AnyhowResult<Value> {
        let fixture = self
            .inputs
            .polling
            .as_ref()
            .context("Missing verified libmodbus")?;
        let timeout = Duration::from_secs(self.window.seconds() + 180);
        let mut station = CommandSpec::new(&fixture.file, self.dir, timeout)?;
        station.command().args(["--changed-registers", "1"]);
        let (mut facts, stopped) = station.with_service(
            run,
            &self.dir.join("station"),
            &[],
            ServiceExit::ReissuedTerm,
            |parent, _| {
                self.launch(
                    parent,
                    destination,
                    ready(parent, &self.dir.join("station.stdout"))?,
                )
            },
        )?;
        let path = self.dir.join("station.stdout");
        ensure!(
            digest(&path)?
                == stopped
                    .log
                    .context("Missing reference observations")?
                    .sha256,
            "Station output changed"
        );
        facts["station"] = field(&path, &facts["client"], self.window)?;
        facts["station"]["process"] = json!(stopped.facts);
        Ok(facts)
    }

    fn launch(
        &self,
        run: &RunContext,
        destination: &Destination,
        station: u16,
    ) -> AnyhowResult<Value> {
        let port = self.client.select_port(self.dir, run)?;
        let binary = self.cohort.directory.join("ng-gateway-bin");
        let timeout = Duration::from_secs(self.window.seconds() + 120);
        let TrialHost { db, mut host } = TrialHost::initialize_host(
            run,
            self.dir,
            self.inputs,
            &binary,
            port,
            self.owner,
            timeout,
        )?;
        host.private_output()?;
        let copy = |lib: &str| -> AnyhowResult<&str> {
            let name = format!("lib{lib}{}", consts::DLL_SUFFIX);
            let expected = self
                .cohort
                .files
                .get(&name)
                .context("Missing release library")?;
            install(self.dir, &self.cohort.directory.join(name), expected)?;
            Ok(expected.as_str())
        };
        let mut actor = self.client.command(self.dir, timeout)?;
        actor.command().arg("commissioning-stability");
        let request = serde_json::to_vec(
            &json!({"owner":self.owner,"device":db.dev(),"inode":db.ino(),
            "station":station,"seconds":self.window.seconds(),"driver":copy("ng_driver_modbus")?,
            "routes":destination.settings(copy("ng_plugin_thingsboard")?)}),
        )?;
        let (mut value, stopped) = host.with_service(
            run,
            &self.dir.join("host"),
            &[],
            ServiceExit::Success,
            |parent, pid| self.observe(parent, pid, actor, &request),
        )?;
        stopped.require_success()?;
        value["host_exit"] = json!(stopped.facts);
        Ok(value)
    }

    fn observe(
        &self,
        run: &RunContext,
        pid: u32,
        actor: CommandSpec,
        input: &[u8],
    ) -> AnyhowResult<Value> {
        let marker = self.dir.join("stability-start");
        let mut snapshots = Vec::new();
        let retired = self.dir.join("operator-retire");
        let completed = self.dir.join("operator-done");
        let result = actor.with_service(
            run,
            &self.dir.join("client"),
            input,
            ServiceExit::RetirementFile(&retired, Duration::from_secs(8)),
            |scope, _| {
                while !marker.try_exists()? {
                    scope.check_active()?;
                    ensure!(!completed.try_exists()?, "Client completed before sampling");
                    thread::sleep(Duration::from_millis(100));
                }
                let start = str::from_utf8(&bounded_bytes(&marker, 32)?)?.parse::<u64>()?;
                for slot in self.window.process_windows(start)? {
                    while now_ns()? < slot.start {
                        scope.check_active()?;
                        ensure!(
                            !completed.try_exists()?,
                            "Client ended before process sample"
                        );
                        thread::sleep(Duration::from_millis(150));
                    }
                    scope.check_active()?;
                    let state = resources::sample(
                        scope,
                        self.root,
                        &self.dir.join(format!("sample-{}", snapshots.len())),
                        pid,
                    )?;
                    ensure!(
                        slot.contains(&state.at_ns) && slot.contains(&state.complete_ns),
                        "Process reading {} outside {slot:?} ({} through {})",
                        snapshots.len(),
                        state.at_ns,
                        state.complete_ns
                    );
                    eprintln!(
                        "sample={} pid={pid} rss={} threads={} fd={}",
                        snapshots.len(),
                        state.rss_bytes,
                        state.threads,
                        state.file_descriptors
                    );
                    snapshots.push(state);
                }
                while !completed.try_exists()? {
                    scope.check_active()?;
                    thread::sleep(Duration::from_millis(150));
                }
                Ok(start)
            },
        );
        let (origin, outcome) = result.with_context(|| {
            let path = self.dir.join("client.stderr");
            match terminal::log(&path) {
                Ok(message) => message.chars().take(1300).collect::<String>(),
                Err(problem) => format!("Stability diagnostic unavailable: {problem}"),
            }
        })?;
        let raw = outcome.log.context("No stability actor report")?;
        let client: Value = read_json(&raw.path)?;
        ensure!(
            digest(&raw.path)? == raw.sha256
                && client["start"].as_u64() == Some(origin)
                && bounded_bytes(&marker, 32)? == origin.to_string().as_bytes(),
            "Changed operator window"
        );
        resources::check_history(&snapshots)?;
        Ok(
            json!({"client":client,"client_exit":outcome.facts,"client_sha256":raw.sha256,
            "pid":pid,"process":snapshots}),
        )
    }
}

impl Options {
    pub(in crate::verify) fn run(self) -> AnyhowResult<()> {
        let root = workspace_root()?.canonicalize()?;
        let run = RunContext::install()?;
        let seconds = self.duration.seconds();
        let out = root.join(format!("target/commissioning-stability-{seconds}"));
        fs::create_dir_all(&out)?;
        let file = out.join("current-results.json");
        receipts::check_destination(&file)?;
        let scratch = Builder::new().prefix("ng-stability-").tempdir()?;
        let owner = Uuid::new_v4().simple().to_string();
        let dir = scratch.path().canonicalize()?.join(&owner);
        fs::create_dir(&dir)?;
        let mut report = json!({"started_utc":Utc::now().to_rfc3339(),"seconds":seconds,
            "command":env::args().collect::<Vec<_>>(),"hardware_rated":false,"qualification":false,
            "scope":"one_uninterrupted_software_workload","passed":false});
        let attempt = (|| -> AnyhowResult<()> {
            let inputs = Inputs::capture(&root, &self.peers.canonicalize()?, &run)?;
            let cohort = Native::current(&root, &inputs.ui.to_string())?;
            cohort.verify()?;
            report["inputs"] = json!(inputs);
            report["cohort"] = json!(cohort.files);
            report["sdk_build"] = json!(cohort.build_id);
            let peer = Peer::build(&root, &dir, &run)?;
            inputs.recheck(&run)?;
            let test = Exercise {
                root: &root,
                dir: &dir,
                owner: &owner,
                inputs: &inputs,
                cohort: &cohort,
                client: &peer,
                window: self.duration,
            };
            let evidence = delivery::stability(
                &run,
                &dir,
                &peer,
                Duration::from_secs(seconds),
                |scope, dest| test.run(scope, dest),
            )?;
            report["observed"] = evidence;
            inputs.recheck(&run)?;
            cohort.verify()?;
            peer.verified()?;
            run.check_active()?;
            report["rechecked"] = json!(true);
            let client = &report["observed"]["client"];
            let resources = client["resources"]
                .as_array()
                .context("Missing active collector trace")?;
            ensure!(
                !resources.is_empty()
                    && resources.iter().all(|meter| meter["collector_tasks"] == 1)
                    && client["dormant_tasks"] == 0
                    && client["retired_tasks"] == 0,
                "Collector registration or retirement mismatch"
            );
            if !matches!(self.duration, Window::Diagnostic) {
                let observed = &report["observed"];
                let boundary = Boundaries::deserialize(&observed["client"])?;
                let origin = boundary.start;
                let spans = [
                    origin + 60_000_000_000..boundary.outage.lost,
                    boundary.outage.connected + PERIOD..boundary.change.begin,
                    boundary.change.end + PERIOD..origin + seconds * 1_000_000_000,
                ];
                let trends =
                    Trends::inspect(observed, origin, usize::try_from(seconds / 60)?, spans)?;
                report["trends"] = serde_json::to_value(&trends)?;
                ensure!(
                    trends.sustained_growth.is_empty(),
                    "Sustained resource growth: {:?}",
                    trends.sustained_growth
                );
            }
            Ok(())
        })();
        if attempt.is_err() {
            let mut recorded = json!({});
            for name in [
                "client.stdout",
                "station.stdout",
                "host.stdout",
                "relay.stdout",
                "ng-audit.stdout",
                "broker/lane-0.jsonl",
                "broker/lane-1.jsonl",
            ] {
                let path = dir.join(name);
                if path.is_file() {
                    recorded[name] = match digest(&path) {
                        Ok(sha) => json!({"sha256":sha}),
                        Err(problem) => json!({"diagnostic":problem.to_string()}),
                    };
                }
            }
            report["partial_outputs"] = recorded;
        }
        let retired = scratch.close();
        if let Err(error) = &attempt {
            report["failure"] = json!(format!("{error:#}"));
        }
        if let Err(error) = &retired {
            report["cleanup_error"] = json!(error.to_string());
        }
        report["passed"] = json!(attempt.is_ok() && retired.is_ok());
        report["finished_utc"] = json!(Utc::now().to_rfc3339());
        receipts::terminal(&file, &report)?;
        println!("{}", file.display());
        retired?;
        attempt
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Physical {
    Header(Ready),
    Connections {
        active: u32,
        reads: u32,
        writes: u32,
    },
    Word {
        function: u8,
        address: u16,
        unit: u8,
        reads: u32,
        writes: u32,
        #[serde(rename = "quantityOrValue")]
        quantity: u16,
        #[serde(rename = "atNs")]
        at: u64,
        generation: Option<u32>,
        #[serde(rename = "firstValue")]
        value: Option<u16>,
    },
}

#[derive(Deserialize)]
struct Boundaries {
    start: u64,
    end: u64,
    outage: Loss,
    change: Change,
    controls: Vec<Control>,
}

#[derive(Deserialize)]
struct Loss {
    lost: u64,
    listening: u64,
    connected: u64,
}

#[derive(Deserialize)]
struct Change {
    begin: u64,
    end: u64,
    revision: u64,
}

#[derive(Deserialize)]
struct Control {
    key: Uuid,
    id: Uuid,
    value: u16,
    revision: u64,
    started: u64,
    finished: u64,
}

const PERIOD: u64 = 4_000_000_000;

/// The client owns independent monotonic checkpoints. Derive the scheduled
/// grid from those checkpoints, never from the preceding FC03 or its sequence.
#[derive(serde::Serialize)]
struct ReadSchedule {
    initial: u64,
    restored: u64,
    replacement: u64,
    unavailable: u64,
    recovery_boundary: u64,
    drain: u64,
    maximum_displacement_ns: u64,
}

impl ReadSchedule {
    fn verify(
        start: u64,
        end: u64,
        outage: &Loss,
        change: &Change,
        times: &[u64],
    ) -> AnyhowResult<Self> {
        let mut plan = Self {
            initial: 0,
            restored: 0,
            replacement: 0,
            unavailable: 0,
            recovery_boundary: 0,
            drain: 0,
            maximum_displacement_ns: 0,
        };
        let mut receipts = times.iter().copied().peekable();
        let mut due = start;
        while due < change.begin {
            if due < outage.lost {
                let at = receipts
                    .next()
                    .context("Missing scheduled read before loss")?;
                ensure!(at < outage.lost, "No pre-loss observation for {due}");
                plan.observe(at, due)?;
                plan.initial += 1;
            } else if due < outage.connected {
                // The manager's readiness probe follows the actual handshake.
                // An FC03 between these events is retained as boundary evidence,
                // never as the next complete, independently due read.
                if let Some(at) = receipts.next_if(|&at| {
                    at >= outage.listening && at < change.begin && at.abs_diff(due) < PERIOD / 2
                }) {
                    plan.observe(at, due)?;
                    plan.recovery_boundary += 1;
                } else {
                    plan.unavailable += 1;
                }
            } else {
                let at = receipts.next().context("Missing read after reconnection")?;
                ensure!(
                    at >= outage.listening && at < change.begin,
                    "Missing restored observation for {due}"
                );
                plan.observe(at, due)?;
                plan.restored += 1;
            }
            due = due
                .checked_add(PERIOD)
                .context("Polling deadline overflow")?;
        }
        // A confirmed install creates a new collection task and phase.
        due = change.end;
        while due < end {
            let at = receipts
                .next()
                .context("Missing scheduled read after installation")?;
            ensure!(
                at >= change.begin && at < end,
                "Read outside installed observation span for {due}"
            );
            plan.observe(at, due)?;
            plan.replacement += 1;
            due = due
                .checked_add(PERIOD)
                .context("Replacement deadline overflow")?;
        }
        // Disable may straddle a subsequent release. Never use that read to
        // compensate for an uncovered deadline in the observation interval.
        if let Some(at) = receipts.next() {
            ensure!(at >= end, "Unassigned read in the active window");
            plan.observe(at, due)?;
            plan.drain = 1;
        }
        ensure!(
            receipts.next().is_none()
                && plan.initial > 0
                && plan.restored > 0
                && plan.replacement > 0,
            "Incomplete or excessive read phases"
        );
        Ok(plan)
    }

    fn observe(&mut self, at: u64, due: u64) -> AnyhowResult<()> {
        let delta = at.abs_diff(due);
        ensure!(
            delta < PERIOD / 2,
            "Missing or displaced normal polling round at {due}: observed {at}"
        );
        self.maximum_displacement_ns = self.maximum_displacement_ns.max(delta);
        Ok(())
    }
}

/// Every control must reach the original register exactly once. An issued
/// generation is checked against each subscriber, including the final read.
fn field(path: &Path, actor: &Value, window: Window) -> AnyhowResult<Value> {
    let Boundaries {
        start,
        end,
        outage,
        change,
        controls,
    } = Boundaries::deserialize(actor)?;
    let elapsed = end
        .checked_sub(start)
        .context("Reversed stability window")?;
    let planned_ns = window.seconds() * 1_000_000_000;
    let cutoff = start
        .checked_add(planned_ns)
        .context("Stability window overflow")?;
    ensure!(
        elapsed >= planned_ns
            && elapsed - planned_ns < PERIOD
            && start < outage.lost
            && outage
                .listening
                .checked_sub(outage.lost)
                .is_some_and(|pause| pause >= 5_000_000_000)
            && outage.listening <= outage.connected
            && outage.connected < change.begin
            && change.begin < change.end
            && change.end < cutoff
            && change.revision == 6,
        "Incomplete clock, loss or configuration transition"
    );
    let expected_controls = match window {
        Window::Diagnostic => 3,
        Window::Short => 30,
        Window::Day => 1440,
    };
    ensure!(
        controls.len() == expected_controls
            && controls
                .windows(2)
                .all(|pair| pair[0].finished <= pair[1].started),
        "Incomplete or overlapping control sequence: {} of {expected_controls}",
        controls.len()
    );
    let mut ids = BTreeSet::new();
    for (i, c) in controls.iter().enumerate() {
        ensure!(
            !c.key.is_nil()
                && !c.id.is_nil()
                && ids.insert(c.key)
                && ids.insert(c.id)
                && usize::from(c.value) == 100 + i
                && c.started >= start
                && c.finished < end
                && c.started < c.finished
                && c.revision == if c.started < change.begin { 5 } else { 6 },
            "Reused or misbound control"
        );
    }
    ensure!(
        controls.iter().any(|c| c.finished < outage.lost)
            && controls.iter().any(|c| c.started > change.end),
        "Missing control before or after intervention"
    );
    let (mut up, mut connects, mut reads, mut writes) = (false, 0_u32, 0_u32, 0_u32);
    let mut times = Vec::new();
    let mut header = false;
    records(path, |_, line| {
        match serde_json::from_str::<Physical>(line)? {
            Physical::Header(ready) => {
                ensure!(
                    !header && ready.library == "3.2.0" && ready.mode == "tcp" && ready.port > 0,
                    "Wrong station"
                );
                header = true;
            }
            Physical::Connections {
                active,
                reads: r,
                writes: w,
            } => {
                ensure!(
                    header && active <= 1 && (r, w) == (reads, writes),
                    "Connection totals disagree"
                );
                if active == 1 {
                    ensure!(!up, "Duplicate connection");
                    connects += 1;
                }
                up = active == 1;
            }
            Physical::Word {
                function,
                address,
                unit,
                reads: r,
                writes: w,
                quantity,
                at,
                generation,
                value,
            } => {
                ensure!(
                    up && unit == 1 && !(outage.lost..outage.listening).contains(&at),
                    "Request while offline"
                );
                match (function, address) {
                    (3, 0) => {
                        reads += 1;
                        ensure!(
                            quantity == 2
                                && generation == Some(reads)
                                && value == Some(u16::MAX - u16::try_from(reads)?)
                                && times.last().is_none_or(|last| *last < at),
                            "Wrong input generation {reads} or read width {quantity}"
                        );
                        times.push(at);
                    }
                    (6, 1) => {
                        let intent = controls
                            .get(writes as usize)
                            .context("Unrequested or replayed physical write")?;
                        ensure!(
                            quantity == intent.value
                                && (intent.started..=intent.finished).contains(&at),
                            "Physical command outside original invocation"
                        );
                        writes += 1;
                    }
                    _ => anyhow::bail!("Unexpected Modbus FC {function} at {address}"),
                }
                ensure!(
                    (r, w) == (reads, writes),
                    "Physical message count disagrees"
                );
            }
        }
        Ok(())
    })?;
    ensure!(
        !up && (2..=3).contains(&connects) && reads > 0 && writes as usize == controls.len(),
        "Station did not drain, failed to restore or lost a control"
    );
    let schedule = ReadSchedule::verify(start, cutoff, &outage, &change, &times)?;
    let first = *times.first().context("No original sample")?;
    let last = *times.last().context("No final sample")?;
    ensure!(
        first.saturating_sub(start) < PERIOD + PERIOD / 2
            && end.saturating_sub(last) < PERIOD + PERIOD / 2,
        "Insufficient station interval"
    );
    let mut gaps = Vec::new();
    let mut recovery = None;
    let mut cutover = None;
    // A skipped round followed by a slightly early read is less than two
    // periods apart. Match each read to its nearest due time on the original
    // grid. Only an actual outage or an installed change starts a new phase.
    let mut expected = first;
    let mut largest_phase_error = 0;
    for pair in times.windows(2) {
        let (left, right) = (pair[0], pair[1]);
        if left < outage.lost && right >= outage.listening {
            ensure!(
                outage.lost - left < PERIOD + PERIOD / 2,
                "Missing read before outage"
            );
            expected = right;
            recovery = Some(right - outage.listening);
            ensure!(
                right.saturating_sub(outage.connected) <= PERIOD,
                "Field reads did not resume"
            );
        } else if left < change.begin && right >= change.begin {
            ensure!(
                change.begin - left < PERIOD + PERIOD / 2,
                "Missing read before change"
            );
            expected = right;
            cutover = Some(right - left);
            ensure!(
                right.abs_diff(change.end) < PERIOD / 2,
                "No first read after installation"
            );
        } else {
            expected = expected
                .checked_add(PERIOD)
                .context("Read deadline overflow")?;
            let error = right.abs_diff(expected);
            ensure!(
                right - left < 2 * PERIOD && error < PERIOD / 2,
                "Missing or displaced normal polling round at {expected}: observed {right}"
            );
            largest_phase_error = largest_phase_error.max(error);
            gaps.push(right - left);
        }
    }
    ensure!(
        recovery.is_some() && cutover.is_some() && !gaps.is_empty(),
        "Incomplete fault and cutover witnesses"
    );
    Ok(
        json!({"reads":reads,"writes":writes,"connections":connects,"elapsed_ns":elapsed,"schedule":schedule,
        "largest_healthy_phase_error_ns":largest_phase_error,
        "longest_healthy_gap_ns":gaps.iter().max(),"normal_interval_ns":quantiles(gaps),
        "recovery_ns":recovery,"cutover_interval_ns":cutover,"trace_sha256":digest(path)?}),
    )
}

#[cfg(test)]
mod tests {
    use super::{field, AnyhowResult, Change, Loss, ReadSchedule, Window, PERIOD};
    use serde_json::json;
    use std::fs;
    use uuid::Uuid;

    /// Deliberately introduce an additional 100 ms on every wakeup. An
    /// interval relative to the last sample loses two day slots this way.
    #[test]
    fn process_windows_are_anchored_and_never_credit_a_late_sample() -> AnyhowResult<()> {
        let start = 1_011_295_000;
        for (window, count, step) in [
            (Window::Diagnostic, 9, 10_000_000_000),
            (Window::Short, 30, 60_000_000_000),
            (Window::Day, 1440, 60_000_000_000),
        ] {
            let mut prior = start;
            let mut reads = 0;
            for slot in window.process_windows(start)? {
                assert_eq!(slot.start, prior);
                let wake = slot.start + 100_000_000;
                assert!(slot.contains(&wake));
                assert!(slot.contains(&(wake + 1_200_000_000)));
                assert!(!slot.contains(&(slot.start + step)));
                prior += step;
                reads += 1;
            }
            assert_eq!(reads, count);
            assert_eq!(prior - start, count * step);
        }
        assert!(Window::Day.process_windows(u64::MAX).is_err());
        Ok(())
    }

    #[test]
    fn independent_grid_rejects_holes_at_edges_and_slightly_early_replacements() -> AnyhowResult<()>
    {
        const S: u64 = 1_000_000_000;
        let start = 100 * S;
        for (seconds, lost, cut, removed, reads) in [(90, 8, 15, 5, 21), (1800, 150, 300, 67, 448)]
        {
            let end = start + seconds * S;
            let outage = Loss {
                lost: start + lost * PERIOD - 100_000_000,
                listening: start + lost * PERIOD + 6 * S,
                connected: start + lost * PERIOD + 7 * S,
            };
            let change = Change {
                begin: start + cut * PERIOD - 100_000_000,
                end: start + cut * PERIOD + 90_000_000,
                revision: 6,
            };
            let trace = |omit: Option<u64>, before: u64, jitter: u64| {
                (0..(seconds * S).div_ceil(PERIOD))
                    .filter(|&turn| !(lost..lost + 2).contains(&turn) && omit != Some(turn))
                    .map(|turn| {
                        let due = start + turn * PERIOD + 40_000_000;
                        if omit == Some(turn + 1) {
                            due + before
                        } else if turn % 2 == 0 {
                            due + jitter
                        } else {
                            due - jitter
                        }
                    })
                    .collect::<Vec<_>>()
            };
            let examine = |data: &[u64]| ReadSchedule::verify(start, end, &outage, &change, data);
            let intact = trace(None, 0, 0);
            assert_eq!(intact.len(), reads);
            let total = examine(&intact)?;
            assert_eq!(
                total.initial + total.restored + total.replacement,
                reads as u64
            );
            assert_eq!(total.unavailable, 2);
            examine(&trace(None, 0, 23_000_000))?;
            for drop in [
                0,
                removed,
                lost - 1,
                lost + 2,
                cut - 1,
                cut,
                (seconds * S).div_ceil(PERIOD) - 1,
            ] {
                for delay in [0, 1, 1_000_000] {
                    let missing = trace(Some(drop), delay, 0);
                    assert_eq!(missing.len(), reads - 1);
                    assert!(
                        examine(&missing).is_err(),
                        "silently missed {drop} in {seconds}s"
                    );
                }
            }
            let mut wrong = intact.clone();
            let index = usize::try_from(removed)?;
            wrong[index] = wrong[index + 1] - 1;
            assert!(examine(&wrong).is_err());
            let mut doubled = intact.clone();
            doubled.insert(index, doubled[index] - 1);
            assert!(examine(&doubled).is_err());
            let mut drifting = intact;
            for (index, t) in drifting.iter_mut().take(lost as usize).enumerate() {
                *t += index as u64 * (PERIOD / 2) / (lost - 1);
            }
            assert!(examine(&drifting).is_err());
        }
        Ok(())
    }

    /// A disconnect can explain a pause. It cannot excuse a lost field row,
    /// a duplicate register write, or an old-generation control.
    #[test]
    fn an_offline_interval_never_authorizes_replay_or_a_missing_healthy_round() -> AnyhowResult<()>
    {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("station");
        let control = |index: u16, turn: u64| {
            json!({"id":Uuid::new_v4(),"key":Uuid::new_v4(),
            "value":100+index,"started":turn*PERIOD,"finished":turn*PERIOD+30,
            "revision":if turn>16{6}else{5}})
        };
        let actor = json!({"start":PERIOD,"end":PERIOD*24,
            "outage":{"lost":8*PERIOD-1,"listening":10*PERIOD,"connected":10*PERIOD+1},
            "change":{"begin":16*PERIOD-2,"end":16*PERIOD-1,"revision":6},
            "controls":[control(0,4),control(1,12),control(2,19)]});
        let mut rows = vec![json!({"mode":"tcp","library":"3.2.0","port":12000})];
        let mut reads = 0;
        let mut writes = 0;
        for turn in 1..=23 {
            if [1, 10].contains(&turn) {
                rows.push(json!({"active":1,"reads":reads,"writes":writes}));
            }
            if turn == 8 {
                rows.push(json!({"active":0,"reads":reads,"writes":writes}));
            }
            if (8..10).contains(&turn) {
                continue;
            }
            reads += 1;
            rows.push(
                json!({"address":0,"unit":1,"function":3,"quantityOrValue":2,
                "reads":reads,"writes":writes,"firstValue":65535-reads,
                "generation":reads,"atNs":turn*PERIOD+2}),
            );
            if [4, 12, 19].contains(&turn) {
                writes += 1;
                rows.push(
                    json!({"address":1,"unit":1,"function":6,"quantityOrValue":99+writes,
                    "reads":reads,"writes":writes,"atNs":turn*PERIOD+5}),
                );
            }
        }
        rows.push(json!({"active":0,"reads":reads,"writes":writes}));
        let lines = rows
            .iter()
            .map(|row| format!("{row}\n"))
            .collect::<Vec<_>>();
        fs::write(&file, lines.concat())?;
        assert_eq!(field(&file, &actor, Window::Diagnostic)?["writes"], 3);
        // An extra read immediately before the next arrival cannot pay
        // for the previous slot. Neither interval is as long as 2 * PERIOD.
        let mut shifted = rows.clone();
        let delayed = shifted
            .iter_mut()
            .find(|r| r["function"] == 3 && r["atNs"] == 20 * PERIOD + 2)
            .ok_or_else(|| anyhow::anyhow!("Missing penultimate cycle"))?;
        delayed["atNs"] = json!(21 * PERIOD + 1);
        fs::write(
            &file,
            shifted
                .iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>(),
        )?;
        let problem = field(&file, &actor, Window::Diagnostic).expect_err("shifted full period");
        assert!(problem
            .to_string()
            .contains("displaced normal polling round"));
        fs::write(&file, lines.concat())?;
        let mut stale = actor.clone();
        stale["controls"][2]["revision"] = json!(5);
        assert!(field(&file, &stale, Window::Diagnostic).is_err());
        let write = rows
            .iter()
            .position(|v| v["function"] == 6)
            .ok_or_else(|| anyhow::anyhow!("Missing command"))?;
        for changed in [
            lines.concat().replacen(&lines[3], "", 1),
            lines
                .concat()
                .replacen(&lines[write], &lines[write].repeat(2), 1),
        ] {
            fs::write(&file, changed)?;
            assert!(field(&file, &actor, Window::Diagnostic).is_err());
        }
        dir.close()?;
        Ok(())
    }
}
