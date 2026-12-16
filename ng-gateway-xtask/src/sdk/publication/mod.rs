//! A publication can only resume after observing the exact staged bytes at the destination.
use super::{
    archive::Archives,
    arguments::Publish,
    contract::{self, Contract, PACKAGES},
    record::{Reviewed, Scope, Staging, REPOSITORY},
    remote::{Remote, State},
    source,
};
use crate::verify::{
    abi::digest,
    checkout::git,
    evidence::read_json,
    execution::{build_jobs, CommandSpec, ProcessOutcome, RunContext},
    peer::Peer,
    receipts,
    terminal::{ExitPolicy, TerminalState},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, OpenOptions},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{self, Path},
    thread,
    time::{Duration, Instant},
};
use tempfile::Builder as TempBuilder;

use uuid::Uuid;

/// No Cargo resolution or network access may precede the version and checkout gate.
fn preflight(root: &Path, path: &Path) -> AnyhowResult<(Staging, Value)> {
    let contract = Contract::read(root)?;
    let original: Value = read_json(path)?;
    let authority = Staging::deserialize(&original).context("Invalid local SDK staging receipt")?;
    ensure!(
        authority.scope == Scope::LocalStaging
            && authority.sdk == contract.version
            && authority.abi == contract.major,
        "Expected a qualified local SDK staging receipt"
    );
    source::frozen(root, &authority.commit, &authority.ui_commit)?;
    Ok((authority, original))
}

