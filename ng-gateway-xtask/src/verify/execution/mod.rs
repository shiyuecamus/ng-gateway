//! One synchronous owner per external command and its operating-system group.
use self::group::Retirement;
use super::{
    kafka,
    terminal::{EnvironmentStop, ExitPolicy, ProcessFacts, TerminalState},
};
use crate::build_artifacts;
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use chrono::{DateTime, Utc};
use group::Group;
use rustix::{
    fs::statvfs,
    process::{getppid, Pid},
    time::{clock_gettime, ClockId},
};
use serde::{Deserialize, Serialize};
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag::register_usize,
    low_level::unregister,
    SigId,
};
use std::{
    env,
    ffi::OsStr,
    fmt::{Display, Formatter, Result as FmtResult},
    fs::File,
    io::{Read, Seek, SeekFrom},
    iter,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender, TryRecvError},
        Arc,
    },
    thread::{self, Builder as ThreadBuilder},
    time::{Duration, Instant},
};
use streams::{Log, Output, Streams};

mod group;
pub(crate) mod storage;
pub(super) mod streams;
#[cfg(test)]
#[path = "../../../tests/unit/worker_lifecycle.rs"]
mod tests;

/// Per-command stdout and stderr are independently bounded, including during replay.
pub(super) const LOG_BYTES: u64 = 64 * 1024 * 1024;
/// Two subscribed lanes, each up to 250 * 1000 observed samples,
/// plus bounded routing headers. Only the identified Mosquitto consumer
/// can use this raw data pipe. Ordinary stdout and all stderr keep their caps.
pub(super) const SUBSCRIBER_BYTES: u64 = 512 * 1024 * 1024;

const SAMPLE_PERIOD: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(250);

/// A single-slot development invocation must not oversubscribe another independent build.
pub(crate) fn build_jobs() -> &'static str {
    match env::var_os("CARGO_BUILD_JOBS").as_deref() {
        Some(value) if value == "1" => "1",
        _ => "2",
    }
}

/// Preserve 128 + signal at the outer CLI, even when publishing the report failed.
#[derive(Debug)]
pub(crate) struct Interrupted(pub(crate) i32);

impl Display for Interrupted {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "INTERRUPTED by external signal {}", self.0)
    }
}

/// One cancellation scope spans all admissions within an invocation.
pub(crate) struct RunContext {
    parent: Option<Pid>,
    signal: Arc<AtomicUsize>,
    handlers: Vec<SigId>,
    services: Vec<Arc<AtomicBool>>,
    deadline: Option<Instant>,
}

impl RunContext {
    /// An already owned external resource must still be retired after cancellation.
    /// Only bounded teardown commands may borrow this scope.
    pub(super) fn teardown() -> Self {
        Self {
            parent: getppid(),
            signal: Arc::new(AtomicUsize::new(0)),
            handlers: Vec::new(),
            services: Vec::new(),
            deadline: None,
        }
    }

    /// Child operations share cancellation and can only shorten an enclosing deadline.
    pub(crate) fn bounded(&self, budget: Duration) -> AnyhowResult<Self> {
        self.check_active()?;
        let end = Instant::now()
            .checked_add(budget)
            .context("Invalid operation deadline")?;
        Ok(Self {
            parent: self.parent,
            signal: Arc::clone(&self.signal),
            handlers: Vec::new(),
            services: self.services.clone(),
            deadline: Some(self.deadline.map_or(end, |outer| outer.min(end))),
        })
    }

    /// A cancelled owner may not publish a staged directory or begin another step.
    pub(crate) fn check_active(&self) -> AnyhowResult<()> {
        match self.interruption() {
            None => Ok(()),
            Some(Stop::Signal(number)) => {
                Err(anyhow::anyhow!("Run was cancelled").context(Interrupted(number)))
            }
            Some(Stop::Timeout) => Err(AnyhowError::msg(EnvironmentStop::Deadline)),
            Some(Stop::ServiceExited) => anyhow::bail!("Required service exited"),
            _ => anyhow::bail!("Command coordinator exited"),
        }
    }

    /// Signal handlers only set flags. All resource retirement runs in ordinary code.
    pub(crate) fn install() -> AnyhowResult<Self> {
        let mut run = Self {
            parent: getppid(),
            signal: Arc::new(AtomicUsize::new(0)),
            handlers: Vec::with_capacity(2),
            services: Vec::new(),
            deadline: None,
        };
        for number in [SIGINT, SIGTERM] {
            run.handlers.push(register_usize(
                number,
                Arc::clone(&run.signal),
                number as usize,
            )?);
        }
        Ok(run)
    }

