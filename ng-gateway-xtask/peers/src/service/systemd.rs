//! Observe the installed notify protocol in per-case systemd user units.
use super::{health, Health};
use crate::storage;
use anyhow::{ensure, Context, Result as AnyhowResult};
use rustix::process::{geteuid, getppid, Pid};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag,
};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Read, Write},
    net::TcpListener,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        net::UnixDatagram,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const HOST: &str = "ng-gateway-bin";
const UNIT: &str = "ng-gateway.service";
const DATABASE: &str = "data/ng-gateway.db";
const STATUS:&str="MainPID,ActiveState,SubState,NRestarts,WatchdogTimestampMonotonic,WatchdogUSec,TimeoutStartUSec,TimeoutStopUSec,Result,Type,NotifyAccess,ExecMainStatus,ExecMainCode,Description,KillMode,Restart";
const REQUIRED: [(&str, &str); 8] = [
    ("Type", "notify"),
    ("NotifyAccess", "main"),
    ("WatchdogSec", "30s"),
    ("TimeoutStartSec", "90s"),
    ("TimeoutStopSec", "90s"),
    ("KillMode", "mixed"),
    ("Restart", "on-failure"),
    ("RestartSec", "2"),
];

type Properties = BTreeMap<String, String>;
type Rows = Vec<(u8, String, Option<u64>)>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Case {
    Lifecycle,
    Watchdog,
    StartupDeadline,
    ShutdownDeadline,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    case: Case,
    id: String,
    uid: u32,
    files: BTreeMap<String, String>,
    samples: [String; 2],
}

fn hash(path: &Path) -> AnyhowResult<String> {
    let mut file = File::open(path)?;
    let mut sha = Sha256::new();
    let mut bytes = [0u8; 65536];
    loop {
        let n = file.read(&mut bytes)?;
        if n == 0 {
            break;
        }
        sha.update(&bytes[..n]);
    }
    Ok(hex::encode(sha.finalize()))
}

fn policy(unit: &Path) -> AnyhowResult<Properties> {
    let mut observed = Properties::new();
    let mut service = false;
    for line in fs::read_to_string(unit)?.lines().map(str::trim) {
        if line.starts_with('[') {
            service = line == "[Service]";
            continue;
        }
        if !service || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            if REQUIRED.iter().any(|(name, _)| *name == key) {
                ensure!(
                    observed.insert(key.into(), value.into()).is_none(),
                    "Duplicate service property"
                );
            }
        }
    }
    for (key, expected) in REQUIRED {
        ensure!(
            observed.get(key).is_some_and(|v| v == expected),
            "Unexpected installed {key}"
        );
    }
    Ok(observed)
}

struct Lab {
    work: PathBuf,
    uid: u32,
    stop: Arc<AtomicBool>,
    parent: Option<Pid>,
    properties: Properties,
    port: u16,
    db: (u64, u64),
}

fn executable(pid: u32, host: &Path) -> AnyhowResult<bool> {
    if pid <= 1 {
        return Ok(false);
    }
    let active = match fs::metadata(format!("/proc/{pid}/exe")) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let expected = host.metadata()?;
    Ok(active.dev() == expected.dev() && active.ino() == expected.ino())
}

fn number(state: &Properties, key: &str) -> AnyhowResult<u64> {
    Ok(state
        .get(key)
        .with_context(|| format!("Missing {key}"))?
        .parse()?)
}

impl Lab {
    fn active(&self) -> AnyhowResult<()> {
        ensure!(
            !self.stop.load(Ordering::Acquire) && getppid() == self.parent,
            "Lifecycle coordinator retired"
        );
        Ok(())
    }

