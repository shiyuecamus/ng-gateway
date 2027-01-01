//! Interpret a service peer's sealed stdout against the independently selected systemd scenario.
use super::{Scenario, HOST, UNIT};
use crate::verify::{
    evidence::Fingerprint,
    lifecycle::{Retirement, RunId, Slot},
    schema_probe::{Assessment, LINUX_PAIR},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{
    de::{value::MapDeserializer, Error as SerdeError},
    Deserialize, Deserializer,
};
use serde_json::{Error as JsonError, Value};
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

/// External CLI properties are canonical decimal text, never JSON numbers.
fn decimal<'de, D: Deserializer<'de>>(input: D) -> Result<u64, D::Error> {
    let raw = <&str>::deserialize(input)?;
    if raw.is_empty()
        || (raw.starts_with('0') && raw.len() != 1)
        || !raw.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(D::Error::custom("Invalid systemd unsigned property"));
    }
    raw.parse().map_err(D::Error::custom)
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(variant_identifier, rename_all = "kebab-case")]
enum Restart {
    No,
    OnFailure,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(variant_identifier, rename_all = "lowercase")]
enum State {
    Active,
    Activating,
    Deactivating,
    Failed,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(variant_identifier, rename_all = "lowercase")]
enum ResultCode {
    Success,
    Watchdog,
    Timeout,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(variant_identifier)]
enum Signal {
    #[serde(rename = "SIGSTOP")]
    Stop,
    #[serde(rename = "SIGKILL")]
    Kill,
}

/// The installed file and the manager's effective properties use different units and spellings.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Unit<'a> {
    #[serde(rename = "Type")]
    kind: &'a str,
    notify_access: &'a str,
    watchdog_sec: &'a str,
    timeout_start_sec: &'a str,
    timeout_stop_sec: &'a str,
    kill_mode: &'a str,
    restart: Restart,
    restart_sec: &'a str,
}

impl Unit<'_> {
    fn verify(&self) -> AnyhowResult<()> {
        ensure!(
            self.kind == "notify"
                && self.notify_access == "main"
                && self.watchdog_sec == "30s"
                && self.timeout_start_sec == "90s"
                && self.timeout_stop_sec == "90s"
                && self.kill_mode == "mixed"
                && self.restart == Restart::OnFailure
                && self.restart_sec == "2",
            "Unexpected original unit"
        );
        Ok(())
    }
}

/// Linux waitid si_code as exposed by systemctl, including zero before a process has exited.
#[derive(Deserialize, Eq, PartialEq)]
#[serde(variant_identifier)]
enum ChildCode {
    #[serde(rename = "0")]
    Running,
    #[serde(rename = "1")]
    Exited,
    #[serde(rename = "2")]
    Killed,
    #[serde(rename = "3")]
    Dumped,
}

/// Keep other systemctl properties open to harmless additions by the installed manager.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Status<'a> {
    #[serde(rename = "Type")]
    kind: &'a str,
    notify_access: &'a str,
    description: &'a str,
    #[serde(rename = "WatchdogUSec")]
    watchdog: &'a str,
    #[serde(rename = "TimeoutStartUSec")]
    start: &'a str,
    #[serde(rename = "TimeoutStopUSec")]
    stop: &'a str,
    kill_mode: &'a str,
    restart: Restart,
    active_state: State,
    sub_state: &'a str,
    result: ResultCode,
    #[serde(rename = "MainPID", deserialize_with = "decimal")]
    pid: u64,
    #[serde(rename = "NRestarts", deserialize_with = "decimal")]
    restarts: u64,
    #[serde(rename = "WatchdogTimestampMonotonic", deserialize_with = "decimal")]
    pulse: u64,
    #[serde(deserialize_with = "decimal")]
    exec_main_status: u64,
    exec_main_code: ChildCode,
}