    /// Detect a cancelled or lost coordinator even when it could not forward a signal.
    fn interruption(&self) -> Option<Stop> {
        let signal = self.signal.load(Ordering::Acquire);
        if signal != 0 {
            Some(Stop::Signal(signal as i32))
        } else if getppid() != self.parent {
            Some(Stop::CallerExited)
        } else if self.deadline.is_some_and(|end| Instant::now() >= end) {
            Some(Stop::Timeout)
        } else if self
            .services
            .iter()
            .any(|flag| flag.load(Ordering::Acquire))
        {
            Some(Stop::ServiceExited)
        } else {
            None
        }
    }
}

impl Drop for RunContext {
    fn drop(&mut self) {
        for handler in self.handlers.drain(..) {
            unregister(handler);
        }
    }
}

/// The command's first stopping condition, before attempting cleanup.
enum Stop {
    Completed,
    Timeout,
    Signal(i32),
    CallerExited,
    ServiceExited,
    RetireService,
}

/// The client owns the sender for the duration of its call, including unwinding.
struct Service {
    started: SyncSender<u32>,
    client: Receiver<()>,
    policy: ExitPolicy,
    retirement: Option<(PathBuf, Duration)>,
    requires_confirmation: bool,
}

/// The independent C reference peer deliberately re-raises the original TERM after closing sockets.
#[derive(Clone, Copy)]
pub(crate) enum ServiceExit<'a> {
    /// Publish the owned teardown marker, then accept only the natural successful exit.
    RetirementFile(&'a Path, Duration),
    /// Release the abort trigger only after successful readiness and journal verification.
    Abort(&'a Path, Duration),
    /// Interrupt only after an independent observer proves the durable pre-commit state.
    InterruptedSubmission,
    Success,
    ReissuedTerm,
}

/// A controlled tool invocation. Arguments are passed as OS strings, never parsed by a shell.
pub(crate) struct CommandSpec {
    command: Command,
    timeout: Duration,
    poll: Duration,
    term_grace: Duration,
    kill_grace: Duration,
    limit: Output,
    service: Option<Service>,
}

/// A comparable process interval in the host's monotonic clock domain.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Interval {
    pub(crate) start: u64,
    pub(crate) end: u64,
}

impl Interval {
    /// Validate a single measured clock, including the seconds projection.
    pub(super) fn duration(&self, seconds: f64) -> AnyhowResult<Duration> {
        let duration = self
            .end
            .checked_sub(self.start)
            .filter(|&n| n != 0)
            .context("Invalid monotonic process interval")?;
        ensure!(
            duration as f64 / 1e9 == seconds,
            "Process duration disagrees with monotonic interval"
        );
        Ok(Duration::from_nanos(duration))
    }
}

/// All process facts survive a missing report, an abnormal exit or a failed log readback.
#[derive(Debug, Serialize, Deserialize)]
#[serde(from = "CommandRecord")]
pub(crate) struct ProcessOutcome {
    pub(crate) state: TerminalState,
    #[serde(flatten)]
    pub(crate) facts: ProcessFacts,
    pub(crate) argv: Vec<String>,
    pub(crate) cwd: PathBuf,
    at_utc: String,
    pub(crate) monotonic_ns: Interval,
    elapsed_seconds: f64,
    free_bytes_at_start: Option<u64>,
    minimum_free_bytes: Option<u64>,
    pub(crate) log: Option<Log>,
    pub(crate) stderr: Option<Log>,
}

// A flat command is a closed wire record. Serde cannot combine flatten and
// deny_unknown_fields when decoding. Require even nullable events and streams.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandRecord {
    state: TerminalState,
    #[serde(deserialize_with = "Option::deserialize")]
    exit_code: Option<i32>,
    #[serde(deserialize_with = "Option::deserialize")]
    termination_signal: Option<i32>,
    #[serde(deserialize_with = "Option::deserialize")]
    external_signal: Option<i32>,
    #[serde(deserialize_with = "Option::deserialize")]
    environment_stop: Option<EnvironmentStop>,
    #[serde(deserialize_with = "Option::deserialize")]
    runner_error: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    cleanup_error: Option<String>,
    unretired_group_members_after_leader_exit: Vec<i32>,
    term_sent: bool,
    kill_sent: bool,
    argv: Vec<String>,
    cwd: PathBuf,
    at_utc: String,
    monotonic_ns: Interval,
    elapsed_seconds: f64,
    #[serde(deserialize_with = "Option::deserialize")]
    free_bytes_at_start: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    minimum_free_bytes: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    log: Option<Log>,
    #[serde(deserialize_with = "Option::deserialize")]
    stderr: Option<Log>,
}

