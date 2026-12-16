//! Bind actual commissioning invocations to their parent, wait status and scenario.
use super::{arguments, trace, PROGRAM};
use crate::{
    build_artifacts::is_sha256,
    verify::{
        evidence::{bounded_records, decode},
        isolation::hash,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

/// The test reports the scenario after waiting for its own child. The verifier
/// obtains addresses, arguments, creation order and exits independently from strace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scenario {
    BeforeBoot,
    PendingFile,
    PendingLink,
    Unprivileged,
    ZeroPort,
    PortOverflow,
    InvalidPort,
    RedirectedRoot,
    InstallationMismatch,
    PublicCredentials,
    ForeignCredentials,
    RadioSymlink,
    RadioHardlink,
    RadioDirectory,
    PublicDestination,
    PublishLeft,
    PublishRight,
    AlreadyPublished,
    MaximumPort,
}

const GUARDS: &[Scenario] = &[
    Scenario::BeforeBoot,
    Scenario::PendingFile,
    Scenario::PendingLink,
    Scenario::Unprivileged,
    Scenario::ZeroPort,
    Scenario::PortOverflow,
    Scenario::InvalidPort,
    Scenario::RedirectedRoot,
    Scenario::InstallationMismatch,
    Scenario::PublicCredentials,
    Scenario::ForeignCredentials,
    Scenario::RadioSymlink,
    Scenario::RadioHardlink,
    Scenario::RadioDirectory,
    Scenario::PublicDestination,
];
const PUBLISHERS: &[Scenario] = &[Scenario::PublishLeft, Scenario::PublishRight];
const AFTER: &[Scenario] = &[Scenario::AlreadyPublished, Scenario::MaximumPort];

impl Scenario {
    fn required() -> usize {
        GUARDS.len() + PUBLISHERS.len() + AFTER.len()
    }

    fn check(self, args: &[String], status: u8) -> AnyhowResult<()> {
        let tail: &[&str] = match self {
            Self::ZeroPort => &["--url-port", "0"],
            Self::PortOverflow => &["--url-port", "65536"],
            Self::InvalidPort => &["--url-port", "invalid"],
            Self::RedirectedRoot => &["--root", "/tmp"],
            Self::MaximumPort => &["--url-port", "65535"],
            _ => &[],
        };
        let command = [
            "/tool/ng-gateway-device-label",
            "--serial",
            "fixture-1",
            "--output",
            "/qa/label.json",
        ];
        ensure!(
            args.iter()
                .map(String::as_str)
                .eq(command.into_iter().chain(tail.iter().copied())),
            "Another CLI or arguments for {self:?}"
        );
        let permitted = match self {
            Self::ZeroPort | Self::PortOverflow | Self::InvalidPort | Self::RedirectedRoot => {
                status == 2
            }
            Self::PublishLeft | Self::PublishRight => matches!(status, 0 | 1),
            Self::MaximumPort => status == 0,
            Self::BeforeBoot
            | Self::PendingFile
            | Self::PendingLink
            | Self::Unprivileged
            | Self::InstallationMismatch
            | Self::PublicCredentials
            | Self::ForeignCredentials
            | Self::RadioSymlink
            | Self::RadioHardlink
            | Self::RadioDirectory
            | Self::PublicDestination
            | Self::AlreadyPublished => status == 1,
        };
        ensure!(permitted, "Unexpected {self:?} label exit {status}");
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    scenario: Scenario,
    pid: u32,
    code: u8,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Program {
    argv: Vec<String>,
    exit: u8,
    alignment: u8,
}

impl Program {
    /// Only the registered, empty-environment CLI has this lossless three-line transcript.
    /// Preserve strace's observed padding without retaining any parent environment.
    fn original(&self) -> AnyhowResult<String> {
        let executable = self.argv.first().context("Missing CLI executable")?;
        let args = self
            .argv
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<Vec<_>, _>>()?
            .join(", ");
        let padding = " ".repeat(usize::from(self.alignment));
        Ok(hash(format!(
            "execve(\"{executable}\", [{args}], []) = 0\nexit_group({code}){padding}= ?\n+++ exited with {code} +++\n",
            code=self.exit,
        )))
    }
}

#[derive(Debug, Clone, Copy)]
enum Event {
    Start(u32),
    Wait { pid: u32, code: u8 },
}

const WORKER_BYTES: u64 = 64 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Journey {
    harness: u32,
    worker: u32,
    traces: BTreeMap<u32, String>,
    observed: Vec<Observation>,
    children: BTreeMap<u32, Program>,
    worker_bytes: String,
}

impl Journey {
    /// Order comes from the sole test thread, never from PID sorting or a
    /// replaceable list of inferred events. The leader's environment is excluded.
    fn sequence(&self) -> AnyhowResult<Vec<Event>> {
        ensure!(
            self.worker_bytes.len() as u64 <= WORKER_BYTES
                && self.worker_bytes.ends_with('\n')
                && self.traces.get(&self.worker) == Some(&hash(&self.worker_bytes)),
            "Replaced commissioning worker trace"
        );
        let mut worker = Task::default();
        for line in self.worker_bytes.split_terminator('\n') {
            ensure!(
                line.is_ascii()
                    && !line.contains(['"', '\'', '\\', '\r', '\0'])
                    && [
                        "clone(",
                        "clone3(",
                        "fork(",
                        "vfork(",
                        "wait4(",
                        "exit(",
                        "exit_group(",
                        "--- SIGCHLD {",
                        "+++ exited with "
                    ]
                    .iter()
                    .any(|head| line.starts_with(head)),
                "Unexpected event in commissioning worker"
            );
            worker.consume(line)?;
        }
        ensure!(
            worker.exit == Some(0) && worker.thread.is_none() && worker.argv.is_none(),
            "Commissioning thread was replaced or did not exit successfully"
        );
        Ok(worker.events)
    }

    pub(super) fn verify(&self, proof: &trace::History) -> AnyhowResult<()> {
        let total = Scenario::required();
        ensure!(
            self.observed.len() == total
                && self.children.len() == total
                && self.harness != 0
                && self.worker != 0
                && self.harness != self.worker
                && self.traces.len() == proof.traces
                && self.traces.len() == total + 2
                && proof.processes == total + 1
                && proof.programs.get(PROGRAM) == Some(&(total as u64))
                && self.traces.values().all(|s| is_sha256(s))
                && hash(serde_json::to_vec(&self.traces)?) == proof.original_sha256,
            "Incomplete or substituted commissioning invocation set"
        );
        let mut parents = BTreeMap::from([(self.worker, self.harness)]);
        let mut children = BTreeMap::new();
        for entry in &self.observed {
            ensure!(
                entry.pid > 0
                    && entry.pid != self.harness
                    && parents.insert(entry.pid, self.worker).is_none()
                    && children.insert(entry.pid, entry).is_none(),
                "Repeated commissioning child {}",
                entry.pid
            );
            let invocation = self
                .children
                .get(&entry.pid)
                .context("Untraced label execution")?;
            entry.scenario.check(&invocation.argv, invocation.exit)?;
            ensure!(
                self.traces.get(&entry.pid) == Some(&invocation.original()?),
                "Label invocation differs from its original trace for PID {}",
                entry.pid
            );
            ensure!(
                invocation.exit == entry.code,
                "Child exit does not match the harness"
            );
        }
        ensure!(
            self.traces.contains_key(&self.harness)
                && parents.keys().all(|pid| self.traces.contains_key(pid))
                && hash(serde_json::to_vec(&parents)?) == proof.links_sha256,
            "Foreign commissioning process tree"
        );
        let mut events = self.sequence()?.into_iter();
        ensure!(
            events.len() == 2 * total,
            "Missing or excessive launch and wait events"
        );
        let mut reported = self.observed.iter();
        for group in GUARDS
            .iter()
            .map(std::slice::from_ref)
            .chain(std::iter::once(PUBLISHERS))
            .chain(AFTER.iter().map(std::slice::from_ref))
        {
            let mut expected = group.iter().copied().collect::<BTreeSet<_>>();
            let mut running = BTreeSet::new();
            // Both racers must be launched before either wait. Do not prescribe the winner.
            for _ in group {
                let Some(Event::Start(pid)) = events.next() else {
                    anyhow::bail!("Missing launch before wait")
                };
                let invocation = children
                    .remove(&pid)
                    .context("Unrelated or repeated label launch")?;
                ensure!(
                    expected.remove(&invocation.scenario) && running.insert(pid),
                    "Unexpected commissioning sequence at {:?}",
                    invocation.scenario
                );
            }
            let mut published = 0;
            for _ in group {
                let Some(Event::Wait { pid, code }) = events.next() else {
                    anyhow::bail!("Missing label wait")
                };
                let observed = reported.next().context("Unreported child result")?;
                ensure!(
                    running.remove(&pid) && observed.pid == pid && observed.code == code,
                    "Wait does not belong to the reported child"
                );
                published += usize::from(code == 0);
            }
            if group == PUBLISHERS {
                ensure!(
                    published == 1,
                    "Exactly one concurrent label publisher must succeed"
                );
            }
        }
        ensure!(
            events.next().is_none() && reported.next().is_none() && children.is_empty(),
            "Unmatched commissioning child"
        );
        Ok(())
    }
}

/// One harness, its test thread and the invoked processes. Non-executing
/// threads are still part of lineage and may own the fork/wait records.
#[derive(Default)]
struct Task {
    argv: Option<Vec<String>>,
    thread: Option<u32>,
    alignment: Option<u8>,
    events: Vec<Event>,
    exit: Option<u8>,
}

impl Task {
    fn consume(&mut self, line: &str) -> AnyhowResult<()> {
        ensure!(
            self.exit.is_none(),
            "Additional events after process termination"
        );
        if let Some((path, ok)) = trace::invocation(line)? {
            ensure!(
                ok && self.argv.is_none(),
                "Unexpected commissioning executable"
            );
            let body = line
                .strip_prefix("execve(")
                .and_then(|v| v.split_once(", "))
                .context("Unregistered QA exec syntax")?
                .1;
            let end = body.find("], ").context("Missing complete QA argv")? + 1;
            let argv: Vec<String> = decode(&body.as_bytes()[..end])?;
            ensure!(
                argv.first().is_some_and(|name| name == path),
                "Inconsistent QA program and argv"
            );
            if path == "/tool/commissioning" {
                ensure!(
                    argv==arguments() && body[end..].contains(r#""CARGO_BIN_EXE_ng-gateway-device-label=/tool/ng-gateway-device-label""#),
                    "Wrong commissioned program or harness selection"
                );
            } else {
                ensure!(
                    path == "/tool/ng-gateway-device-label" && &body[end..] == ", []) = 0",
                    "Unregistered application or inherited label environment"
                );
            }
            self.argv = Some(argv);
        } else if let Some(pid) = trace::child(line) {
            if line.contains("CLONE_THREAD") {
                ensure!(
                    self.thread.replace(pid).is_none(),
                    "Multiple commissioning workers"
                );
            } else {
                self.events.push(Event::Start(pid));
            }
        } else if let Some(wait) = line.strip_prefix("wait4(") {
            let Some((body, result)) = wait.rsplit_once(" = ") else {
                anyhow::bail!("Incomplete label wait")
            };
            if result.starts_with("? ERESTART") || result.starts_with("-1 EINTR ") {
                return Ok(());
            }
            let pid = result.parse::<u32>()?;
            let prefix = format!("{pid}, [{{WIFEXITED(s) && WEXITSTATUS(s) == ");
            let code = body
                .strip_prefix(&prefix)
                .and_then(|s| s.strip_suffix("}], 0, NULL)"))
                .context("Missing successful wait or abnormal label exit")?
                .parse::<u8>()?;
            self.events.push(Event::Wait { pid, code });
        } else if let Some(exit) = line.strip_prefix("exit_group(") {
            let (_, spaces) = exit
                .strip_suffix("= ?")
                .and_then(|raw| raw.split_once(')'))
                .context("Invalid exit_group record")?;
            ensure!(
                spaces.bytes().all(|b| b == b' ')
                    && self
                        .alignment
                        .replace(u8::try_from(spaces.len())?)
                        .is_none(),
                "Repeated or malformed exit_group"
            );
        } else if let Some(status) = line.strip_prefix("+++ exited with ") {
            self.exit = Some(
                status
                    .strip_suffix(" +++")
                    .context("Invalid process termination")?
                    .parse()?,
            );
        } else {
            ensure!(
                !line.starts_with("+++"),
                "Signalled or replaced label process"
            );
        }
        ensure!(
            self.events.len() <= Scenario::required() * 2,
            "Excessive commissioning events"
        );
        Ok(())
    }
}

impl Journey {
    /// Recover the process order and CLI outcomes before the private tmpfs is retired.
    pub(super) fn capture(
        dir: &Path,
        outcomes: &Path,
        proof: &trace::History,
    ) -> AnyhowResult<Self> {
        let mut observed = Vec::new();
        bounded_records(outcomes, 16 * 1024, 1024, |_, line| {
            ensure!(
                observed.len() < Scenario::required(),
                "Additional commissioning result"
            );
            observed.push(decode(line.as_bytes())?);
            Ok(())
        })?;
        let mut tasks = BTreeMap::new();
        let mut traces = BTreeMap::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let pid = path
                .file_name()
                .and_then(|v| v.to_str())
                .and_then(|n| n.strip_prefix("exec."))
                .context("Unrecognized commissioning trace")?
                .parse::<u32>()?;
            ensure!(
                pid != 0 && tasks.len() < Scenario::required() + 2,
                "Unexpected station process"
            );
            let mut state = Task::default();
            let mut digest = Sha256::new();
            bounded_records(&path, 1024 * 1024, 64 * 1024, |_, line| {
                digest.update(line.as_bytes());
                digest.update(b"\n");
                state.consume(line)
            })?;
            ensure!(
                state.exit.is_some() && tasks.insert(pid, state).is_none(),
                "Duplicate or incomplete commissioning process"
            );
            traces.insert(pid, hex::encode(digest.finalize()));
        }
        let harness = tasks
            .iter()
            .find_map(|(&pid, t)| t.thread.is_some().then_some(pid))
            .context("No commissioning thread")?;
        let leader = tasks
            .remove(&harness)
            .context("Missing commissioning harness")?;
        ensure!(
            leader.argv.as_ref().is_some_and(|a| a == &arguments())
                && leader.exit == Some(0)
                && leader.events.is_empty(),
            "Wrong harness invocation or retirement"
        );
        let worker = leader.thread.context("Missing label supervisor")?;
        let owner = tasks.remove(&worker).context("Missing test thread")?;
        ensure!(
            owner.thread.is_none() && owner.argv.is_none() && owner.exit == Some(0),
            "Foreign test thread"
        );
        let mut children = BTreeMap::new();
        for (pid, task) in tasks {
            ensure!(
                task.events.is_empty() && task.thread.is_none(),
                "Unregistered label descendants"
            );
            children.insert(
                pid,
                Program {
                    argv: task.argv.context("No label command")?,
                    exit: task.exit.context("Missing label exit")?,
                    alignment: task.alignment.context("Missing label exit_group")?,
                },
            );
        }
        let mut worker_bytes = String::new();
        bounded_records(
            &dir.join(format!("exec.{worker}")),
            WORKER_BYTES,
            WORKER_BYTES,
            |_, line| {
                worker_bytes.push_str(line);
                worker_bytes.push('\n');
                Ok(())
            },
        )?;
        let result = Self {
            harness,
            worker,
            traces,
            observed,
            children,
            worker_bytes,
        };
        result.verify(proof)?;
        Ok(result)
    }
}
