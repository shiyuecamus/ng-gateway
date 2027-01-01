//! Build an isolated Linux service lab and authenticate each actual systemd user manager result.
use self::observation::Observation;
use super::super::{
    abi::digest,
    checkout,
    docker::Engine,
    evidence::read_json,
    execution::{build_jobs, CommandSpec, ProcessOutcome, RunContext},
    machine,
    peer::Peer,
    schema_probe::LINUX_PAIR,
    system::inputs::ContextInputs,
    terminal::{self, ExitPolicy},
};
use crate::{
    package::native::{ImageKind, Target},
    sdk::contract::Contract,
    verify::receipts,
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

mod observation;

const HOST: &str = "ng-gateway-bin";
const UNIT: &str = "ng-gateway.service";
const PROBE: &str = "ng-gateway-verification-peer";
const SERVICE_INPUTS: [&str; 3] = [HOST, PROBE, UNIT];
const SERVICE_FILE: &str = "deploy/linux/systemd/ng-gateway.service";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Ord, PartialOrd)]
#[serde(variant_identifier, rename_all = "kebab-case")]
pub(in crate::verify) enum Scenario {
    Lifecycle,
    Watchdog,
    StartupDeadline,
    ShutdownDeadline,
}

impl Serialize for Scenario {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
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

/// Live manager facts for this suite, checked again by the independent service observations.
pub(in crate::verify) struct Resolved<'a> {
    owner: Manager<'a>,
    target: Target,
    user: u32,
    version: String,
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
    /// Refuse a missing guest, root or inactive user manager before Native compilation.
    pub(in crate::verify) fn resolve(
        self,
        dir: &Path,
        run: &RunContext,
    ) -> AnyhowResult<Resolved<'a>> {
        fs::create_dir(dir)?;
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
        Ok(Resolved {
            owner: self,
            target,
            user: uid,
            version,
        })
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

/// Require the complete exported inventory, including the selected Linux
/// program, before staging it on the selected systemd manager.
fn service_inputs(dir: &Path) -> AnyhowResult<()> {
    let mut pending = BTreeSet::from(SERVICE_INPUTS);
    for entry in dir.read_dir()? {
        let entry = entry?;
        let name = entry.file_name();
        ensure!(
            entry.file_type()?.is_file() && name.to_str().is_some_and(|name| pending.remove(name)),
            "Unexpected service input {name:?}"
        );
    }
    ensure!(pending.is_empty(), "Missing service inputs {pending:?}");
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
    service_inputs(&output)?;
    ensure!(
        digest(&output.join(UNIT))? == digest(&root.join(SERVICE_FILE))?,
        "Unexpected service outputs"
    );
    inputs.verify(root, run)?;
    Ok(output)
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

/// The workstation's binaries are the service inputs only for a local Linux run.
/// A Linux guest uses the independently assembled guest programs instead.
#[derive(Clone, Copy)]
pub(in crate::verify) struct Installation<'a> {
    pub(in crate::verify) owner: Manager<'a>,
    pub(in crate::verify) host: &'a str,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Execution {
    Local,
    LinuxGuest,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    execution: Execution,
    target: Target,
    uid: u32,
    manager: String,
    files: BTreeMap<String, String>,
    host_sha256: String,
    unit_sha256: String,
    cases: BTreeMap<Scenario, ServiceCase>,
}

impl Report {
    fn selection(&self, root: &Path, installation: Installation<'_>) -> AnyhowResult<()> {
        let files = &self.files;
        let target = self.target;
        ensure!(target.linux(), "Unsupported systemd target");
        ensure!(
            files.len() == SERVICE_INPUTS.len()
                && files.get(HOST) == Some(&self.host_sha256)
                && files
                    .get("runner")
                    .is_some_and(|runner| runner != &self.host_sha256)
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
    fn mode(self) -> Execution {
        match self {
            Self::Local(_) => Execution::Local,
            Self::Guest(_) => Execution::LinuxGuest,
        }
    }
    fn invocation(self, command: &ProcessOutcome) -> AnyhowResult<()> {
        let executable = |path: &str, expected: &str| {
            let path = Path::new(path);
            path.is_absolute() && path.file_name().is_some_and(|name| name == expected)
        };
        let (runner, action) = match (self, command.argv.as_slice()) {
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
                "Wrong service command or selected machine for {:?}",
                self.mode()
            ),
        };
        ensure!(
            executable(runner, PROBE)
                && Path::new(runner) == command.cwd.join(PROBE)
                && action == "systemd",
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
    let mut previous_end = 0;
    for scenario in Scenario::ALL {
        let item = report
            .cases
            .get(&scenario)
            .context("Missing systemd case")?;
        let details = &item.observed;
        let command = &item.command;
        let duration = command.confirmed_exit(Path::new(scenario.name()), ExitPolicy::Command)?;
        ensure!(
            command.monotonic_ns.start >= previous_end,
            "Reused or overlapping systemd processes"
        );
        previous_end = command.monotonic_ns.end;
        installation.owner.invocation(command)?;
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
        let observed = Observation::read(
            scenario,
            details,
            &report.files,
            report.uid,
            &report.manager,
        )?;
        ensure!(
            observed.manager == item.manager
                && seen.insert(observed.invocation)
                && observed.deadline.is_none_or(|elapsed| elapsed <= duration),
            "Repeated or unrelated systemd terminal for {}",
            scenario.name()
        );
        ensure!(
            runs.insert(observed.first) && observed.resumed.is_none_or(|run| runs.insert(run)),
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
    selected: Resolved<'_>,
) -> AnyhowResult<Value> {
    let Resolved {
        owner,
        target,
        user,
        version,
    } = selected;
    let dir = match owner {
        Manager::Local(_) => {
            let dir = work.join("service-inputs");
            fs::create_dir(&dir)?;
            for (src, name) in [
                (host, HOST),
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
    let identities = || -> AnyhowResult<BTreeMap<String, String>> {
        let mut files = BTreeMap::new();
        service_inputs(dir)?;
        for member in SERVICE_INPUTS {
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
        let id = Uuid::new_v4();
        let selected = dir.join(PROBE);
        let mut spec = match owner {
            Manager::Local(_) => CommandSpec::new(&selected, dir, Duration::from_secs(420))?,
            Manager::Guest(_) => {
                owner.spec(dir, selected.to_str().context("Invalid runner path")?, 420)?
            }
        };
        spec.command().arg("systemd");
        let request = json!({"id":id.simple().to_string(),"case":scenario,"uid":user,"files":files,
                "samples":[LINUX_PAIR.valid,LINUX_PAIR.invalid]});
        let outcome = spec.run(
            run,
            &work.join(scenario.name()),
            &serde_json::to_vec(&request)?,
        )?;
        outcome.require_success()?;
        let stem = work.join(scenario.name());
        outcome.confirmed_exit(Path::new(scenario.name()), ExitPolicy::Command)?;
        owner.invocation(&outcome)?;
        let (log, _) = outcome.original_logs(&stem)?;
        let record: Value = read_json(&log.path)?;
        let observed = Observation::read(scenario, &record, &files, user, version)?;
        ensure!(
            observed.invocation == id && digest(&log.path)? == log.sha256 && identities()? == files,
            "Replaced service case"
        );
        cases.insert(scenario,json!({"observed":record,"manager":observed.manager,"command":outcome,"sha256":log.sha256}));
    }
    Ok(
        json!({"execution":owner.mode(),"cases":cases,"target":target,"uid":user,"manager":version,
        "host_sha256":files[HOST],"unit_sha256":files[UNIT],"files":files}),
    )
}

#[cfg(test)]
#[path = "../../../../tests/unit/service_delivery.rs"]
mod tests;