impl From<CommandRecord> for ProcessOutcome {
    fn from(record: CommandRecord) -> Self {
        Self {
            state: record.state,
            facts: ProcessFacts {
                exit_code: record.exit_code,
                termination_signal: record.termination_signal,
                external_signal: record.external_signal,
                environment_stop: record.environment_stop,
                runner_error: record.runner_error,
                cleanup_error: record.cleanup_error,
                unretired_group_members_after_leader_exit: record
                    .unretired_group_members_after_leader_exit,
                term_sent: record.term_sent,
                kill_sent: record.kill_sent,
            },
            argv: record.argv,
            cwd: record.cwd,
            at_utc: record.at_utc,
            monotonic_ns: record.monotonic_ns,
            elapsed_seconds: record.elapsed_seconds,
            free_bytes_at_start: record.free_bytes_at_start,
            minimum_free_bytes: record.minimum_free_bytes,
            log: record.log,
            stderr: record.stderr,
        }
    }
}

/// Only actual resource errors affect the command. Missing telemetry is not a veto.
fn free_bytes(path: &Path) -> Option<u64> {
    let stats = statvfs(path).ok()?;
    stats.f_bavail.checked_mul(stats.f_frsize)
}

/// Use a common monotonic origin for commands observed by this host.
pub(super) fn now_ns() -> AnyhowResult<u64> {
    let now = clock_gettime(ClockId::Monotonic);
    let duration = Duration::try_from(now)?;
    Ok(u64::try_from(duration.as_nanos())?)
}

impl CommandSpec {
    /// Only workspace builds may use the checkout's selected Cargo cache.
    pub(crate) fn cargo(root: &Path, timeout: Duration) -> AnyhowResult<Self> {
        let mut command = Self::tool("cargo", root, timeout)?;
        command.inherit(&[
            "HOME",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "RUSTUP_TOOLCHAIN",
            "CARGO_NET_OFFLINE",
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
        ]);
        Ok(command)
    }