/// An operation is never retried from a transport result. Only a fresh read can advance it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Ord, PartialOrd)]
enum Object {
    Package(&'static str),
    Image,
}
impl Object {
    fn name(self) -> &'static str {
        match self {
            Self::Package(name) => name,
            Self::Image => "sdk-reference",
        }
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Transfer {
    Submitted,
    Uncertain,
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum Access {
    Read,
    Publish,
}

/// Tests have their own isolated storage and are given no process or production transport.
trait Destination {
    fn inspect(&mut self, object: Object) -> AnyhowResult<State>;
    fn prepare(&mut self, object: Object) -> AnyhowResult<()>;
    fn submit(&mut self, object: Object) -> AnyhowResult<Transfer>;
    fn pause(&mut self) -> AnyhowResult<()>;
    fn final_read(&mut self) -> AnyhowResult<()>;
}

const INDEX_DEADLINE: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_secs(4);

fn visible(site: &mut impl Destination, object: Object) -> AnyhowResult<()> {
    let started = Instant::now();
    for _ in 0..=INDEX_DEADLINE.as_secs() / POLL_INTERVAL.as_secs() {
        if site.inspect(object)? == State::Present {
            return Ok(());
        }
        if started.elapsed() >= INDEX_DEADLINE {
            break;
        }
        site.pause()?;
    }
    anyhow::bail!("Original identity for {} is not visible. Resolve the uncertain publication before retrying",object.name())
}

fn advance(site: &mut impl Destination, access: Access) -> AnyhowResult<Value> {
    let mut initial = BTreeMap::new();
    for object in PACKAGES
        .map(Object::Package)
        .into_iter()
        .chain([Object::Image])
    {
        let state = site.inspect(object)?;
        ensure!(
            access == Access::Publish || state == State::Present,
            "Public verification requires a complete, identical release: {}",
            object.name()
        );
        initial.insert(object, state);
    }
    let mut observed = json!({});
    for (object, before) in PACKAGES
        .map(Object::Package)
        .into_iter()
        .chain([Object::Image])
        .map(|o| (o, initial[&o]))
    {
        let mut transfer = None;
        if access == Access::Publish {
            let current = site.inspect(object)?;
            match current {
                State::Present => {}
                State::Pending => visible(site, object)?,
                State::Missing if before != State::Missing => anyhow::bail!(
                    "Previously visible publication disappeared: {}",
                    object.name()
                ),
                State::Missing => {
                    site.prepare(object)?;
                    match site.inspect(object)? {
                        State::Present => {}
                        State::Pending => visible(site, object)?,
                        State::Missing => {
                            transfer = Some(site.submit(object)?);
                            visible(site, object).with_context(|| {
                                format!("Read after {:?} for {}", transfer, object.name())
                            })?;
                        }
                    }
                }
            }
        }
        observed[object.name()] =
            json!({"before":before,"transfer":transfer,"confirmed":State::Present});
    }
    site.final_read()?;
    Ok(observed)
}

/// Authenticate the tracked remote head without writing fetched objects or refs into the checkout.
fn remote_head(root: &Path, revision: &str, run: &RunContext, work: &Path) -> AnyhowResult<String> {
    let cache = tempfile::tempdir_in(work)?;
    let objects = cache.path().join("objects");
    fs::create_dir(&objects)?;
    let original = git(
        root,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ],
    )?;
    let original = original.trim_end();
    ensure!(
        Path::new(original).is_absolute()
            && !original.contains([':', '\n'])
            && git(root, &["rev-parse", "--is-shallow-repository"])?.trim() == "false",
        "Publication requires an unambiguous full release clone"
    );
    let query = |label: &str, args: &[&str], capture: bool| -> AnyhowResult<String> {
        let mut spec = CommandSpec::tool("git", root, Duration::from_secs(120))?;
        spec.inherit(&["HOME", "SSH_AUTH_SOCK"]);
        spec.command()
            .env("GIT_OBJECT_DIRECTORY", &objects)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", original)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["--no-replace-objects", "--no-optional-locks"])
            .args(args);
        if !capture {
            spec.private_output()?;
        }
        let facts = spec.run(run, &cache.path().join(label), &[])?;
        ensure!(
            facts.state == TerminalState::Passed,
            "Could not verify the remote main branch during {label}"
        );
        match facts.log {
            Some(log) => Ok(fs::read_to_string(log.path)?),
            None => Ok(String::new()),
        }
    };
    let head = |label: &str| -> AnyhowResult<String> {
        let bound = query(
            label,
            &["ls-remote", "--exit-code", "origin", "refs/heads/main"],
            true,
        )?;
        let id = bound
            .strip_suffix("\trefs/heads/main\n")
            .filter(|id| {
                id.len() == 40
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            })
            .context("No unambiguous remote main")?;
        Ok(id.to_owned())
    };
    let original = head("before")?;
    if original != revision {
        query(
            "observe",
            &[
                "fetch",
                "--no-tags",
                "--quiet",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--no-auto-maintenance",
                "--refmap=",
                "origin",
                "refs/heads/main",
            ],
            false,
        )?;
        query(
            "ancestor",
            &["merge-base", "--is-ancestor", revision, &original],
            false,
        )?;
        ensure!(
            head("after")? == original,
            "Remote main changed during verification"
        );
    }
    cache.close()?;
    Ok(original)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CargoStep {
    Preview,
    Package,
    Publish,
}

impl CargoStep {
    fn name(self) -> &'static str {
        match self {
            Self::Preview => "preview",
            Self::Package => "package",
            Self::Publish => "publish",
        }
    }
}

const UPLOAD_LIMIT: Duration = Duration::from_secs(7200);

/// A returned success, failure 101 or an interrupted connection are never final registry evidence.
fn transfer_outcome(object: Object, outcome: &ProcessOutcome) -> AnyhowResult<Transfer> {
    let facts = &outcome.facts;
    ensure!(
        outcome.state == facts.verdict(ExitPolicy::Command)?,
        "SDK transfer wait facts conflict with its state"
    );
    ensure!(
        facts.cleanup_error.is_none()
            && facts.runner_error.is_none()
            && facts.external_signal.is_none()
            && facts.unretired_group_members_after_leader_exit.is_empty(),
        "Publication process did not retire cleanly"
    );
    match (outcome.state, facts.exit_code) {
        (TerminalState::Passed, Some(0)) => Ok(Transfer::Submitted),
        (TerminalState::Failed, Some(101)) if matches!(object, Object::Package(_)) => {
            Ok(Transfer::Uncertain)
        }
        (TerminalState::Failed, Some(1)) if object == Object::Image => Ok(Transfer::Uncertain),
        (TerminalState::EnvironmentStop, _)
            if facts.environment_stop.as_deref()
                == Some("ENVIRONMENT_DECLARED_OPERATION_TIMEOUT") =>
        {
            Ok(Transfer::Uncertain)
        }
        _ => anyhow::bail!(
            "The {} upload did not complete: {} exit {:?}",
            object.name(),
            outcome.state,
            facts.exit_code
        ),
    }
}

struct Publication<'a> {
    root: &'a Path,
    request: &'a Publish,
    reviewed: &'a Reviewed,
    receipt: &'a Path,
    archive: &'a Path,
    archives: &'a Archives,
    out: &'a Path,
    remote: Remote<'a>,
}

impl Publication<'_> {
    fn unchanged(&self) -> AnyhowResult<()> {
        self.remote.run.check_active()?;
        let release = &self.reviewed.selected;
        source::frozen(self.root, &release.commit, &release.ui_commit)?;
        self.archives.recheck()?;
        self.reviewed.unchanged(self.receipt, self.archive)
    }

