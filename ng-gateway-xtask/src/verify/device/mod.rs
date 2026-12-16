//! Launch independent access-point experiments in owned Linux namespaces.
use super::{
    abi::digest,
    evidence::read_json,
    execution::{CommandSpec, RunContext},
    peer::Peer,
    terminal::TerminalState,
};
use crate::workspace_root;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fmt::{Display, Formatter, Result as FmtResult},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::Builder as TempBuilder;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Suite {
    Bootstrap,
    Mode,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
enum Script {
    #[serde(rename = "init-network.sh")]
    Bootstrap,
    #[serde(rename = "ap-setup.sh")]
    Start,
    #[serde(rename = "ap-teardown.sh")]
    Stop,
    #[serde(rename = "ap-auto-provision.sh")]
    Auto,
}

#[derive(Clone, Copy)]
struct Step {
    script: Script,
    code: i32,
    reason: &'static str,
}

impl Step {
    const fn ok(script: Script) -> Self {
        Self {
            script,
            code: 0,
            reason: "",
        }
    }
    const fn rejection(script: Script, reason: &'static str) -> Self {
        Self {
            script,
            code: 1,
            reason,
        }
    }
}

struct Case {
    name: &'static str,
    expected: Vec<Step>,
}

const START: Step = Step::ok(Script::Start);
const STOP: Step = Step::ok(Script::Stop);
const AUTO: Step = Step::ok(Script::Auto);
const PENDING: Step = Step::rejection(
    Script::Bootstrap,
    "Pending AP configuration requires recovery",
);
const RESTORE: Step = Step::rejection(
    Script::Stop,
    "AP interface restoration failed; recovery fence is retained",
);
const MODE: &str = "Invalid AP_MODE";
const PHYSICAL: &str =
    "Unowned physical AP or unsupported role requires explicit recovery before a new start";
const REFUSE: &str = "AP service start failed; subsequent start work was refused";
const MALFORMED: &str = "Retained AP environment is invalid or exceeds its input bound";
const PARTIAL: &str = "Retained AP configuration is incomplete or describes different interfaces";
const EXISTING: &str = "Existing AP ownership requires recovery before bootstrap";

impl Suite {
    fn cases(self) -> Vec<Case> {
        let boot = |name, code, reason| Case {
            name,
            expected: vec![Step {
                script: Script::Bootstrap,
                code,
                reason,
            }],
        };
        let success = |name| boot(name, 0, "");
        let failure = |name, reason| boot(name, 1, reason);
        let mode = |name, expected| Case { name, expected };
        let refused = |name, reason| mode(name, vec![Step::rejection(Script::Start, reason)]);
        match self {
            Self::Bootstrap => vec![
                success("retained-exclusive"),
                success("retained-dedicated"),
                success("retained-concurrent"),
                success("no-combinations"),
                success("split-combinations"),
                success("shared-one-slot"),
                success("ap-vlan-only"),
                success("fresh-concurrent"),
                success("fresh-dedicated"),
                failure("invalid-mode", MODE),
                failure("invalid-identity", "Invalid AP interface identity"),
                failure("malformed-env", MALFORMED),
                failure("oversized-env", MALFORMED),
                failure("partial-retained", PARTIAL),
                failure("setup-failed", REFUSE),
                failure("hostapd-failed", REFUSE),
                failure("dnsmasq-failed", REFUSE),
                success("stale-auto"),
                boot("publish-rollback", 19, ""),
                mode(
                    "foreign-publish",
                    vec![
                        Step {
                            script: Script::Bootstrap,
                            code: 19,
                            reason: "AP bootstrap recovery is incomplete",
                        },
                        PENDING,
                    ],
                ),
                mode(
                    "crash-publish",
                    vec![
                        Step {
                            script: Script::Bootstrap,
                            code: -9,
                            reason: "",
                        },
                        PENDING,
                    ],
                ),
                success("private-secrets"),
                mode("pending-intent", vec![PENDING]),
                failure(
                    "running-force-refused",
                    "Stop the owned AP before regenerating its configuration",
                ),
                success("legacy-exclusive"),
                failure(
                    "same-phy-dedicated",
                    "Dedicated AP requires a different physical radio",
                ),
                failure("retained-interface-drift", PARTIAL),
                success("no-wireless"),
                success("no-ap-role"),
                success("shared-two-slot"),
                success("multiline-combinations"),
                failure("large-phy", "Cannot read station capabilities"),
                failure("native-phy-timeout", "Cannot read station capabilities"),
                boot("intent-stat-failed", 21, ""),
                failure(
                    "foreign-NM-rule",
                    "AP NM policy is not owned by the gateway",
                ),
                failure(
                    "symlink-NM-rule",
                    "AP NM policy is an unowned symbolic link",
                ),
                success("active-retained-owner"),
                failure("owner-generation-mismatch", EXISTING),
                failure("owner-pending", EXISTING),
                failure("cleanup-failed", REFUSE),
                failure(
                    "degraded-owner",
                    "Recorded AP services require recovery before bootstrap",
                ),
            ],
            Self::Mode => vec![
                mode("dedicated", vec![START, STOP]),
                refused("unowned-physical-dedicated_card", PHYSICAL),
                refused("unowned-physical-exclusive", PHYSICAL),
                mode("concurrent", vec![START, STOP]),
                refused(
                    "up-refused",
                    "Concurrent AP activation failed; station mode is preserved",
                ),
                refused(
                    "preexisting",
                    "Concurrent AP name already exists; refusing to claim or delete it",
                ),
                mode("exclusive", vec![START, STOP]),
                refused("invalid-empty", MODE),
                refused("invalid-false", MODE),
                refused("invalid-unavailable", MODE),
                refused("invalid-unknown", MODE),
                refused(
                    "invalid-dedicated-flag",
                    "AP mode conflicts with AP_EXCLUSIVE",
                ),
                refused("invalid-exclusive-iface", "Exclusive AP must use STA_IFACE"),
                refused(
                    "invalid-concurrent-iface",
                    "AP mode requires separate AP and STA interfaces",
                ),
                refused("invalid-concurrent-flag", "Invalid AP_EXCLUSIVE"),
                refused(
                    "same-phy-dedicated",
                    "Dedicated AP requires an independent physical radio",
                ),
                mode(
                    "unknown-create",
                    vec![
                        Step::rejection(
                            Script::Start,
                            "Virtual AP create failed; no exclusive fallback is allowed",
                        ),
                        Step::rejection(
                            Script::Start,
                            "AP owner receipt requires recovery before another start",
                        ),
                        Step::rejection(
                            Script::Stop,
                            "Unknown AP owner receipt; recovery fence is retained",
                        ),
                    ],
                ),
                mode("delete-refused", vec![START, RESTORE, STOP]),
                mode("name-reused", vec![START, RESTORE]),
                mode("restore-refused", vec![START, RESTORE, STOP]),
                mode("nm-handoff-refused", vec![START, RESTORE, STOP]),
                refused(
                    "native-identity-unavailable",
                    "Virtual AP create identity is unknown",
                ),
                refused(
                    "owner-operation-lock",
                    "Another AP interface operation is running",
                ),
                mode(
                    "unowned-legacy-AP",
                    vec![Step::rejection(
                        Script::Stop,
                        "An unowned AP interface exists",
                    )],
                ),
                mode("legacy-exclusive", vec![START, STOP]),
                mode("legacy-concurrent", vec![START, STOP]),
                mode(
                    "auto-hostapd-refused",
                    vec![Step::rejection(Script::Auto, "hostapd failed to start")],
                ),
                mode(
                    "auto-dnsmasq-refused",
                    vec![Step::rejection(Script::Auto, "dnsmasq failed to start")],
                ),
                mode("auto-skips-concurrent", vec![AUTO]),
                mode("auto-skips-dedicated_card", vec![AUTO]),
            ],
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Namespaces {
    network: String,
    mount: String,
    process: String,
}

impl Namespaces {
    fn read() -> AnyhowResult<Self> {
        let read = |name: &str| -> AnyhowResult<String> {
            Ok(fs::read_link(Path::new("/proc/self/ns").join(name))?
                .to_str()
                .context("Invalid namespace identifier")?
                .to_owned())
        };
        Ok(Self {
            network: read("net")?,
            mount: read("mnt")?,
            process: read("pid")?,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandResult {
    script: Script,
    exit_code: i32,
    calls: usize,
    stdout_sha256: String,
    stderr_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    suite: Suite,
    name: String,
    namespace: Namespaces,
    pid: u32,
    interfaces: Vec<String>,
    isolated_mounts: bool,
    real_user_radio_or_service_actions: bool,
    formal_acceptance: bool,
    commands: Vec<CommandResult>,
}

impl Case {
    fn check(
        &self,
        suite: Suite,
        outer: &Namespaces,
        report: &Value,
        work: &Path,
    ) -> AnyhowResult<()> {
        let observed = Observation::deserialize(report)?;
        let inner = observed.namespace;
        ensure!(
            observed.suite == suite
                && observed.name == self.name
                && observed.pid == 1
                && observed.interfaces == ["lo"]
                && observed.isolated_mounts
                && !observed.real_user_radio_or_service_actions
                && !observed.formal_acceptance
                && outer.network != inner.network
                && outer.mount != inner.mount
                && outer.process != inner.process
                && inner.network.starts_with("net:[")
                && inner.mount.starts_with("mnt:[")
                && inner.process.starts_with("pid:[")
                && observed.commands.len() == self.expected.len(),
            "Mismatched AP namespace, case or invocation count"
        );
        for (i, (actual, expected)) in observed
            .commands
            .into_iter()
            .zip(&self.expected)
            .enumerate()
        {
            let out = work.join(format!("step-{i}.stdout"));
            let err = work.join(format!("step-{i}.stderr"));
            for stream in [&out, &err] {
                ensure!(
                    stream.canonicalize()? == *stream
                        && stream.is_file()
                        && stream.metadata()?.len() <= 1024 * 1024,
                    "Unbound AP script output"
                );
            }
            let diagnostic = fs::read_to_string(&err)?;
            ensure!(
                actual.script == expected.script
                    && actual.exit_code == expected.code
                    && actual.calls <= 512
                    && actual.stdout_sha256 == digest(&out)?
                    && actual.stderr_sha256 == digest(&err)?
                    && diagnostic.contains(expected.reason)
                    && !diagnostic.contains("command not found")
                    && !diagnostic.contains("unbound variable")
                    && !diagnostic.contains("unregistered peer operation"),
                "{:?} step {i}: expected exit {} and {:?}, observed exit {} (diagnostic digest {})",
                expected.script,
                expected.code,
                expected.reason,
                actual.exit_code,
                actual.stderr_sha256
            );
        }
        Ok(())
    }
}

fn interfaces() -> AnyhowResult<BTreeSet<OsString>> {
    Ok(fs::read_dir("/sys/class/net")?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<Result<_, _>>()?)
}

fn sources(root: &Path) -> AnyhowResult<BTreeMap<PathBuf, String>> {
    let mut files = BTreeMap::new();
    for name in [
        "scripts/shared/_common.sh",
        "scripts/runtime/init-network.sh",
        "scripts/runtime/ap-setup.sh",
        "scripts/runtime/ap-teardown.sh",
        "scripts/runtime/ap-auto-provision.sh",
        "systemd/ng-gateway-ap-setup.service",
        "systemd/ng-gateway-ap-auto.service",
        "systemd/ng-gateway-hostapd.service",
        "systemd/ng-gateway-dnsmasq.service",
    ] {
        let path = root.join("deploy/linux").join(name);
        ensure!(
            path.is_file() && path.canonicalize()? == path,
            "Redirected AP source {name}"
        );
        files.insert(path.strip_prefix(root)?.to_owned(), digest(&path)?);
    }
    Ok(files)
}

/// Only ordinary experiment failures can be accumulated after successful namespace teardown.
#[derive(Debug)]
struct ScenarioFailed;

impl Display for ScenarioFailed {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str("AP scenario failed")
    }
}

const SCENARIO_FAILURE: i32 = 70;

/// Every scenario starts with only immutable script inputs. Namespace exit discards all service state.
fn execute(
    root: &Path,
    base: &Path,
    binary: &Path,
    run: &RunContext,
    selection: &[(Suite, Case)],
) -> AnyhowResult<Value> {
    let initial = Namespaces::read()?;
    let outside = interfaces()?;
    let identity = digest(binary)?;
    let files = sources(root)?;
    let mut records = Vec::new();
    let mut mode_calls = 0;
    let mut errors = Vec::new();
    for (index, (suite, case)) in selection.iter().enumerate() {
        run.check_active()?;
        let work = base.join(format!("case-{index}"));
        fs::create_dir(&work)?;
        let observed = (|| -> AnyhowResult<Value> {
            for (relative, expected) in &files {
                let path = work.join(relative.strip_prefix("deploy/linux")?);
                fs::create_dir_all(path.parent().context("No AP input root")?)?;
                fs::copy(root.join(relative), &path)?;
                ensure!(digest(&path)? == *expected, "AP script or unit changed");
            }
            ensure!(
                digest(binary)? == identity && binary.canonicalize()? == binary,
                "Replaced AP peer"
            );
            let mut command = CommandSpec::tool("unshare", &work, Duration::from_secs(65))?;
            command.limit_output(1024 * 1024)?;
            command
                .command()
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("LC_ALL", "C")
                .args([
                    "--user",
                    "--map-root-user",
                    "--mount",
                    "--net",
                    "--pid",
                    "--fork",
                    "--kill-child",
                    "--mount-proc",
                ])
                .arg(binary)
                .arg("ap");
            let input = json!({"suite":suite,"name":case.name,"outside":initial});
            let outcome =
                command.run(run, &work.join("namespace"), &serde_json::to_vec(&input)?)?;
            if outcome.state == TerminalState::Failed
                && outcome.facts.exit_code == Some(SCENARIO_FAILURE)
            {
                outcome.require_success().context(ScenarioFailed)?;
            }
            outcome.require_success()?;
            let path = outcome.log.context("Missing AP observation")?.path;
            let report: Value = read_json(&path)?;
            case.check(*suite, &initial, &report, &work)
                .context(ScenarioFailed)?;
            Ok(report)
        })();
        let removed = fs::remove_dir_all(&work);
        ensure!(
            Namespaces::read()? == initial && interfaces()? == outside,
            "AP test affected a caller namespace"
        );
        if let Err(error) = removed {
            if let Err(primary) = observed {
                return Err(primary).context(format!("AP cleanup failed: {error}"));
            }
            return Err(error.into());
        }
        ensure!(!work.try_exists()?, "Unretired AP fixture");
        match observed {
            Ok(report) => {
                if *suite == Suite::Mode {
                    mode_calls += case.expected.len();
                }
                records.push(report);
            }
            Err(error) => {
                run.check_active()?;
                let message = format!("{suite:?}/{}: {error:#}", case.name);
                if !error.is::<ScenarioFailed>() {
                    return Err(error).context(format!("{suite:?}/{}", case.name));
                }
                errors.push(message);
            }
        }
    }
    ensure!(errors.is_empty(), "AP refusals: {}", errors.join(" | "));
    ensure!(
        sources(root)? == files && digest(binary)? == identity,
        "AP execution inputs changed"
    );
    Ok(
        json!({"results":records,"input_sha256":files,"peer_sha256":identity,"mode_invocations":mode_calls,
        "outside":initial,"formal_acceptance":false,"real_user_radio_or_service_actions":false}),
    )
}

pub(super) fn run() -> AnyhowResult<()> {
    ensure!(
        cfg!(target_os = "linux"),
        "AP software experiments require isolated Linux user namespaces"
    );
    let root = workspace_root()?;
    let run = RunContext::install()?;
    let temporary = TempBuilder::new().prefix("ng-ap-").tempdir()?;
    let base = temporary.path().canonicalize()?;
    let peer = Peer::build(&root, &base, &run)?;
    let selection = [Suite::Bootstrap, Suite::Mode]
        .into_iter()
        .flat_map(|suite| suite.cases().into_iter().map(move |case| (suite, case)))
        .collect::<Vec<_>>();
    let outcome = execute(&root, &base, peer.verified()?, &run, &selection);
    let cleanup = temporary.close();
    match (outcome, cleanup) {
        (Ok(report), Ok(())) => {
            run.check_active()?;
            println!("{report}");
            Ok(())
        }
        (Err(primary), Err(extra)) => Err(primary).context(format!("AP cleanup failed: {extra}")),
        (Err(primary), _) => Err(primary),
        (_, Err(extra)) => Err(extra.into()),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/ap_protocol.rs"]
mod tests;