impl Status<'_> {
    fn policy(&self, unit: &str, restart: Restart) -> AnyhowResult<()> {
        ensure!(
            self.kind == "notify"
                && self.notify_access == "main"
                && self.description == unit
                && self.watchdog == "30s"
                && self.start == "1min 30s"
                && self.stop == "1min 30s"
                && self.kill_mode == "mixed"
                && self.restart == restart
                && self.pid <= i32::MAX as u64
                && self.exec_main_status <= 255,
            "Wrong effective service policy or process status"
        );
        Ok(())
    }

    fn running(&self, unit: &str, restart: Restart, restarts: u64) -> AnyhowResult<()> {
        self.policy(unit, restart)?;
        ensure!(
            self.active_state == State::Active
                && self.sub_state == "running"
                && self.result == ResultCode::Success
                && self.pid > 1
                && self.restarts == restarts
                && self.exec_main_code == ChildCode::Running
                && self.exec_main_status == 0,
            "Missing running service generation"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
struct Footprint<'a> {
    #[serde(borrow)]
    memory: BTreeMap<&'a str, &'a str>,
    #[serde(borrow)]
    threads: BTreeMap<&'a str, u64>,
}

impl Footprint<'_> {
    fn verify(&self) -> AnyhowResult<()> {
        for name in ["VmRSS", "VmSize", "VmStk", "VmHWM"] {
            self.memory
                .get(name)
                .and_then(|raw| raw.strip_suffix(" kB"))
                .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|v| v.parse::<u64>().ok())
                .and_then(|v| v.checked_mul(1024))
                .filter(|&v| v > 0)
                .with_context(|| format!("Invalid systemd process memory {name}"))?;
        }
        ensure!(
            !self.threads.is_empty()
                && self
                    .threads
                    .iter()
                    .all(|(name, &n)| !name.trim().is_empty() && n > 0),
            "No service thread observations"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceWorker {
    pid: u64,
    host_sha256: String,
    results: [Assessment; 2],
}

impl ServiceWorker {
    fn verify(&self, pid: u64, host: &str) -> AnyhowResult<()> {
        ensure!(
            self.pid == pid && self.host_sha256 == host,
            "Unrelated service worker"
        );
        LINUX_PAIR.verify(&self.results[0], &self.results[1])
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pulse<'a> {
    iec_workers: [ServiceWorker; 2],
    #[serde(borrow)]
    first: Status<'a>,
    subsequent_pulse: Status<'a>,
    restarted: Status<'a>,
    interruption: Signal,
    #[serde(borrow, deserialize_with = "Option::deserialize")]
    watchdog_failure: Option<Status<'a>>,
    process: Footprint<'a>,
    prior_run: RunId,
    rows: [Slot; 2],
    exit_receipt: Retirement,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Startup<'a> {
    #[serde(borrow)]
    owner: Status<'a>,
    deadline: Status<'a>,
    seconds: f64,
    unforwarded_notifications: Vec<&'a str>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Shutdown<'a> {
    #[serde(borrow)]
    owner: Status<'a>,
    deadline: Status<'a>,
    seconds: f64,
    ignored_signals: &'a str,
    replacement: Status<'a>,
    rows: [Slot; 2],
    retirement: Retirement,
}

#[derive(Deserialize)]
struct Record<'a> {
    case: Scenario,
    invocation: &'a str,
    service: &'a str,
    manager: &'a str,
    uid: u32,
    retired: [&'a str; 2],
    #[serde(borrow)]
    host_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    runner_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    unit_sha256: Fingerprint<'a>,
    #[serde(rename = "database_device")]
    _device: u64,
    database_inode: u64,
    original_rows: [Slot; 1],
    #[serde(borrow)]
    properties: Unit<'a>,
}

fn rotation(original: Slot, rows: [Slot; 2], retirement: Retirement) -> AnyhowResult<RunId> {
    let (Slot(0, first, None), [Slot(0, active, None), Slot(1, previous, None)]) = (original, rows)
    else {
        anyhow::bail!("Expected two unsealed SQLite service generations")
    };
    ensure!(
        first == previous && active != first,
        "Wrong service run rotation"
    );
    retirement.verify(active)?;
    Ok(active)
}

fn timeout(
    unit: &str,
    owner: &Status<'_>,
    deadline: &Status<'_>,
    seconds: f64,
) -> AnyhowResult<Duration> {
    owner.policy(unit, Restart::No)?;
    deadline.policy(unit, Restart::No)?;
    ensure!(
        owner.pid > 1
            && owner.restarts == 0
            && owner.result == ResultCode::Success
            && owner.exec_main_status == 0
            && owner.exec_main_code == ChildCode::Running
            && deadline.active_state == State::Failed
            && deadline.sub_state == "failed"
            && deadline.result == ResultCode::Timeout
            && deadline.pid == 0
            && deadline.restarts == 0
            && deadline.pulse == 0
            && (89.0..=105.0).contains(&seconds),
        "Different manager deadline or termination policy"
    );
    Ok(Duration::try_from_secs_f64(seconds)?)
}

impl Pulse<'_> {
    fn verify(
        self,
        scenario: Scenario,
        name: &str,
        original: Slot,
        host: &str,
    ) -> AnyhowResult<RunId> {
        self.iec_workers[0].verify(self.first.pid, host)?;
        self.iec_workers[1].verify(self.restarted.pid, host)?;
        self.first.running(name, Restart::OnFailure, 0)?;
        self.subsequent_pulse.running(name, Restart::OnFailure, 0)?;
        self.restarted.running(name, Restart::OnFailure, 1)?;
        ensure!(
            self.first.pid == self.subsequent_pulse.pid
                && self.restarted.pid != self.first.pid
                && self.subsequent_pulse.pulse > self.first.pulse
                && self.prior_run == original.1,
            "Missing pulse or incorrect process rotation"
        );
        self.process.verify()?;
        match (scenario, self.interruption, self.watchdog_failure) {
            (Scenario::Lifecycle, Signal::Kill, None) => {}
            (Scenario::Watchdog, Signal::Stop, Some(failure)) => {
                failure.policy(name, Restart::OnFailure)?;
                ensure!(
                    failure.result == ResultCode::Watchdog
                        && (failure.pid == 0 || failure.pid == self.first.pid)
                        && failure.restarts <= 1,
                    "Missing watchdog expiry for interrupted owner"
                );
            }
            _ => anyhow::bail!("Incorrect service interruption"),
        }
        rotation(original, self.rows, self.exit_receipt)
    }
}

/// Only these validated values participate in cross-case comparisons.
pub(super) struct Observation<'a> {
    pub(super) invocation: Uuid,
    pub(super) manager: &'a str,
    pub(super) first: RunId,
    pub(super) resumed: Option<RunId>,
    pub(super) deadline: Option<Duration>,
}

impl<'a> Observation<'a> {
    pub(super) fn read(
        scenario: Scenario,
        raw: &'a Value,
        files: &BTreeMap<String, String>,
        user: u32,
        manager: &str,
    ) -> AnyhowResult<Self> {
        let record = Record::deserialize(raw)
            .with_context(|| format!("Invalid {} service evidence", scenario.name()))?;
        ensure!(
            record.case == scenario,
            "Service observation belongs to a different scenario"
        );
        let id = Uuid::parse_str(record.invocation)?;
        let [name, recovery] = record.retired;
        let owned = |unit: &str, prefix: &str| {
            unit.strip_prefix(prefix)
                .and_then(|n| n.strip_suffix(".service"))
                == Some(record.invocation)
        };
        ensure!(
            id.get_version_num() == 4
                && id.simple().encode_lower(&mut Uuid::encode_buffer()) == record.invocation
                && user > 0
                && record.uid == user
                && record.service == name
                && owned(name, "ng-lifecycle-")
                && owned(recovery, "ng-lifecycle-recovery-")
                && super::manager_version(record.manager, manager),
            "Service executed on a different platform, user or unit"
        );
        for (name, claim) in [
            (HOST, record.host_sha256),
            (UNIT, record.unit_sha256),
            ("runner", record.runner_sha256),
        ] {
            ensure!(
                files
                    .get(name)
                    .is_some_and(|sha| sha == <&str>::from(claim)),
                "Unbound systemd result for {}: {name}",
                scenario.name()
            );
        }
        record.properties.verify()?;
        let [original] = record.original_rows;
        let first = original.1;
        ensure!(
            original.0 == 0 && record.database_inode > 0,
            "Missing original service database slot"
        );
        // The peer emits one flat object. Hand the selected phase only its own
        // fields, borrowing nested systemd properties instead of buffering them
        // through both serde flatten and an internally tagged enum.
        let fields = raw
            .as_object()
            .context("Expected service observation")?
            .iter()
            .filter(|(key, _)| {
                !matches!(
                    key.as_str(),
                    "case"
                        | "invocation"
                        | "service"
                        | "manager"
                        | "uid"
                        | "retired"
                        | "host_sha256"
                        | "runner_sha256"
                        | "unit_sha256"
                        | "database_device"
                        | "database_inode"
                        | "original_rows"
                        | "properties"
                )
            })
            .map(|(key, value)| (key.as_str(), value));
        let phase = MapDeserializer::<_, JsonError>::new(fields);
        let (resumed, deadline) = match scenario {
            Scenario::Lifecycle | Scenario::Watchdog => {
                let pulse = Pulse::deserialize(phase)?;
                (
                    Some(pulse.verify(scenario, name, original, record.host_sha256.into())?),
                    None,
                )
            }
            Scenario::StartupDeadline => {
                let start = Startup::deserialize(phase)?;
                let duration = timeout(name, &start.owner, &start.deadline, start.seconds)?;
                ensure!(
                    start.owner.active_state == State::Activating
                        && start.owner.sub_state == "start"
                        && start.owner.pulse == 0
                        && match start.deadline.exec_main_code {
                            ChildCode::Exited => start.deadline.exec_main_status == 0,
                            ChildCode::Killed =>
                                start.deadline.exec_main_status == u64::try_from(libc::SIGTERM)?,
                            ChildCode::Running | ChildCode::Dumped => false,
                        },
                    "Wrong start timeout phase"
                );
                let notices = start.unforwarded_notifications;
                ensure!(
                    notices.len() <= 64
                        && notices
                            .iter()
                            .all(|packet| !packet.is_empty() && packet.len() < 8192),
                    "Oversized service notification"
                );
                let mut events = notices.iter().flat_map(|packet| packet.lines());
                ensure!(
                    events.any(|event| event == "READY=1")
                        && events.any(|event| event == "WATCHDOG=1"),
                    "Missing private READY or subsequent watchdog notification"
                );
                (None, Some(duration))
            }
            Scenario::ShutdownDeadline => {
                let stop = Shutdown::deserialize(phase)?;
                let duration = timeout(name, &stop.owner, &stop.deadline, stop.seconds)?;
                stop.owner.running(name, Restart::No, 0)?;
                stop.replacement.running(recovery, Restart::No, 0)?;
                ensure!(
                    !stop.ignored_signals.is_empty()
                        && stop.ignored_signals.len() <= 16
                        && stop.ignored_signals.bytes().all(|b| b.is_ascii_hexdigit())
                        && u64::from_str_radix(stop.ignored_signals, 16)?
                            & (1 << (libc::SIGPIPE - 1))
                            != 0
                        && stop.deadline.exec_main_code == ChildCode::Killed
                        && stop.deadline.exec_main_status == u64::try_from(libc::SIGKILL)?
                        && stop.replacement.pid != stop.owner.pid,
                    "No interrupted shutdown and fresh recovery"
                );
                (
                    Some(rotation(original, stop.rows, stop.retirement)?),
                    Some(duration),
                )
            }
        };
        Ok(Self {
            invocation: id,
            manager: record.manager,
            first,
            resumed,
            deadline,
        })
    }
}