    /// Only the bounded process result is durable. Credential-bearing stdout and stderr are drained.
    fn invoke(&self, name: &str, mut command: CommandSpec) -> AnyhowResult<ProcessOutcome> {
        self.remote.run.check_active()?;
        command.private_output()?;
        let result = command.run(self.remote.run, &self.remote.work.join(name), &[])?;
        let record = json!({"tool":result.argv,"state":result.state,"process":result.facts});
        receipts::terminal(&self.out.join(format!("{name}.json")), &record)?;
        self.remote.run.check_active()?;
        Ok(result)
    }

    fn cargo(&self, name: &str, step: CargoStep) -> AnyhowResult<ProcessOutcome> {
        ensure!(PACKAGES.contains(&name), "Unregistered SDK upload");
        let mut command = CommandSpec::cargo(self.root, UPLOAD_LIMIT)?;
        let target = self.remote.work.join(name);
        if step == CargoStep::Publish {
            command.inherit(&["CARGO_REGISTRY_TOKEN", "CARGO_REGISTRIES_CRATES_IO_TOKEN"]);
        }
        let cargo = command.command();
        cargo
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env("CARGO_TARGET_DIR", &target)
            .env("CARGO_BUILD_JOBS", build_jobs());
        match step {
            CargoStep::Preview => cargo.args(["publish", "--dry-run"]),
            CargoStep::Package => cargo.arg("package"),
            CargoStep::Publish => cargo.arg("publish"),
        };
        cargo
            .args(["--locked", "--registry", "crates-io", "--target-dir"])
            .arg(&target)
            .args(["-p", name]);
        self.invoke(&format!("{name}-{}", step.name()), command)
    }

    fn same_package(&self, name: &str) -> AnyhowResult<()> {
        let path = self
            .remote
            .work
            .join(name)
            .join("package")
            .join(format!("{name}-{}.crate", self.archives.version));
        ensure!(
            path.canonicalize()? == path
                && path.is_file()
                && self.archives.checksums.get(name) == Some(&digest(&path)?),
            "Individual package {name} differs from the qualified release"
        );
        Ok(())
    }

    fn oras(&self) -> AnyhowResult<ProcessOutcome> {
        let tool = Path::new(&self.request.oras);
        let mut command = if tool.components().count() > 1 {
            CommandSpec::new(&tool.canonicalize()?, self.root, UPLOAD_LIMIT)?
        } else {
            CommandSpec::tool(&self.request.oras, self.root, UPLOAD_LIMIT)?
        };
        command.inherit(&["HOME", "DOCKER_CONFIG"]);
        command.command().args([
            "cp",
            "--from-oci-layout",
            &format!(
                "{}@{}",
                self.archive.display(),
                self.reviewed.selected.index
            ),
            &format!("docker.io/{REPOSITORY}:sdk-{}", self.archives.version),
        ]);
        self.invoke("oras-copy", command)
    }
}

