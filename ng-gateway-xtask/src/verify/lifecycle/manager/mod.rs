//! Build an isolated Linux service lab and authenticate each actual systemd user manager result.
use super::super::{
    abi::digest,
    checkout,
    docker::Engine,
    evidence::{read_json, valid_hash},
    execution::{build_jobs, CommandSpec, ProcessOutcome, RunContext},
    machine,
    peer::Peer,
    system::inputs::ContextInputs,
    terminal::{self, ExitPolicy},
};
use crate::{
    package::native::{ImageKind, Target},
    sdk::contract::Contract,
    verify::receipts,
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

const HOST: &str = "ng-gateway-bin";
const XML: &str = "xmllint";
const UNIT: &str = "ng-gateway.service";
const PROBE: &str = "ng-gateway-verification-peer";
const SERVICE_FILE: &str = "deploy/linux/systemd/ng-gateway.service";

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Ord, PartialOrd)]
#[serde(rename_all = "kebab-case")]
pub(in crate::verify) enum Scenario {
    Lifecycle,
    Watchdog,
    StartupDeadline,
    ShutdownDeadline,
}
impl Scenario {
    pub(in crate::verify) const ALL: [Self; 4] = [
        Self::Lifecycle,
        Self::Watchdog,
        Self::StartupDeadline,
        Self::ShutdownDeadline,
    ];
    pub(in crate::verify) fn name(self) -> &'static str {
        match self {
            Self::Lifecycle => "lifecycle",
            Self::Watchdog => "watchdog",
            Self::StartupDeadline => "startup-deadline",
            Self::ShutdownDeadline => "shutdown-deadline",
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::verify) enum Manager<'a> {
    Local(Target),
    Guest(&'a str),
}

impl<'a> Manager<'a> {
    /// Terminal framing is portable. The selected command must also match the
    /// host that actually executes and reviews the workload.
    pub(in crate::verify) fn argument(args: &'a [String]) -> AnyhowResult<Option<&'a str>> {
        match args {
            [] => Ok(None),
            [flag, name] if flag == "--systemd-machine" && machine(name).is_ok() => Ok(Some(name)),
            _ => anyhow::bail!("Unexpected lifecycle job arguments"),
        }
    }

    pub(in crate::verify) fn for_job(args: &'a [String]) -> AnyhowResult<Self> {
        Self::select(Target::host()?, Self::argument(args)?)
    }

    pub(in crate::verify) fn select(
        platform: Target,
        selected: Option<&'a str>,
    ) -> AnyhowResult<Self> {
        match (platform.linux(), selected) {
            (true, None) => Ok(Self::Local(platform)),
            (false, Some(name)) => {
                machine(name).map_err(AnyhowError::msg)?;
                Ok(Self::Guest(name))
            }
            (false, None) => {
                anyhow::bail!("Linux user manager required locally or via a named guest")
            }
            (true, Some(_)) => anyhow::bail!("A named OrbStack guest requires macOS"),
        }
    }

    fn spec(self, work: &Path, tool: &str, seconds: u64) -> AnyhowResult<CommandSpec> {
        let timeout = Duration::from_secs(seconds);
        match self {
            Self::Local(_) => {
                let mut cmd = CommandSpec::tool(tool, work, timeout)?;
                cmd.inherit(&["XDG_RUNTIME_DIR", "HOME"]);
                Ok(cmd)
            }
            Self::Guest(name) => {
                let mut cmd = CommandSpec::tool("orbctl", work, timeout)?;
                cmd.inherit(&["HOME", "USER"]);
                cmd.command().args(["run", "-m", name, tool]);
                Ok(cmd)
            }
        }
    }
    fn read(
        self,
        dir: &Path,
        label: &str,
        tool: &str,
        args: &[&str],
        run: &RunContext,
    ) -> AnyhowResult<String> {
        let mut spec = self.spec(dir, tool, 30)?;
        spec.command().args(args);
        let process = spec.run(run, &dir.join(label), &[])?;
        process.require_success()?;
        Ok(
            terminal::log(&process.log.context("No Linux manager response")?.path)?
                .trim()
                .to_owned(),
        )
    }
    fn resolve(self, dir: &Path, run: &RunContext) -> AnyhowResult<(Target, u32, String)> {
        let target = match self.read(dir, "platform", "uname", &["-sm"], run)?.as_str() {
            "Linux aarch64" => Target::LinuxArm,
            "Linux x86_64" => Target::LinuxIntel,
            _ => anyhow::bail!("Unsupported service guest"),
        };
        let uid: u32 = self.read(dir, "user", "id", &["-u"], run)?.parse()?;
        ensure!(uid != 0, "Service verification requires a non-root user");
        let version = self.read(
            dir,
            "manager",
            "systemctl",
            &["--user", "show", "--property=Version", "--value"],
            run,
        )?;
        ensure!(
            !version.trim().is_empty(),
            "Missing active systemd user manager"
        );
        Ok((target, uid, version))
    }
}

fn archive(root: &Path, commit: &str, out: &Path, run: &RunContext) -> AnyhowResult<()> {
    ensure!(
        checkout::git(root, &["rev-parse", "--verify", "HEAD"])?.trim() == commit
            && checkout::git(
                root,
                &[
                    "status",
                    "--porcelain=v1",
                    "--untracked-files=all",
                    "--ignore-submodules=none"
                ]
            )?
            .is_empty(),
        "A service guest requires the clean selected source"
    );
    fs::create_dir_all(out)?;
    let scope = out
        .ancestors()
        .find(|p| p.ends_with("guest-source"))
        .context("Unrecognized guest archive root")?
        .parent()
        .context("Missing guest scope")?;
    let stem = scope.join(if root.ends_with("ng-gateway-ui") {
        "guest-ui"
    } else {
        "guest-host"
    });
    fs::create_dir(&stem)?;
    let path = stem.join("selected.tar");
    let mut pack = CommandSpec::tool("git", root, Duration::from_secs(120))?;
    pack.command()
        .args([
            "--no-replace-objects",
            "archive",
            "--format=tar",
            "--output",
        ])
        .arg(&path)
        .arg(commit);
    pack.run(run, &stem.join("snapshot"), &[])?
        .require_success()?;
    let mut unpack = CommandSpec::tool("tar", out, Duration::from_secs(180))?;
    unpack.command().arg("-xf").arg(&path);
    unpack
        .run(run, &stem.join("extract"), &[])?
        .require_success()?;
    fs::remove_file(path)?;
    Ok(())
}

fn prepare_guest(
    root: &Path,
    work: &Path,
    target: Target,
    inputs: &ContextInputs,
    run: &RunContext,
) -> AnyhowResult<PathBuf> {
    let platform = target.platform()?;
    let head = checkout::git(root, &["rev-parse", "--verify", "HEAD"])?;
    let link = checkout::git(root, &["rev-parse", "--verify", "HEAD:ng-gateway-ui"])?;
    let tree = work.join("guest-source");
    archive(root, head.trim(), &tree, run)?;
    archive(
        &root.join("ng-gateway-ui"),
        link.trim(),
        &tree.join("ng-gateway-ui"),
        run,
    )?;
    let engine = Engine::local(&work.join("engine"), run)?;
    let buildx = engine.buildx(run)?;
    let ui = Engine::ui_context(work, &inputs.store, &inputs.ui_tree)?;
    let sdk = Contract::read(root)?;
    let version = sdk.version.as_str();
    let output = work.join("guest-release");
    let install = format!("type=local,dest={}", output.display());
    let build = engine.execute(
        run,
        &[
            "buildx",
            "build",
            "--platform",
            platform,
            "--target",
            "systemd-verification",
            "--build-arg",
            &format!("CARGO_BUILD_JOBS={}", build_jobs()),
            "--build-arg",
            &format!("SDK_VERSION={version}"),
            "--build-context",
            &ui,
            "--output",
            &install,
            "-f",
            tree.join("deploy/docker/gateway.Dockerfile")
                .to_str()
                .context("Invalid service Dockerfile path")?,
            tree.to_str().context("Invalid guest source")?,
        ],
        7200,
    )?;
    ensure!(
        buildx == digest(&engine.buildx_program()?)?,
        "Replaced Buildx client"
    );
    receipts::terminal(
        &work.join("linux-build.json"),
        &serde_json::to_value(build)?,
    )?;
    ensure!(
        output.read_dir()?.count() == 4
            && digest(&output.join(UNIT))? == digest(&root.join(SERVICE_FILE))?,
        "Unexpected service outputs"
    );
    inputs.verify(root, run)?;
    Ok(output)
}

/// systemctl show emits unsigned decimal strings, including zero for inactive units.
fn status_number(item: &Value, field: &str) -> AnyhowResult<u64> {
    let raw = item[field]
        .as_str()
        .with_context(|| format!("Missing systemd property {field}"))?;
    ensure!(
        !raw.is_empty()
            && (raw == "0" || !raw.starts_with('0'))
            && raw.bytes().all(|b| b.is_ascii_digit()),
        "Invalid systemd property {field}"
    );
    Ok(raw.parse()?)
}

fn check_properties(item: &Value, name: &str) -> AnyhowResult<()> {
    ensure!(
        item["Type"] == "notify"
            && item["NotifyAccess"] == "main"
            && item["Description"] == name
            && item["WatchdogUSec"] == "30s"
            && item["TimeoutStartUSec"] == "1min 30s"
            && item["TimeoutStopUSec"] == "1min 30s"
            && item["KillMode"] == "mixed",
        "Wrong effective service policy"
    );
    Ok(())
}

/// Actual SQLite lifecycle records are triples. A UUID is always present even
/// when an interrupted publisher never sealed its forwarding watermark.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(try_from = "String")]
pub(super) struct RunId(Uuid);

impl TryFrom<String> for RunId {
    type Error = AnyhowError;
    fn try_from(value: String) -> AnyhowResult<Self> {
        let id = Uuid::parse_str(&value)?;
        ensure!(
            id.get_version_num() == 4 && id.to_string() == value,
            "Invalid canonical service run identity"
        );
        Ok(Self(id))
    }
}

#[derive(Deserialize)]
struct Slot(u8, RunId, Option<u64>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Drain {
    captured: u64,
    broker_acknowledged: u64,
    transport_flushed: u64,
    applied_locally: u64,
    not_applicable: u64,
    rejected: u64,
    unconfirmed: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Exit {
    Clean,
    Failed,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Retirement {
    run_id: RunId,
    outcome: Exit,
    #[serde(deserialize_with = "Option::deserialize")]
    deliveries: Option<Drain>,
}

impl Retirement {
    fn verify(&self, run: RunId) -> AnyhowResult<()> {
        ensure!(
            matches!(self.outcome, Exit::Clean) && self.run_id == run,
            "Missing clean retirement of the recovered process"
        );
        if let Some(ledger) = &self.deliveries {
            let accounted = [
                ledger.broker_acknowledged,
                ledger.transport_flushed,
                ledger.applied_locally,
                ledger.not_applicable,
            ]
            .into_iter()
            .try_fold(0u64, u64::checked_add)
            .context("Delivery count overflow")?;
            ensure!(
                ledger.captured == accounted && ledger.unconfirmed == 0 && ledger.rejected == 0,
                "Service delivery drain was incomplete"
            );
        }
        Ok(())
    }
}

impl Scenario {
    fn runs(self, record: &Value) -> AnyhowResult<(RunId, Option<RunId>)> {
        let [Slot(0, first, wakes)] = <[Slot; 1]>::deserialize(&record["original_rows"])? else {
            anyhow::bail!("Wrong original SQLite service slot")
        };
        ensure!(
            record["database_inode"].as_u64().is_some_and(|n| n > 0)
                && record["database_device"].is_u64(),
            "Missing service device or inode"
        );
        if self == Self::StartupDeadline {
            ensure!(
                [
                    "rows",
                    "exit_receipt",
                    "retirement",
                    "replacement",
                    "prior_run"
                ]
                .iter()
                .all(|k| record.get(*k).is_none()),
                "Startup timeout cannot claim a replacement or clean retirement"
            );
            return Ok((first, None));
        }
        let [Slot(0, active, None), Slot(1, previous, None)] =
            <[Slot; 2]>::deserialize(&record["rows"])?
        else {
            anyhow::bail!("Expected exactly two unsealed SQLite service slots")
        };
        ensure!(
            wakes.is_none() && first == previous && active != previous,
            "Wrong service run rotation"
        );
        let receipt = match self {
            Self::Lifecycle | Self::Watchdog => {
                ensure!(
                    record.get("retirement").is_none()
                        && RunId::deserialize(&record["prior_run"])? == first,
                    "Unbound prior run or unexpected recovery record"
                );
                &record["exit_receipt"]
            }
            Self::ShutdownDeadline => {
                ensure!(
                    record.get("exit_receipt").is_none() && record.get("prior_run").is_none(),
                    "Conflicting shutdown retirement"
                );
                &record["retirement"]
            }
            Self::StartupDeadline => anyhow::bail!("Unexpected recovery for startup deadline"),
        };
        Retirement::deserialize(receipt)?.verify(active)?;
        Ok((first, Some(active)))
    }
}

/// The user manager returns a version. The CLI may wrap that exact package
/// version in parentheses after a shorter release identifier.
fn manager_version(line: &str, manager: &str) -> bool {
    let Some(version) = line.strip_prefix("systemd ") else {
        return false;
    };
    if manager.is_empty() || manager.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((release, package)) = version.split_once(" (") else {
        return version == manager;
    };
    package.strip_suffix(')') == Some(manager)
        && !release.is_empty()
        && manager
            .strip_prefix(release)
            .is_some_and(|suffix| !suffix.starts_with(|c: char| c.is_ascii_digit()))
}

fn inspect(
    scenario: Scenario,
    record: &Value,
    files: &BTreeMap<String, String>,
    user: u32,
    manager: &str,
) -> AnyhowResult<(RunId, Option<RunId>)> {
    let key = record["invocation"]
        .as_str()
        .context("Missing service identity")?;
    let id = Uuid::parse_str(key)?;
    let name = format!("ng-lifecycle-{key}.service");
    let recovery = format!("ng-lifecycle-recovery-{key}.service");
    ensure!(
        id.get_version_num() == 4
            && id.simple().to_string() == key
            && record["case"] == scenario.name()
            && record["uid"] == user
            && user > 0
            && record["service"] == name
            && record["retired"] == json!([name, recovery])
            && record["manager"]
                .as_str()
                .is_some_and(|line| manager_version(line, manager)),
        "Service executed on a different platform, user or unit"
    );
    for (name, claim) in [
        (HOST, "host_sha256"),
        (XML, "validator_sha256"),
        (UNIT, "unit_sha256"),
        ("runner", "runner_sha256"),
    ] {
        ensure!(
            valid_hash(&record[claim]) && files.get(name).is_some_and(|sha| record[claim] == *sha),
            "Unbound systemd result for {}",
            scenario.name()
        );
    }
    let generations = scenario.runs(record)?;
    let current = |item: &Value| -> AnyhowResult<u32> {
        let pid = u32::try_from(status_number(item, "MainPID")?)?;
        ensure!(pid > 1, "No actual service owner");
        Ok(pid)
    };
    let props = &record["properties"];
    ensure!(
        props["Type"] == "notify"
            && props["NotifyAccess"] == "main"
            && props["Restart"] == "on-failure"
            && props["WatchdogSec"] == "30s"
            && props["TimeoutStartSec"] == "90s"
            && props["TimeoutStopSec"] == "90s"
            && props["KillMode"] == "mixed"
            && props["RestartSec"] == "2",
        "Unexpected original unit"
    );
    match scenario {
        Scenario::Lifecycle | Scenario::Watchdog => {
            let first = &record["first"];
            let pulse = &record["subsequent_pulse"];
            let restarted = &record["restarted"];
            let tick = |state: &Value| status_number(state, "WatchdogTimestampMonotonic");
            ensure!(
                restarted["NRestarts"] == "1" && tick(pulse)? > tick(first)?,
                "Missing watchdog pulse or clean restart"
            );
            for item in [first, pulse, restarted] {
                check_properties(item, &name)?;
                ensure!(
                    item["ActiveState"] == "active"
                        && item["SubState"] == "running"
                        && item["Restart"] == "on-failure",
                    "Incorrect installed service"
                );
            }
            ensure!(
                current(first)? == current(pulse)?
                    && current(first)? != current(restarted)?
                    && first["NRestarts"] == "0"
                    && pulse["NRestarts"] == "0"
                    && ["VmRSS", "VmSize", "VmStk", "VmHWM"]
                        .iter()
                        .all(|&kind| record["process"]["memory"][kind]
                            .as_str()
                            .and_then(|s| s.strip_suffix(" kB"))
                            .is_some_and(|v| v.parse::<u64>().is_ok_and(|n| n > 0)))
                    && record["process"]["threads"]
                        .as_object()
                        .is_some_and(|r| !r.is_empty()
                            && r.iter().all(|(name, n)| !name.trim().is_empty()
                                && n.as_u64().is_some_and(|v| v > 0))),
                "Reused or unobserved service process"
            );
            if scenario == Scenario::Watchdog {
                check_properties(&record["watchdog_failure"], &name)?;
                ensure!(
                    record["interruption"] == "SIGSTOP"
                        && record["watchdog_failure"]["Result"] == "watchdog",
                    "Missing watchdog expiry"
                );
            } else {
                ensure!(
                    record["interruption"] == "SIGKILL"
                        && record.get("watchdog_failure") == Some(&Value::Null),
                    "Unexpected service interruption"
                );
            }
        }
        Scenario::StartupDeadline | Scenario::ShutdownDeadline => {
            check_properties(&record["owner"], &name)?;
            check_properties(&record["deadline"], &name)?;
            let pid = current(&record["owner"])?;
            ensure!(
                record["deadline"]["ActiveState"] == "failed"
                    && record["deadline"]["Restart"] == "no"
                    && record["deadline"]["Result"] == "timeout"
                    && record["seconds"]
                        .as_f64()
                        .is_some_and(|n| (89.0..=105.0).contains(&n)),
                "Different termination policy"
            );
            if scenario == Scenario::StartupDeadline {
                ensure!(
                    record["owner"]["ActiveState"] == "activating"
                        && record["unforwarded_notifications"]
                            .as_array()
                            .is_some_and(|events| events.iter().any(|event| event
                                .as_str()
                                .is_some_and(|s| s.lines().any(|l| l == "READY=1")))),
                    "No isolated READY notification"
                );
            } else {
                let ignored = u64::from_str_radix(
                    record["ignored_signals"]
                        .as_str()
                        .context("No signal mask")?,
                    16,
                )?;
                check_properties(&record["replacement"], &recovery)?;
                ensure!(
                    record["owner"]["ActiveState"] == "active"
                        && status_number(&record["deadline"], "ExecMainStatus")?
                            == u64::try_from(libc::SIGKILL)?
                        && current(&record["replacement"])? != pid
                        && ignored & (1 << (libc::SIGPIPE - 1)) != 0,
                    "No interrupted shutdown"
                );
            }
        }
    }
    Ok(generations)
}

/// The workstation's binaries are the service inputs only for a local Linux run.
/// A Linux guest uses the independently assembled guest programs instead.
#[derive(Clone, Copy)]
pub(in crate::verify) struct Installation<'a> {
    pub(in crate::verify) owner: Manager<'a>,
    pub(in crate::verify) host: &'a str,
    pub(in crate::verify) validator: &'a str,
    pub(in crate::verify) runner: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceCase {
    observed: Value,
    manager: String,
    command: ProcessOutcome,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    execution: String,
    target: String,
    uid: u32,
    manager: String,
    files: BTreeMap<String, String>,
    host_sha256: String,
    validator_sha256: String,
    unit_sha256: String,
    cases: BTreeMap<Scenario, ServiceCase>,
}

impl Report {
    fn selection(&self, root: &Path, installation: Installation<'_>) -> AnyhowResult<()> {
        let files = &self.files;
        let target = Target::LINUX
            .into_iter()
            .find(|t| self.target == t.triple())
            .context("Unsupported systemd target")?;
        ensure!(
            files.len() == 4
                && files.get(HOST) == Some(&self.host_sha256)
                && files.get(XML) == Some(&self.validator_sha256)
                && files.get(UNIT) == Some(&self.unit_sha256)
                && self.unit_sha256 == digest(&root.join(SERVICE_FILE))?
                && self.cases.len() == Scenario::ALL.len(),
            "Different systemd manifest, unit or scenario set"
        );
        ensure!(
            self.execution == installation.owner.mode(),
            "Different service execution mode"
        );
        if let Manager::Local(platform) = installation.owner {
            ensure!(
                platform == target
                    && installation.host == self.host_sha256
                    && installation.validator == self.validator_sha256
                    && files
                        .get("runner")
                        .is_some_and(|s| s == installation.runner),
                "Local service inputs differ from the selected system programs"
            );
        }
        Ok(())
    }
}

impl Manager<'_> {
    fn mode(self) -> &'static str {
        match self {
            Self::Local(_) => "local",
            Self::Guest(_) => "linux-guest",
        }
    }
    fn invocation(self, argv: &[String]) -> AnyhowResult<()> {
        let executable = |path: &str, expected: &str| {
            let path = Path::new(path);
            path.is_absolute() && path.file_name().is_some_and(|name| name == expected)
        };
        let (runner, action) = match (self, argv) {
            (Self::Local(_), [runner, action]) => (runner, action),
            (Self::Guest(selected), [tool, launch, selector, guest, runner, action])
                if executable(tool, "orbctl")
                    && launch == "run"
                    && selector == "-m"
                    && guest == selected =>
            {
                (runner, action)
            }
            _ => anyhow::bail!(
                "Wrong service command or selected machine for {}",
                self.mode()
            ),
        };
        ensure!(
            executable(runner, PROBE) && action == "systemd",
            "Wrong systemd runner"
        );
        Ok(())
    }
}

pub(in crate::verify) fn verify(
    root: &Path,
    group: &Value,
    installation: Installation<'_>,
) -> AnyhowResult<()> {
    let report = Report::deserialize(group).context("Invalid systemd service report")?;
    report.selection(root, installation)?;
    let mut seen = BTreeSet::new();
    let mut runs = BTreeSet::new();
    let mut invocation = None;
    for scenario in Scenario::ALL {
        let item = report
            .cases
            .get(&scenario)
            .context("Missing systemd case")?;
        let details = &item.observed;
        let command = &item.command;
        command.confirmed_exit(Path::new(scenario.name()), ExitPolicy::Command)?;
        installation.owner.invocation(&command.argv)?;
        ensure!(
            invocation
                .replace(command.argv.as_slice())
                .is_none_or(|original| original == command.argv.as_slice()),
            "Changed service machine or runner during {}",
            scenario.name()
        );
        let mut bytes = serde_json::to_vec(details)?;
        bytes.push(b'\n');
        let log = command.log.as_ref().context("Missing service output")?;
        ensure!(
            item.sha256 == hex::encode(Sha256::digest(&bytes))
                && log.bytes == bytes.len() as u64
                && item.sha256 == log.sha256,
            "Systemd readback differs from the original {} process bytes",
            scenario.name()
        );
        ensure!(
            details["manager"] == item.manager
                && seen.insert(
                    details["invocation"]
                        .as_str()
                        .context("No observed manager invocation")?
                ),
            "Repeated or unrelated systemd terminal for {}",
            scenario.name()
        );
        let (original, resumed) = inspect(
            scenario,
            details,
            &report.files,
            report.uid,
            &report.manager,
        )?;
        ensure!(
            runs.insert(original) && resumed.is_none_or(|run| runs.insert(run)),
            "Reused service generation"
        );
    }
    Ok(())
}

pub(super) fn exercise(
    root: &Path,
    work: &Path,
    host: &Path,
    inputs: &ContextInputs,
    peer: &Peer,
    run: &RunContext,
    owner: Manager<'_>,
) -> AnyhowResult<Value> {
    fs::create_dir(work)?;
    let (target, user, version) = owner.resolve(work, run)?;
    let dir = match owner {
        Manager::Local(_) => {
            let dir = work.join("service-inputs");
            fs::create_dir(&dir)?;
            for (src, name) in [
                (host, HOST),
                (&inputs.validator, XML),
                (&root.join(SERVICE_FILE), UNIT),
                (peer.verified()?, PROBE),
            ] {
                let dest = dir.join(name);
                fs::copy(src, &dest)?;
                ensure!(
                    digest(src)? == digest(&dest)?,
                    "Changed local service inputs"
                );
            }
            dir
        }
        Manager::Guest(_) => prepare_guest(root, work, target, inputs, run)?,
    };
    measure(owner, target, user, &version, &dir, work, run)
}

fn measure(
    owner: Manager<'_>,
    target: Target,
    user: u32,
    version: &str,
    dir: &Path,
    work: &Path,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let binaries = [HOST, XML, PROBE, UNIT];
    let identities = || -> AnyhowResult<BTreeMap<String, String>> {
        let mut files = BTreeMap::new();
        for member in binaries {
            let path = dir.join(member);
            ensure!(
                path.is_file() && path.canonicalize()? == path,
                "Unowned service image"
            );
            if member != UNIT {
                target.verify(&mut File::open(&path)?, ImageKind::Program)?;
            }
            files.insert(
                if member == PROBE { "runner" } else { member }.to_owned(),
                digest(&path)?,
            );
        }
        Ok(files)
    };
    let files = identities()?;
    let mut cases = BTreeMap::new();
    for scenario in Scenario::ALL {
        let id = Uuid::new_v4().simple().to_string();
        let selected = dir.join(PROBE);
        let mut spec = match owner {
            Manager::Local(_) => CommandSpec::new(&selected, dir, Duration::from_secs(420))?,
            Manager::Guest(_) => {
                owner.spec(dir, selected.to_str().context("Invalid runner path")?, 420)?
            }
        };
        spec.command().arg("systemd");
        let request = json!({"id":id,"case":scenario,"uid":user,"files":files});
        let outcome = spec.run(
            run,
            &work.join(scenario.name()),
            &serde_json::to_vec(&request)?,
        )?;
        outcome.require_success()?;
        let stem = work.join(scenario.name());
        outcome.confirmed_exit(Path::new(scenario.name()), ExitPolicy::Command)?;
        owner.invocation(&outcome.argv)?;
        let (log, _) = outcome.original_logs(&stem)?;
        let record: Value = read_json(&log.path)?;
        ensure!(
            record["invocation"] == id
                && digest(&log.path)? == log.sha256
                && identities()? == files,
            "Replaced service case"
        );
        inspect(scenario, &record, &files, user, version)?;
        cases.insert(scenario.name(),json!({"observed":record,"manager":record["manager"],"command":outcome,"sha256":log.sha256}));
    }
    Ok(
        json!({"execution":owner.mode(),"cases":cases,"target":target.triple(),"uid":user,"manager":version,
        "host_sha256":files[HOST],"unit_sha256":files[UNIT],"validator_sha256":files[XML],"files":files}),
    )
}

#[cfg(test)]
#[path = "../../../../tests/unit/service_delivery.rs"]
mod tests;