    /// Resolve an explicitly selected native program before changing working directories.
    pub(crate) fn tool(name: &str, cwd: &Path, timeout: Duration) -> AnyhowResult<Self> {
        let path = env::var_os("PATH").context("No search path for host tools")?;
        let executable = env::split_paths(&path)
            .filter(|p| p.is_absolute())
            .map(|p| p.join(name))
            .find(|p| {
                p.metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
            .with_context(|| format!("Missing host tool: {name}"))?;
        Self::new(&executable, cwd, timeout)
    }

    /// A smaller role-specific output ceiling is enforced while the process is running.
    pub(crate) fn limit_output(&mut self, bytes: u64) -> AnyhowResult<()> {
        ensure!(
            matches!(self.limit,Output::Logs(current) if (1..=current).contains(&bytes)),
            "Invalid command output ceiling"
        );
        self.limit = Output::Logs(bytes);
        Ok(())
    }

    /// Drain both bounded pipes without recording potentially credential-bearing tool output.
    pub(crate) fn private_output(&mut self) -> AnyhowResult<()> {
        let Output::Logs(limit) = self.limit else {
            anyhow::bail!("Incompatible private output mode")
        };
        self.limit = Output::Private(limit);
        Ok(())
    }

    /// Register a dedicated data stream from a single owned container. This
    /// does not grant additional logging to the gateway, relay or general tools.
    pub(super) fn observe_telemetry(
        &mut self,
        container: &str,
        expected: &[&str],
    ) -> AnyhowResult<()> {
        let args = self
            .command
            .get_args()
            .map(|a| a.to_str().context("Invalid MQTT argument"))
            .collect::<AnyhowResult<Vec<_>>>()?;
        ensure!(
            matches!(self.limit, Output::Logs(LOG_BYTES))
                && Path::new(self.command.get_program())
                    .file_name()
                    .is_some_and(|n| n == "docker")
                && container.len() == 64
                && container.bytes().all(|b| b.is_ascii_hexdigit())
                && matches!(args.as_slice(),["--host",socket,"exec",id,tail @ ..]
               if socket.starts_with("unix:///") && *id==container && tail==expected
               &&matches!(*tail,["mosquitto_sub","-h","127.0.0.1","-V","mqttv311","-i","ng-audit","-q","1","-t","v1/gateway/telemetry","-W",seconds,"-F","%j"]
                    if seconds=="3300"||(seconds=="87000"&&self.timeout==Duration::from_secs(87_030)))),
            "Only the original telemetry observer can retain this stream"
        );
        self.limit = Output::Telemetry;
        Ok(())
    }

    /// Only the pinned console consumer emits raw topic bytes on stdout.
    pub(super) fn read_topic(
        mut self,
        run: &RunContext,
        output: &Path,
    ) -> AnyhowResult<ProcessOutcome> {
        ensure!(
            matches!(self.limit, Output::Logs(LOG_BYTES))
                && self.command.get_args().any(|arg| arg == kafka::CONSUMER),
            "Only the registered Kafka consumer can stream a topic"
        );
        self.limit = Output::KafkaTopic;
        self.run(run, output, &[])
    }

    /// Project only the minimum shared environment. Owners add role-specific inputs.
    pub(crate) fn new(program: &Path, cwd: &Path, timeout: Duration) -> AnyhowResult<Self> {
        ensure!(
            program.is_absolute()
                && cwd.is_absolute()
                && cwd.canonicalize()? == cwd
                && cwd.is_dir(),
            "Command requires an absolute tool and an owned working directory"
        );
        ensure!(!timeout.is_zero(), "Missing command deadline");
        let mut command = Command::new(program);
        command.current_dir(cwd).env_clear();
        let mut spec = Self {
            command,
            timeout,
            poll: POLL,
            term_grace: Duration::from_secs(10),
            kill_grace: Duration::from_secs(5),
            limit: Output::Logs(LOG_BYTES),
            service: None,
        };
        spec.inherit(&["PATH", "LANG", "LC_ALL", "TZ", "TMPDIR", "TEMP", "TMP"]);
        Ok(spec)
    }

    /// Preserve empty values and leave missing keys absent.
    pub(crate) fn inherit(&mut self, keys: &[&str]) {
        for &key in keys {
            if let Some(value) = env::var_os(key) {
                self.command.env(key, value);
            }
        }
    }

    /// Provide the selected argv and explicit bindings without inheriting the parent environment.
    pub(crate) fn command(&mut self) -> &mut Command {
        &mut self.command
    }

    /// Respect the owner’s explicit shutdown budget, up to the original 65 s native installation drain.
    pub(crate) fn service_grace(&mut self, grace: Duration) -> AnyhowResult<()> {
        ensure!(
            !grace.is_zero() && grace <= Duration::from_secs(65),
            "Invalid service shutdown grace"
        );
        self.term_grace = grace;
        Ok(())
    }

    /// Keep the original short libtest polling interval.
    pub(crate) fn libtest(executable: &Path, cwd: &Path) -> AnyhowResult<Self> {
        let mut spec = Self::new(executable, cwd, Duration::from_secs(120))?;
        spec.poll = Duration::from_millis(10);
        spec.inherit(&[
            "CARGO_TARGET_DIR",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "RUSTUP_TOOLCHAIN",
            "NG_UI_ARTIFACT_TREE",
            "NG_UI_ARTIFACT_STORE",
            "NG__GENERAL__ENGINEERING__VALIDATOR_PATH",
            "NG_GATEWAY_MODBUS_REFERENCE_PEER",
            "NG_TEST_NATIVE_ARTIFACT_DIR",
            "NG_GATEWAY_BUILD_CONTEXT",
        ]);
        Ok(spec)
    }

    /// Never return a successful leader as the result until all descendants and pipes retire.
    pub(crate) fn run(
        self,
        context: &RunContext,
        output: &Path,
        input: &[u8],
    ) -> AnyhowResult<ProcessOutcome> {
        self.observe(context, output, input, free_bytes)
    }

    /// Run a client only while its owned service is live. The sole monitor
    /// drains both pipes independently and always joins before returning.
    pub(crate) fn with_service<T>(
        mut self,
        context: &RunContext,
        output: &Path,
        input: &[u8],
        expected: ServiceExit<'_>,
        client: impl FnOnce(&RunContext, u32) -> AnyhowResult<T>,
    ) -> AnyhowResult<(T, ProcessOutcome)> {
        context.check_active()?;
        let retirement = if let ServiceExit::RetirementFile(file, grace)
        | ServiceExit::Abort(file, grace) = expected
        {
            let parent = file.parent().context("Missing retirement directory")?;
            ensure!(
                !grace.is_zero()
                    && file.is_absolute()
                    && parent.canonicalize()? == parent
                    && output.parent() == Some(parent)
                    && !file.try_exists()?
                    && !file.is_symlink(),
                "Invalid service retirement path"
            );
            Some((file.to_owned(), grace))
        } else {
            None
        };
        let (started, pid) = sync_channel(1);
        let (lease, owner) = sync_channel(1);
        let exited = Arc::new(AtomicBool::new(false));
        let mut scoped = RunContext {
            parent: context.parent,
            signal: Arc::clone(&context.signal),
            handlers: Vec::new(),
            services: context.services.clone(),
            deadline: context.deadline,
        };
        scoped.services.push(Arc::clone(&exited));
        self.service = Some(Service {
            started,
            client: owner,
            policy: match expected {
                ServiceExit::InterruptedSubmission => ExitPolicy::InterruptedSubmission,
                ServiceExit::Success => ExitPolicy::Service,
                ServiceExit::ReissuedTerm => ExitPolicy::Reference,
                ServiceExit::RetirementFile(..) | ServiceExit::Abort(..) => ExitPolicy::Command,
            },
            retirement,
            requires_confirmation: matches!(
                expected,
                ServiceExit::Abort(..) | ServiceExit::InterruptedSubmission
            ),
        });
        self.poll = self.poll.min(Duration::from_millis(25));
        thread::scope(move |scope| {
            let monitor = ThreadBuilder::new()
                .name("service-retirement".into())
                .stack_size(2 * 1024 * 1024)
                .spawn_scoped(scope, move || {
                    let result = self.run(context, output, input);
                    exited.store(true, Ordering::Release);
                    result
                })?;
            let result = pid
                .recv()
                .context("Service failed to start")
                .and_then(|pid| {
                    scoped.check_active()?;
                    client(&scoped, pid)
                });
            if result.is_ok()
                && matches!(
                    expected,
                    ServiceExit::Abort(..) | ServiceExit::InterruptedSubmission
                )
                && scoped.check_active().is_ok()
            {
                // A disconnected monitor has already retained the actual service failure.
                let _ = lease.send(());
            }
            drop(lease);
            let stopped = monitor
                .join()
                .map_err(|_| anyhow::anyhow!("Failed to join service monitor"))?
                .and_then(|report| {
                    match expected {
                        ServiceExit::RetirementFile(..) | ServiceExit::Success => {
                            report.require_success()?
                        }
                        ServiceExit::InterruptedSubmission => {
                            ensure!(
                                report.state == TerminalState::Failed
                                    && report.facts.termination_signal == Some(libc::SIGKILL)
                                    && report.facts.exit_code == Some(-libc::SIGKILL)
                                    && !report.facts.term_sent
                                    && report.facts.kill_sent,
                                "Installation crash did not reach the registered interruption"
                            );
                        }
                        ServiceExit::Abort(..) => {
                            ensure!(
                                report.state == TerminalState::Failed
                                    && report.facts.termination_signal == Some(libc::SIGABRT)
                                    && report.facts.exit_code == Some(-libc::SIGABRT)
                                    && !report.facts.term_sent,
                                "Expected a real isolated abort, got {} exit {:?} signal {:?}",
                                report.state,
                                report.facts.exit_code,
                                report.facts.termination_signal
                            );
                        }
                        ServiceExit::ReissuedTerm
                            if report.state == TerminalState::Failed
                                && report.facts.termination_signal == Some(SIGTERM)
                                && report.facts.exit_code == Some(-SIGTERM) => {}
                        ServiceExit::ReissuedTerm => {
                            report.require_success()?;
                            anyhow::bail!("The reference peer did not re-raise TERM");
                        }
                    }
                    ensure!(
                        report.facts.term_sent
                            != matches!(
                                expected,
                                ServiceExit::RetirementFile(..)
                                    | ServiceExit::Abort(..)
                                    | ServiceExit::InterruptedSubmission
                            )
                            && report.facts.kill_sent
                                == matches!(expected, ServiceExit::InterruptedSubmission),
                        "Service did not shut down cleanly"
                    );
                    Ok(report)
                });
            match (result, stopped) {
                (Ok(value), Ok(report)) => Ok((value, report)),
                (Err(primary), Err(retirement)) => {
                    if retirement.downcast_ref::<Interrupted>().is_some() {
                        Err(retirement.context(format!("Service client failed: {primary:#}")))
                    } else {
                        Err(primary.context(format!("Service retirement failed: {retirement:#}")))
                    }
                }
                (Err(err), _) | (_, Err(err)) => Err(err),
            }
        })
    }

    /// Storage reads are injectable for the zero-space and probe-error regressions.
    fn observe(
        mut self,
        context: &RunContext,
        output: &Path,
        input: &[u8],
        mut probe: impl FnMut(&Path) -> Option<u64>,
    ) -> AnyhowResult<ProcessOutcome> {
        let cwd = self
            .command
            .get_current_dir()
            .context("Missing command directory")?
            .to_owned();
        let argv = iter::once(self.command.get_program())
            .chain(self.command.get_args())
            .map(|word: &OsStr| {
                word.to_str()
                    .map(str::to_owned)
                    .context("Unrepresentable command argument")
            })
            .collect::<AnyhowResult<Vec<_>>>()?;
        let volume = output.parent().context("Missing output root")?;
        let start = now_ns()?;
        let at_utc = Utc::now().to_rfc3339();
        let timer = Instant::now();
        let initial = probe(volume);
        let mut minimum = initial;
        let mut sampled = timer;
        let mut streams = Streams::attach(&mut self.command, output, input, self.limit)?;
        let group = if let Some(stop) = context.interruption() {
            Err(Ok(stop))
        } else {
            Group::spawn(self.command).map_err(Err)
        };
        let mut interrupted_submission = false;
        let (result, retirement) = match group {
            Ok(group) => {
                let result = (|| -> AnyhowResult<Stop> {
                    if let Some(owner) = &self.service {
                        owner
                            .started
                            .send(group.pid())
                            .context("Service starter exited")?;
                    }
                    let mut retire_by = None;
                    loop {
                        if let Some(stop) = context.interruption() {
                            return Ok(stop);
                        }
                        let finished = group.exited()?;
                        let now = Instant::now();
                        if finished
                            || now
                                .checked_duration_since(sampled)
                                .context("Reversed sample clock")?
                                >= SAMPLE_PERIOD
                        {
                            if let Some(free) = probe(volume) {
                                minimum = Some(minimum.map_or(free, |last| last.min(free)));
                            }
                            sampled = now;
                        }
                        if finished {
                            ensure!(
                                self.service.is_none() || retire_by.is_some(),
                                "Service exited before its consumer"
                            );
                            return Ok(Stop::Completed);
                        }
                        let elapsed = now
                            .checked_duration_since(timer)
                            .context("Reversed command clock")?;
                        if elapsed >= self.timeout
                            || retire_by.is_some_and(|deadline| now >= deadline)
                        {
                            return Ok(Stop::Timeout);
                        }
                        if let Some((owner, confirmed)) = self
                            .service
                            .as_ref()
                            .filter(|_| retire_by.is_none())
                            .and_then(|owner| match owner.client.try_recv() {
                                Ok(()) => Some((owner, true)),
                                Err(TryRecvError::Disconnected) => Some((owner, false)),
                                Err(TryRecvError::Empty) => None,
                            })
                        {
                            if owner.requires_confirmation && !confirmed {
                                return Ok(Stop::RetireService);
                            }
                            if owner.policy == ExitPolicy::InterruptedSubmission {
                                group.interrupt_submission()?;
                                interrupted_submission = true;
                                retire_by = Some(
                                    now.checked_add(Duration::from_secs(10))
                                        .context("Invalid interruption timer")?,
                                );
                            } else if let Some((path, grace)) = &owner.retirement {
                                File::create_new(path).context("Signal service retirement")?;
                                retire_by =
                                    Some(now.checked_add(*grace).context("Invalid service grace")?);
                            } else {
                                return Ok(Stop::RetireService);
                            }
                        }
                        if !streams.pump()? {
                            streams.ready(self.poll.min(self.timeout - elapsed))?;
                        }
                    }
                })();
                let completed = matches!(result, Ok(Stop::Completed));
                let retired =
                    group.retire(&mut streams, completed, self.term_grace, self.kill_grace);
                (result, retired)
            }
            Err(reason) => (reason, Retirement::default()),
        };
        let mut cleanup = retirement.cleanup;
        let [log, stderr] = streams.finish().map(|s| {
            s.unwrap_or_else(|e| {
                cleanup.push(format!("{e:#}"));
                None
            })
        });
        let mut external_signal = None;
        let mut environment_stop = None;
        let mut runner_error = None;
        match result {
            Ok(Stop::Completed | Stop::RetireService) => {}
            Ok(Stop::Signal(number)) => external_signal = Some(number),
            Ok(Stop::Timeout) => environment_stop = Some(EnvironmentStop::Deadline),
            Ok(Stop::CallerExited) => runner_error = Some("Command coordinator exited".to_owned()),
            Ok(Stop::ServiceExited) => runner_error = Some("Required service exited".to_owned()),
            Err(error) => runner_error = Some(format!("{error:#}")),
        }
        if let Some(Stop::Signal(signal)) = context.interruption() {
            external_signal.get_or_insert(signal);
        }
        let termination_signal = retirement.status.and_then(|s| s.signal());
        let exit_code = retirement
            .status
            .and_then(|s| s.code())
            .or_else(|| termination_signal.map(|n| -n));
        let end = now_ns()?;
        let elapsed = end
            .checked_sub(start)
            .context("Reversed command interval")?;
        let cleanup_error = (!cleanup.is_empty()).then(|| cleanup.join("; "));
        let facts = ProcessFacts {
            exit_code,
            termination_signal,
            external_signal,
            environment_stop,
            runner_error,
            cleanup_error,
            unretired_group_members_after_leader_exit: retirement.leaked,
            term_sent: retirement.term,
            kill_sent: retirement.kill || interrupted_submission,
        };
        let policy = self
            .service
            .as_ref()
            .map_or(ExitPolicy::Command, |service| service.policy);
        let state = facts.verdict(policy)?;
        Ok(ProcessOutcome {
            state,
            facts,
            argv,
            cwd,
            at_utc,
            monotonic_ns: Interval { start, end },
            elapsed_seconds: elapsed as f64 / 1e9,
            free_bytes_at_start: initial,
            minimum_free_bytes: minimum,
            log,
            stderr,
        })
    }
}

impl ProcessOutcome {
    /// Reconcile the launched verification worker and its two measured streams.
    /// Producer paths are checked as identities and never opened during remote replay.
    pub(super) fn successful_command(
        &self,
        invocation: &[&str],
        arguments: &[String],
    ) -> AnyhowResult<Duration> {
        let [tool, argv @ ..] = self.argv.as_slice() else {
            anyhow::bail!("Missing worker executable")
        };
        let program = Path::new(tool);
        ensure!(
            program.is_absolute()
                && program
                    .file_name()
                    .is_some_and(|n| n == env!("CARGO_PKG_NAME"))
                && argv.iter().map(String::as_str).eq(invocation
                    .iter()
                    .copied()
                    .chain(arguments.iter().map(String::as_str))),
            "Wrong verifier worker invocation"
        );
        self.confirmed_exit(Path::new("command"), ExitPolicy::Command)
    }

    /// An exact system case owns the command log named after its registration.
    pub(super) fn successful_case(&self, program: &str, id: &str, name: &str) -> AnyhowResult<()> {
        ensure!(
            Path::new(program).is_absolute()
                && self.argv == [program, name, "--exact", "--test-threads=1"]
                && self.log.as_ref().is_some_and(|s| s.bytes > 0),
            "No bound test program or output for {id}"
        );
        self.confirmed_exit(Path::new(&format!("case-{id}")), ExitPolicy::Command)?;
        Ok(())
    }

    /// Check the log identity and exact shutdown policy selected by the caller.
    /// A reissued TERM or a confirmed submission interruption keeps its raw failed state.
    pub(crate) fn confirmed_exit(&self, stem: &Path, policy: ExitPolicy) -> AnyhowResult<Duration> {
        let expected = match policy {
            ExitPolicy::Command | ExitPolicy::Service => TerminalState::Passed,
            ExitPolicy::Reference | ExitPolicy::InterruptedSubmission => TerminalState::Failed,
        };
        ensure!(
            self.state == expected && self.facts.verdict(policy)? == expected,
            "Missing, interrupted or invalid job process"
        );
        self.measured_streams(stem)
    }

    /// A negative fixture must reach its precise refusal without an abnormal stop.
    pub(crate) fn confirmed_refusal(&self, stem: &Path, code: u8) -> AnyhowResult<Duration> {
        ensure!(
            self.facts.exit_code == Some(i32::from(code))
                && self.state == TerminalState::Failed
                && self.facts.verdict(ExitPolicy::Command)? == self.state,
            "Wrong command refusal or abnormal termination"
        );
        self.measured_streams(stem)
    }

    fn measured_streams(&self, stem: &Path) -> AnyhowResult<Duration> {
        ensure!(
            self.cwd.is_absolute() && DateTime::parse_from_rfc3339(&self.at_utc).is_ok(),
            "Wrong working directory or launch time"
        );
        let stdout = self.log.as_ref().context("Missing worker stdout")?;
        let stderr = self.stderr.as_ref().context("Missing worker stderr")?;
        ensure!(
            stdout.path.parent() == stderr.path.parent(),
            "Logs belong to different command directories"
        );
        for (role, stream) in [("stdout", stdout), ("stderr", stderr)] {
            ensure!(
                stream.path.is_absolute()
                    && stream
                        .path
                        .file_name()
                        .is_some_and(|n| n == stem.with_extension(role).as_os_str())
                    && stream.bytes <= LOG_BYTES
                    && build_artifacts::is_sha256(&stream.sha256),
                "Missing or substituted worker {role}"
            );
        }
        self.monotonic_ns.duration(self.elapsed_seconds)
    }

    /// Check both streams against their original files while the producing scope is alive.
    pub(crate) fn original_logs(&self, stem: &Path) -> AnyhowResult<(&Log, &Log)> {
        let stdout = self.log.as_ref().context("Missing original stdout")?;
        let stderr = self.stderr.as_ref().context("Missing original stderr")?;
        for (stream, extension) in [(stdout, "stdout"), (stderr, "stderr")] {
            stream.verify(&stem.with_extension(extension))?;
        }
        Ok((stdout, stderr))
    }

    /// Return the bounded diagnostic tail of a non-secret tool invocation.
    pub(crate) fn require_success(&self) -> AnyhowResult<()> {
        if self.state == TerminalState::Passed {
            return Ok(());
        }
        // Cargo emits compiler progress on stderr and failed assertions on stdout.
        // Keep both tails within the existing diagnostic budget, even if one read fails.
        const DIAGNOSTIC_BYTES: u64 = 4096;
        let streams = [
            ("stderr", &self.stderr, &self.log),
            ("stdout", &self.log, &self.stderr),
        ];
        let mut diagnostic = String::new();
        for (name, stream, other) in streams {
            let Some(stream) = stream.as_ref().filter(|s| s.bytes > 0) else {
                continue;
            };
            let reserve = other
                .as_ref()
                .map_or(0, |s| s.bytes.min(DIAGNOSTIC_BYTES / 2));
            let tail = || -> AnyhowResult<String> {
                let budget = DIAGNOSTIC_BYTES - reserve;
                let mut file = File::open(&stream.path)?;
                file.seek(SeekFrom::Start(stream.bytes.saturating_sub(budget)))?;
                let mut bytes = Vec::new();
                file.take(budget).read_to_end(&mut bytes)?;
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            };
            let text = tail().unwrap_or_else(|err| format!("Diagnostic unavailable: {err:#}"));
            diagnostic.push_str(&format!("\n{name}: {text}"));
        }
        let error = anyhow::anyhow!(
            "{} {} exit {:?}, stop {:?}, runner {:?}, cleanup {:?}, live group {:?}: {}",
            self.argv[0],
            self.state,
            self.facts.exit_code,
            self.facts.environment_stop,
            self.facts.runner_error,
            self.facts.cleanup_error,
            self.facts.unretired_group_members_after_leader_exit,
            diagnostic
        );
        Err(self.failure_context(error))
    }

    /// Keep the primary observation even when the caller supplies a redacted diagnostic.
    pub(super) fn failure_context(&self, error: AnyhowError) -> AnyhowError {
        if let Some(signal) = self.facts.external_signal {
            error.context(Interrupted(signal))
        } else if let Some(stop) = &self.facts.environment_stop {
            error.context(stop.clone())
        } else {
            error
        }
    }
}