    fn wait<T>(
        &self,
        seconds: u64,
        label: &str,
        mut probe: impl FnMut() -> AnyhowResult<Option<T>>,
    ) -> AnyhowResult<T> {
        let start = Instant::now();
        loop {
            self.active()?;
            if let Some(v) = probe()? {
                return Ok(v);
            }
            ensure!(
                start.elapsed() < Duration::from_secs(seconds),
                "Deadline waiting for {label}"
            );
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// No inherited user manager address or proxy can select another host. Output is bounded
    /// separately from the systemd service's real start and stop deadlines.
    fn command(
        &self,
        program: &Path,
        args: &[&str],
        seconds: u64,
        cleanup: bool,
    ) -> AnyhowResult<String> {
        if !cleanup {
            self.active()?;
        }
        let log = self.work.join("manager.stdout");
        let errors = self.work.join("manager.stderr");
        let output = |p: &Path| {
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(p)
        };
        let mut child = Command::new(program)
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C")
            .env("HOME", &self.work)
            .env("XDG_RUNTIME_DIR", format!("/run/user/{}", self.uid))
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path=/run/user/{}/bus", self.uid),
            )
            .current_dir(&self.work)
            .stdin(Stdio::null())
            .stdout(output(&log)?)
            .stderr(output(&errors)?)
            .spawn()?;
        let started = Instant::now();
        let outcome = (|| -> AnyhowResult<_> {
            loop {
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                if !cleanup {
                    self.active()?;
                }
                ensure!(
                    started.elapsed() < Duration::from_secs(seconds)
                        && log.metadata()?.len() <= 65536
                        && errors.metadata()?.len() <= 65536,
                    "Manager command exceeded its budget"
                );
                thread::sleep(Duration::from_millis(20));
            }
        })();
        let status = match outcome {
            Ok(status) => status,
            Err(e) => {
                if child.try_wait()?.is_none() {
                    let killed = child.kill();
                    child.wait()?;
                    killed?;
                }
                return Err(e);
            }
        };
        ensure!(
            status.success() && log.metadata()?.len() <= 65536 && errors.metadata()?.len() <= 65536,
            "Lifecycle program {} exited {status}",
            program.display()
        );
        Ok(fs::read_to_string(log)?.trim().to_owned())
    }

    fn systemctl(&self, params: &[&str], cleanup: bool) -> AnyhowResult<String> {
        let mut args = vec!["--user", "--no-pager"];
        args.extend(params);
        self.command(Path::new("/usr/bin/systemctl"), &args, 12, cleanup)
    }

    fn state(&self, name: &str, cleanup: bool) -> AnyhowResult<Properties> {
        let mut fields = Properties::new();
        let raw = self.systemctl(&["show", name, &format!("--property={STATUS}")], cleanup)?;
        for line in raw.lines() {
            let (key, value) = line.split_once('=').context("Malformed property")?;
            ensure!(
                fields.insert(key.to_owned(), value.to_owned()).is_none(),
                "Duplicate property {key}"
            );
        }
        ensure!(
            STATUS.split(',').all(|key| fields.contains_key(key))
                && fields["Description"] == name
                && fields["Type"] == "notify"
                && fields["NotifyAccess"] == "main"
                && fields["KillMode"] == "mixed"
                && fields["WatchdogUSec"] == "30s"
                && fields["TimeoutStartUSec"] == "1min 30s"
                && fields["TimeoutStopUSec"] == "1min 30s",
            "Different transient unit or lifecycle policy"
        );
        Ok(fields)
    }

    fn start(&self, name: &str, deadline: Option<Case>) -> AnyhowResult<Instant> {
        let mut args = vec![
            "--user".to_owned(),
            "--no-block".into(),
            format!("--unit={name}"),
            format!("--description={name}"),
            format!("--working-directory={}", self.work.display()),
        ];
        for (key, value) in &self.properties {
            let v = if key == "Restart" && deadline.is_some() {
                "no"
            } else {
                value
            };
            args.push(format!("--property={key}={v}"));
        }
        if deadline == Some(Case::ShutdownDeadline) {
            args.push("--property=KillSignal=SIGPIPE".into());
        }
        args.push("--".into());
        if deadline == Some(Case::StartupDeadline) {
            args.push("/usr/bin/env".into());
            args.push(format!(
                "NOTIFY_SOCKET={}",
                self.work.join("observe.sock").display()
            ));
        }
        args.extend([
            self.work.join(HOST).display().to_string(),
            "--config".into(),
            self.work.join("gateway.toml").display().to_string(),
        ]);
        let start = Instant::now();
        self.command(
            Path::new("/usr/bin/systemd-run"),
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            15,
            false,
        )?;
        Ok(start)
    }

    fn owner(&self, name: &str, state: &str, seconds: u64) -> AnyhowResult<Properties> {
        self.wait(seconds, "private main process", || {
            let values = self.state(name, false)?;
            let pid = u32::try_from(number(&values, "MainPID")?)?;
            if values["ActiveState"] == state && executable(pid, &self.work.join(HOST))? {
                ensure!(
                    fs::metadata(format!("/proc/{pid}"))?.uid() == self.uid,
                    "Different service user"
                );
                return Ok(Some(values));
            }
            Ok(None)
        })
    }

    fn rows(&self) -> AnyhowResult<Rows> {
        storage::lifecycle_rows(&self.work.join(DATABASE), self.db.0, self.db.1)
    }

    fn receipt(&self, rows: &Rows) -> AnyhowResult<Value> {
        let data = self.work.join("data/ng-gateway.db.last-exit.json");
        ensure!(
            data.canonicalize()? == data && data.metadata()?.len() <= 65536,
            "Invalid retirement file"
        );
        let receipt: Value = serde_json::from_slice(&fs::read(data)?)?;
        ensure!(
            receipt["outcome"] == "clean"
                && receipt["run_id"] == rows.first().context("No recovered run")?.1,
            "Missing service retirement"
        );
        Ok(receipt)
    }
}

fn footprint(pid: u32) -> AnyhowResult<Value> {
    let base = PathBuf::from(format!("/proc/{pid}"));
    let mut threads = BTreeMap::<String, usize>::new();
    for item in fs::read_dir(base.join("task"))? {
        match fs::read_to_string(item?.path().join("comm")) {
            Ok(name) => *threads.entry(name.trim().into()).or_default() += 1,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let mut memory = BTreeMap::new();
    let status = fs::read_to_string(base.join("status"))?;
    for (key, v) in status.lines().filter_map(|l| l.split_once(':')) {
        if matches!(key, "VmRSS" | "VmHWM" | "VmStk" | "VmSize") {
            memory.insert(key, v.trim());
        }
    }
    ensure!(
        !threads.is_empty() && memory.len() == 4,
        "Incomplete service process observation"
    );
    Ok(json!({"threads":threads,"memory":memory}))
}

fn rotation(first: &Rows, resumed: &Rows) -> AnyhowResult<()> {
    ensure!(
        first.len() == 1
            && resumed.len() == 2
            && resumed[0].1 != first[0].1
            && resumed[1].1 == first[0].1
            && resumed[1].2.is_none()
            && resumed[0].2.is_none(),
        "Interrupted run was sealed, replaced or replayed"
    );
    Ok(())
}

impl Lab {
    /// The service may report READY while schema validation is unavailable.
    /// Exercise the installed, live Linux executable before and after restart.
    fn worker(&self, pid: u32, request: &Request) -> AnyhowResult<Value> {
        let host = self.work.join(HOST);
        let image = Path::new("/proc").join(pid.to_string()).join("exe");
        let digest = &request.files[HOST];
        let verify = || -> AnyhowResult<()> {
            self.active()?;
            ensure!(
                executable(pid, &host)? && hash(&image)? == *digest,
                "Different live IEC worker image"
            );
            Ok(())
        };
        verify()?;
        let mut outcomes = Vec::new();
        for (xml, expected, verdict) in [
            (&request.samples[0], 0, b'V'),
            (&request.samples[1], 3, b'R'),
        ] {
            // A complete synthetic sample fits below Linux PIPE_BUF without a reader.
            ensure!((1..=512).contains(&xml.len()), "Invalid IEC sample size");
            let (input, mut writer) = io::pipe()?;
            writer.write_all(xml.as_bytes())?;
            drop(writer);
            let mut child = Command::new("/usr/bin/prlimit")
                .env_clear()
                .current_dir(&self.work)
                .args([
                    "--as=268435456:268435456",
                    "--cpu=9:9",
                    "--core=0:0",
                    "--fsize=0:0",
                    "--nofile=64:64",
                    "--nproc=1:1",
                    "--",
                ])
                .arg(&image)
                .args(["--iec-xsd-v1", "2017B6"])
                .arg(xml.len().to_string())
                .args(["16777216", "134217728", "16384"])
                .stdin(input)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            let status = match self.wait(8, "restricted IEC worker", || Ok(child.try_wait()?)) {
                Ok(result) => result,
                Err(error) => {
                    if child.try_wait()?.is_none() {
                        let killed = child.kill();
                        child.wait()?;
                        killed?;
                    }
                    return Err(error);
                }
            };
            let mut marker = Vec::new();
            child
                .stdout
                .take()
                .context("No worker output")?
                .take(2)
                .read_to_end(&mut marker)?;
            let mut diagnostics = Vec::new();
            child
                .stderr
                .take()
                .context("No worker diagnostics")?
                .take(16384)
                .read_to_end(&mut diagnostics)?;
            ensure!(
                status.code() == Some(expected)
                    && marker == [verdict]
                    && diagnostics.len() < 16384
                    && (expected == 0) == diagnostics.is_empty()
                    && (expected == 0 || !std::str::from_utf8(&diagnostics)?.trim().is_empty())
                    && !std::str::from_utf8(&diagnostics)?
                        .chars()
                        .any(char::is_control),
                "Unexpected restricted IEC verdict"
            );
            outcomes.push(json!({
                "result":{"code":status.code(),"marker":char::from(marker[0]),
                    "input_sha256":hex::encode(Sha256::digest(xml.as_bytes()))},
                "diagnostic_sha256":hex::encode(Sha256::digest(&diagnostics))
            }));
        }
        verify()?;
        Ok(json!({"pid":pid,"host_sha256":digest,"results":outcomes}))
    }

    fn pulse(&self, name: &str, request: &Request) -> AnyhowResult<Value> {
        let watchdog = request.case == Case::Watchdog;
        self.start(name, None)?;
        let first = self.owner(name, "active", 25)?;
        let pid = u32::try_from(number(&first, "MainPID")?)?;
        ensure!(
            first["SubState"] == "running"
                && first["Restart"] == "on-failure"
                && health(self.port, Health::Ready)?,
            "Manager readiness and Gateway disagree"
        );
        let initial_worker = self.worker(pid, request)?;
        let prior = self.rows()?;
        let process = footprint(pid)?;
        let start = number(&first, "WatchdogTimestampMonotonic")?;
        let pulse = self.wait(30, "subsequent watchdog pulse", || {
            let next = self.state(name, false)?;
            ensure!(
                u32::try_from(number(&next, "MainPID")?)? == pid && next["NRestarts"] == "0",
                "Watchdog owner changed"
            );
            Ok((number(&next, "WatchdogTimestampMonotonic")? > start).then_some(next))
        })?;
        ensure!(
            health(self.port, Health::Live)? && executable(pid, &self.work.join(HOST))?,
            "Wrong service at interruption"
        );
        let signal = if watchdog { "SIGSTOP" } else { "SIGKILL" };
        self.systemctl(
            &[
                "kill",
                "--kill-whom=main",
                &format!("--signal={signal}"),
                name,
            ],
            false,
        )?;
        let failure = if watchdog {
            Some(self.wait(45, "systemd watchdog", || {
                let value = self.state(name, false)?;
                Ok((value["Result"] == "watchdog").then_some(value))
            })?)
        } else {
            None
        };
        let restarted = self.wait(90, "installed restart policy", || {
            let v = self.state(name, false)?;
            ensure!(
                number(&v, "NRestarts")? <= 1,
                "More than one service restart"
            );
            let next = u32::try_from(number(&v, "MainPID")?)?;
            Ok((v["ActiveState"] == "active"
                && v["SubState"] == "running"
                && v["NRestarts"] == "1"
                && next != pid
                && executable(next, &self.work.join(HOST))?)
            .then_some(v))
        })?;
        ensure!(
            health(self.port, Health::Ready)?,
            "Replacement service not ready"
        );
        let resumed_worker =
            self.worker(u32::try_from(number(&restarted, "MainPID")?)?, request)?;
        let rows = self.rows()?;
        rotation(&prior, &rows)?;
        self.stop_and_wait(name, false)?;
        let exit = self.receipt(&rows)?;
        Ok(
            json!({"service":name,"first":first,"subsequent_pulse":pulse,"restarted":restarted,
            "iec_workers":[initial_worker,resumed_worker],
            "interruption":signal,"watchdog_failure":failure,"process":process,"rows":rows,"original_rows":prior,
            "exit_receipt":exit,"prior_run":rows[1].1}),
        )
    }

    fn deadline(&self, name: &str, recovery: &str, case: Case) -> AnyhowResult<Value> {
        let mut evidence = json!({});
        let mut unforwarded = Vec::new();
        let mut observer = None;
        let (start, main) = if case == Case::StartupDeadline {
            let receiver = UnixDatagram::bind(self.work.join("observe.sock"))?;
            receiver.set_read_timeout(Some(Duration::from_millis(300)))?;
            let start = self.start(name, Some(case))?;
            let main = self.owner(name, "activating", 10)?;
            self.wait(20, "private READY", || {
                let mut packet = [0; 8192];
                let size = match receiver.recv(&mut packet) {
                    Ok(size) => size,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        return Ok(None)
                    }
                    Err(e) => return Err(e.into()),
                };
                ensure!(
                    size > 0 && size < packet.len() && unforwarded.len() < 64,
                    "Oversized notification"
                );
                let notice = std::str::from_utf8(&packet[..size])?;
                unforwarded.push(notice.to_owned());
                Ok(notice.lines().any(|line| line == "READY=1").then_some(()))
            })?;
            ensure!(
                health(self.port, Health::Ready)?
                    && self.state(name, false)?["ActiveState"] == "activating",
                "Manager incorrectly received readiness"
            );
            // Continue draining the private socket. Dropping it after READY rejects the
            // next watchdog datagram and tests a different failure than a start timeout.
            receiver.set_nonblocking(true)?;
            observer = Some(receiver);
            (start, main)
        } else {
            self.start(name, Some(case))?;
            let main = self.owner(name, "active", 15)?;
            let pid = number(&main, "MainPID")?;
            let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
            let ignored = status
                .lines()
                .find_map(|line| line.strip_prefix("SigIgn:"))
                .context("No ignored signal mask")?
                .trim();
            ensure!(
                u64::from_str_radix(ignored, 16)? & (1 << (libc::SIGPIPE - 1)) != 0
                    && health(self.port, Health::Ready)?,
                "Private host did not ignore the selected stop signal"
            );
            evidence["ignored_signals"] = json!(ignored);
            let start = Instant::now();
            self.systemctl(&["--no-block", "stop", name], false)?;
            (start, main)
        };
        let deadline = self.wait(105, "manager deadline", || {
            if let Some(socket) = &observer {
                let mut bytes = [0u8; 8192];
                loop {
                    match socket.recv(&mut bytes) {
                        Ok(size) if size > 0 && size < bytes.len() && unforwarded.len() < 64 => {
                            unforwarded.push(std::str::from_utf8(&bytes[..size])?.to_owned());
                        }
                        Ok(_) => anyhow::bail!("Unbounded or truncated service datagram"),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            let value = self.state(name, false)?;
            Ok((value["ActiveState"] == "failed").then_some(value))
        })?;
        if observer.is_some() {
            ensure!(
                unforwarded
                    .iter()
                    .any(|notice| notice.lines().any(|s| s == "WATCHDOG=1")),
                "Private receiver did not retain live pulses"
            );
            evidence["unforwarded_notifications"] = json!(unforwarded);
        }
        let seconds = start.elapsed().as_secs_f64();
        ensure!(
            (89.0..=105.0).contains(&seconds)
                && deadline["Result"] == "timeout"
                && deadline["Restart"] == "no",
            "Manager deadline after {seconds:.3}s, result {}, restart {}",
            deadline["Result"],
            deadline["Restart"]
        );
        let first = self.rows()?;
        ensure!(first.len() == 1, "Invalid initial lifecycle slot count");
        if case == Case::ShutdownDeadline {
            ensure!(
                number(&deadline, "ExecMainStatus")? == u64::try_from(libc::SIGKILL)?,
                "Unresponsive owner did not receive SIGKILL"
            );
            self.start(recovery, Some(Case::Lifecycle))?;
            let replacement = self.owner(recovery, "active", 15)?;
            let rows = self.rows()?;
            rotation(&first, &rows)?;
            ensure!(
                health(self.port, Health::Ready)?,
                "Replacement host unavailable"
            );
            self.stop_and_wait(recovery, false)?;
            evidence["retirement"] = self.receipt(&rows)?;
            evidence["rows"] = json!(rows);
            evidence["replacement"] = json!(replacement);
        }
        evidence["seconds"] = json!(seconds);
        evidence["deadline"] = json!(deadline);
        evidence["owner"] = json!(main);
        evidence["original_rows"] = json!(first);
        Ok(evidence)
    }
}

impl Lab {
    fn listed(&self, name: &str, cleanup: bool) -> AnyhowResult<bool> {
        let raw = self.systemctl(
            &["list-units", "--plain", "--no-legend", "--all", name],
            cleanup,
        )?;
        Ok(raw
            .lines()
            .any(|line| line.split_whitespace().next() == Some(name)))
    }

    fn stop_and_wait(&self, name: &str, cleanup: bool) -> AnyhowResult<()> {
        if !self.listed(name, cleanup)? {
            return Ok(());
        }
        let initial = self.state(name, cleanup)?;
        if matches!(initial["ActiveState"].as_str(), "active" | "activating") {
            self.systemctl(&["--no-block", "stop", name], cleanup)?;
        }
        let start = Instant::now();
        while self.listed(name, cleanup)? {
            let now = self.systemctl(
                &["show", name, "--property=ActiveState,Description"],
                cleanup,
            )?;
            let mut lines = now.lines();
            if lines.any(|line| line == "ActiveState=failed") {
                ensure!(
                    now.lines()
                        .any(|line| line.strip_prefix("Description=") == Some(name)),
                    "Changed service owner"
                );
                self.systemctl(&["reset-failed", name], cleanup)?;
            }
            ensure!(
                start.elapsed() < Duration::from_secs(100),
                "Owned service survived stop"
            );
            thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    fn execute(&self, request: &Request) -> AnyhowResult<Value> {
        let manager = self.command(Path::new("/usr/bin/systemctl"), &["--version"], 10, false)?;
        let version = manager.lines().next().context("Missing service manager")?;
        ensure!(
            version.starts_with("systemd "),
            "Invalid systemd implementation"
        );
        let name = format!("ng-lifecycle-{}.service", request.id);
        let recovery = format!("ng-lifecycle-recovery-{}.service", request.id);
        ensure!(
            !self.listed(&name, false)? && !self.listed(&recovery, false)?,
            "Unit already in use"
        );
        let results = match request.case {
            Case::Lifecycle | Case::Watchdog => self.pulse(&name, request),
            Case::StartupDeadline | Case::ShutdownDeadline => {
                self.deadline(&name, &recovery, request.case)
            }
        };
        let mut errors = Vec::new();
        for unit in [&name, &recovery] {
            if let Err(error) = self.stop_and_wait(unit, true) {
                errors.push(format!("{unit}: {error:#}"));
            }
        }
        if !errors.is_empty() {
            let cleanup = errors.join(", ");
            return match results {
                Err(primary) => Err(primary).context(format!("Service cleanup failed: {cleanup}")),
                Ok(_) => Err(anyhow::anyhow!("Service cleanup failed: {cleanup}")),
            };
        }
        let mut result = results?;
        let after = self.work.join(DATABASE).metadata()?;
        ensure!(
            (after.dev(), after.ino()) == self.db,
            "Service replaced its database"
        );
        result["manager"] = json!(version);
        result["properties"] = json!(self.properties);
        result["database_inode"] = json!(self.db.1);
        result["database_device"] = json!(self.db.0);
        result["case"] = json!(request.case);
        result["uid"] = json!(self.uid);
        result["invocation"] = json!(request.id);
        result["service"] = json!(name);
        result["retired"] = json!([name, recovery]);
        Ok(result)
    }
}

fn one(work: &Path, root: &Path, request: &Request) -> AnyhowResult<Value> {
    let uid = geteuid().as_raw();
    ensure!(
        uid != 0 && request.uid == uid && request.files.len() == 3,
        "Unexpected service user or inventory"
    );
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM] {
        flag::register(signal, Arc::clone(&stop))?;
    }
    let runner = env::current_exe()?.canonicalize()?;
    let mut sources = Vec::new();
    for (name, input) in [
        ("runner", runner),
        (HOST, root.join(HOST)),
        (UNIT, root.join(UNIT)),
    ] {
        let digest = request
            .files
            .get(name)
            .context("Incomplete process manifest")?;
        ensure!(
            input.canonicalize()? == input && input.is_file() && hash(&input)? == *digest,
            "Changed service input {name}"
        );
        if name == HOST {
            let staged = work.join(name);
            fs::copy(&input, &staged)?;
            fs::set_permissions(&staged, Permissions::from_mode(0o500))?;
            ensure!(
                hash(&staged)? == *digest && staged.metadata()?.uid() == uid,
                "Service image transfer mismatch"
            );
        }
        sources.push((input, digest));
    }
    let properties = policy(&root.join(UNIT))?;
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let mut lab = Lab {
        work: work.to_owned(),
        uid,
        stop,
        parent: getppid(),
        properties,
        port,
        db: (0, 0),
    };
    let config = work.join("gateway.toml");
    fs::write(&config,format!("[general]\nruntime_dir={}\n[web]\nhost=\"127.0.0.1\"\nport={port}\n[web.ui]\nenabled=false\n",
        serde_json::to_string(work)?))?;
    lab.command(
        &work.join(HOST),
        &["--init-empty", "--config", "gateway.toml"],
        45,
        false,
    )?;
    let file = work.join(DATABASE);
    let metadata = file.symlink_metadata()?;
    ensure!(
        file.canonicalize()? == file && metadata.is_file() && metadata.uid() == uid,
        "Changed service database owner"
    );
    lab.db = (metadata.dev(), metadata.ino());
    let mut proof = lab.execute(request)?;
    for (name, key) in [
        (HOST, "host_sha256"),
        (UNIT, "unit_sha256"),
        ("runner", "runner_sha256"),
    ] {
        proof[key] = json!(request.files[name]);
    }
    for (path, checksum) in sources {
        ensure!(hash(&path)? == *checksum, "Changed selected service input");
    }
    ensure!(
        hash(&work.join(HOST))? == request.files[HOST],
        "Replaced guest executable"
    );
    lab.active()?;
    Ok(proof)
}

pub(crate) fn run() -> AnyhowResult<()> {
    let mut input = Vec::new();
    io::stdin().take(4097).read_to_end(&mut input)?;
    ensure!(input.len() <= 4096, "Oversized service request");
    let request: Request = serde_json::from_slice(&input)?;
    let id = Uuid::parse_str(&request.id)?;
    ensure!(
        id.get_version_num() == 4 && id.simple().to_string() == request.id,
        "Invalid service ownership marker"
    );
    let work = Path::new("/tmp").join(format!("ng-lab-{id}"));
    fs::DirBuilder::new().mode(0o700).create(&work)?;
    let result = one(&work, &env::current_dir()?, &request);
    let cleanup = fs::remove_dir_all(&work);
    let record = match (result, cleanup) {
        (Ok(v), Ok(())) => v,
        (Err(primary), Err(error)) => {
            return Err(primary).context(format!("Guest directory retirement: {error}"))
        }
        (Err(error), _) => return Err(error),
        (_, Err(error)) => return Err(error.into()),
    };
    println!("{}", serde_json::to_string(&record)?);
    Ok(())
}