impl Destination for Publication<'_> {
    fn inspect(&mut self, object: Object) -> AnyhowResult<State> {
        match object {
            Object::Package(name) => self.remote.package(name),
            Object::Image => self.remote.tag(),
        }
    }
    fn prepare(&mut self, object: Object) -> AnyhowResult<()> {
        ensure!(!self.request.verify_only, "Read-only SDK request");
        self.unchanged()?;
        if let Object::Package(name) = object {
            for step in [CargoStep::Preview, CargoStep::Package] {
                self.cargo(name, step)?.require_success()?;
            }
            self.same_package(name)?;
        }
        Ok(())
    }
    fn submit(&mut self, object: Object) -> AnyhowResult<Transfer> {
        ensure!(!self.request.verify_only, "Read-only SDK request");
        self.unchanged()?;
        let outcome = match object {
            Object::Package(name) => {
                self.same_package(name)?;
                self.cargo(name, CargoStep::Publish)?
            }
            Object::Image => self.oras()?,
        };
        transfer_outcome(object, &outcome)
    }
    fn pause(&mut self) -> AnyhowResult<()> {
        self.remote.run.check_active()?;
        thread::sleep(POLL_INTERVAL);
        self.remote.run.check_active()
    }
    fn final_read(&mut self) -> AnyhowResult<()> {
        self.remote.verify_all()?;
        self.unchanged()
    }
}

impl Publish {
    /// A single local lock protects all worktrees of the release repository.
    /// Remote identities are checked separately immediately before each transfer.
    pub(super) fn run(self, root: &Path, run: &RunContext) -> AnyhowResult<()> {
        let receipt = path::absolute(&self.staged_receipt)?;
        let common = git(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let directory = Path::new(common.trim_end());
        ensure!(
            directory.is_absolute() && directory.is_dir(),
            "Missing common Git directory"
        );
        let lock = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(directory.join("ng-gateway-sdk-publish.lock"))?;
        ensure!(lock.metadata()?.is_file(), "Invalid publication lock");
        lock.try_lock().context("Another SDK publisher is active")?;
        let (staged, original) = preflight(root, &receipt)?;
        let (contract, graph) = contract::check(root, run)?;
        let archive = path::absolute(&self.oci_archive)?;
        let archives = Archives::open(
            root,
            Path::new(&self.packages),
            &staged.commit,
            &contract,
            &graph,
        )?;
        let reviewed = Reviewed::open(
            root,
            &receipt,
            &staged,
            &original,
            &archives.checksums,
            &archive,
        )?;
        let selected = &reviewed.selected;
        let private = TempBuilder::new().prefix("ng-sdk-publish-").tempdir()?;
        let work = private.path().canonicalize()?;
        let output = path::absolute(&self.output)?;
        fs::create_dir_all(&output)?;
        let out = output.canonicalize()?.join(format!(
            "sdk-{}-publish-{}",
            contract.version,
            Uuid::new_v4().simple()
        ));
        DirBuilder::new().mode(0o700).create(&out)?;
        eprintln!("SDK publication receipts: {}", out.display());
        let attempt = (|| {
            let main = remote_head(root, &selected.commit, run, &work)?;
            let ui = remote_head(&root.join("ng-gateway-ui"), &selected.ui_commit, run, &work)?;
            let peer = Peer::build(root, &work, run)?;
            let remote = Remote {
                work: &work,
                peer: &peer,
                run,
                selected,
                version: &contract.version,
            };
            let access = if self.verify_only {
                Access::Read
            } else {
                Access::Publish
            };
            let mut site = Publication {
                root,
                request: &self,
                reviewed: &reviewed,
                receipt: &receipt,
                archive: &archive,
                archives: &archives,
                out: &out,
                remote,
            };
            site.unchanged()?;
            receipts::terminal(
                &out.join("inputs.json"),
                &json!({"selection":selected,"remote_heads":{"main":main,"ui":ui},
                "staging_sha256":reviewed.staged_sha256,"oci_archive_sha256":reviewed.archive_sha256,
                "verify_only":self.verify_only,"peer_sha256":peer.sha256}),
            )?;
            advance(&mut site, access)
        })();
        let observed = match (attempt, private.close()) {
            (value, Ok(())) => value?,
            (Err(e), Err(clean)) => {
                return Err(e).context(format!("Failed to retire SDK publisher workspace: {clean}"))
            }
            (_, Err(clean)) => return Err(clean.into()),
        };
        run.check_active()?;
        receipts::terminal(
            &out.join("registry.json"),
            &json!({"sdk":contract.version,"abi":contract.major,
            "index":selected.index,"children":selected.children,"observations":observed,"anonymous_readback":true}),
        )?;
        println!(
            "Verified public SDK {} and both OCI manifests.",
            contract.version
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/sdk_publication.rs"]
mod tests;
