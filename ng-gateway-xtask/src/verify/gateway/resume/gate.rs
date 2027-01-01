//! Verify the handed-off outer failure, worker, original command outputs and retained SDK samples.
use super::FAILED;
use crate::{
    package::native::Target,
    verify::{
        cargo::BenchProgram,
        ci::Job,
        evidence::{read_json, read_sealed_summary, regular_digest, Fingerprint, MAX_BYTES},
        execution::{now_ns, streams::Log, Interval, ProcessOutcome, RunContext},
        gateway::{
            driver::{External, SCHEMA_VERSION},
            matrix::Coordinate,
            mqtt::Workload,
            reference::{Scope, Shape},
            sdk_mapping::{self, Matrix},
            thermal::History,
        },
        peer::Peer,
        qualification::Coverage,
        system::inputs::ContextInputs,
        terminal::{ExitPolicy, TerminalState},
        Comparison,
    },
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
};

pub(super) struct Original {
    pub(super) worker: PathBuf,
    pub(super) report: Value,
    pub(super) peer: Peer,
    pub(super) interval: Interval,
    pub(super) end: u64,
    evidence: BTreeMap<PathBuf, String>,
}

#[derive(Deserialize)]
struct Handoff {
    worker: PathBuf,
    command_state: TerminalState,
    actual_formal_outer_exit_code: i32,
    same_source_ui_and_compiler: bool,
    outer_command_terminal_sha256: String,
    worker_terminal_sha256: String,
    report_sha256: String,
    source: Value,
}

#[derive(Deserialize)]
struct Workspace {
    source: Value,
    inputs_sha256: Value,
}

#[derive(Deserialize)]
struct Command {
    cwd: PathBuf,
    target: PathBuf,
    argv: Vec<String>,
    exit_code: i32,
    elapsed_seconds: f64,
    monotonic_ns: Interval,
    log: Log,
    stderr: Log,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Issuer {
    Outer,
    Worker,
}

impl Command {
    fn read(root: &Path, dir: &Path, name: &str, sha: &str) -> AnyhowResult<Self> {
        let raw = read_sealed_summary(&dir.join(name), sha)?;
        let command = Self::deserialize(&raw)?;
        ensure!(
            TerminalState::read_command(&raw)? == TerminalState::Failed
                && command.exit_code == 1
                && command.cwd == root
                && command.target == root.join("target"),
            "Missing failed lifecycle execution"
        );
        command.monotonic_ns.duration(command.elapsed_seconds)?;
        command.log.verify(&dir.join("command.stdout"))?;
        command.stderr.verify(&dir.join("command.stderr"))?;
        Ok(command)
    }

    fn issued(&self, by: Issuer) -> AnyhowResult<()> {
        let actual = match self.argv.as_slice() {
            [cargo, alias, rest @ ..]
                if by == Issuer::Outer && cargo == "cargo" && alias == "xtask" =>
            {
                rest
            }
            [tool, rest @ ..] if Path::new(tool) == env::current_exe()?.canonicalize()? => rest,
            _ => anyhow::bail!("Wrong lifecycle command owner"),
        };
        ensure!(
            actual == Job::GatewayLifecycle.invocation(),
            "Retained command selected a different suite"
        );
        Ok(())
    }
}

/// Parse the one wire label at the handoff, never as a policy selector within the experiment.
#[derive(Deserialize)]
#[serde(try_from = "&str")]
struct Remaining(Coordinate);

impl TryFrom<&str> for Remaining {
    type Error = AnyhowError;

    fn try_from(label: &str) -> AnyhowResult<Self> {
        let mut fields = label.split('/');
        let scope = match fields.next() {
            Some("fixed_dirty") => Scope::FixedDirty,
            Some("sparse_dirty") => Scope::SparseDirty,
            _ => anyhow::bail!("Unknown failed workload"),
        };
        let mut count = || -> AnyhowResult<u32> {
            let n = fields
                .next()
                .filter(|n| !n.starts_with('0') && n.bytes().all(|c| c.is_ascii_digit()))
                .context("Invalid failed workload size")?;
            Ok(n.parse()?)
        };
        let shape = Shape {
            scope,
            points: count()?,
            changed: count()?,
        };
        ensure!(
            fields.next().is_none() && shape.changed <= shape.points,
            "Invalid failed workload coordinate"
        );
        Ok(Self(Coordinate::Broker(Workload::Dirty(shape))))
    }
}

#[derive(Deserialize)]
struct Failed<'a> {
    schema_version: u32,
    domain: Comparison,
    suite: &'a str,
    profile: &'a str,
    state: TerminalState,
    coverage: Coverage,
    remaining: [Remaining; 1],
    git_head: &'a str,
    #[serde(borrow)]
    source_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    verification_inputs_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    observer_sha256: Fingerprint<'a>,
}

impl<'a> Failed<'a> {
    fn read(report: &'a Value) -> AnyhowResult<Self> {
        let proof = Self::deserialize(report)?;
        ensure!(
            proof.schema_version == SCHEMA_VERSION
                && proof.domain == Comparison::Lifecycle
                && proof.state == TerminalState::Failed
                && proof.coverage == Coverage::Incomplete
                && proof.suite == "gateway"
                && proof.profile == "release"
                && proof.remaining[0].0 == Coordinate::Broker(Workload::Dirty(FAILED))
                && report.get("resumption").is_none()
                && report.get("retained_fixed").is_none(),
            "Another original obligation or worker failure"
        );
        Ok(proof)
    }
}

impl Original {
    pub(super) fn read(
        root: &Path,
        gate: &Path,
        resources: &ContextInputs,
        scope: &RunContext,
    ) -> AnyhowResult<Self> {
        scope.check_active()?;
        let active = &resources.source;
        let selected = gate.join("terminal.json");
        let inputs = gate.join("workspace-inputs.json");
        let seal = regular_digest(&selected, MAX_BYTES)?;
        let input_sha = regular_digest(&inputs, MAX_BYTES)?;
        let recorded: Handoff = read_json(&selected)?;
        let before: Workspace = read_json(&inputs)?;
        let worker = recorded.worker;
        let target = root.join("target");
        ensure!(
            worker.starts_with(&target)
                && worker != gate
                && !gate.starts_with(&worker)
                && worker.canonicalize()? == worker
                && worker.is_dir()
                && worker
                    .file_name()
                    .is_some_and(|n| n == "lifecycle-performance"),
            "Foreign original worker"
        );
        let outer = Command::read(
            root,
            gate,
            "outer-command-terminal.json",
            &recorded.outer_command_terminal_sha256,
        )?;
        let inner = Command::read(
            root,
            &worker,
            "terminal.json",
            &recorded.worker_terminal_sha256,
        )?;
        outer.issued(Issuer::Outer)?;
        inner.issued(Issuer::Worker)?;
        let end = outer.monotonic_ns.end;
        ensure!(
            outer.monotonic_ns.start <= inner.monotonic_ns.start
                && inner.monotonic_ns.end <= end
                && end <= now_ns()?
                && recorded.command_state == TerminalState::Failed
                && recorded.actual_formal_outer_exit_code == 1
                && recorded.same_source_ui_and_compiler
                && recorded.source == before.source
                && before.source == active.identity
                && before.inputs_sha256 == active.hashes,
            "Different original command, compiler or retained sources"
        );
        let report_path = worker.join("report.json");
        let report = read_sealed_summary(&report_path, &recorded.report_sha256)?;
        let failure = Failed::read(&report)?;
        let mut expected = json!({});
        resources.identify(&mut expected)?;
        ensure!(
            expected.as_object().is_some_and(|fields| fields
                .iter()
                .all(|(key, value)| report.get(key) == Some(value)))
                && active.identity["workspace_head"] == failure.git_head
                && Fingerprint::try_from(&active.identity["source_sha256"])?
                    == failure.source_sha256
                && Fingerprint::try_from(&active.identity["verification_inputs_sha256"])?
                    == failure.verification_inputs_sha256,
            "Different original worker, product or verification inputs"
        );
        let host = Target::host()?;
        External::deserialize(&report["external_inputs"])?.verify(&report, host)?;
        History::read(&report["thermal"], host)?;
        let peer_metadata = worker.join("peer-metadata.stdout");
        let peer_build = worker.join("peer-build.stdout");
        let [peer_meta_sha, peer_build_sha] = [
            regular_digest(&peer_metadata, MAX_BYTES)?,
            regular_digest(&peer_build, MAX_BYTES)?,
        ];
        let peer = Peer::retained(root, &worker, failure.observer_sha256.into())?;
        let sdk = &report["sdk_mapping"];
        let mapped = sdk_mapping::verify(sdk)?;
        let sdk_dir = worker.join("sdk-mapping");
        let metadata = sdk_dir.join("metadata.stdout");
        let metadata_sha = regular_digest(&metadata, MAX_BYTES)?;
        let events = sdk_dir.join("build.stdout");
        let product = BenchProgram::SdkMapping.select(root, &metadata, &events, &target)?;
        let activation = sdk_dir.join("mapping-terminal.json");
        let terminal = <&str>::from(Fingerprint::try_from(&sdk["terminal_sha256"])?);
        let state = ProcessOutcome::deserialize(&read_sealed_summary(&activation, terminal)?)?;
        let stem = sdk_dir.join("mapping-samples");
        let (output, diagnostic) = state.original_logs(&stem)?;
        state.confirmed_exit(&stem, ExitPolicy::Command)?;
        ensure!(
            sdk["artifact_sha256"] == product.sha256
                && sdk["cargo_events_sha256"] == product.events_sha256
                && sdk["sha256"] == output.sha256
                && mapped.process == state.facts
                && state.argv.len() == 1
                && Path::new(&state.argv[0]) == product.executable
                && state.cwd == root
                && state.monotonic_ns.start >= inner.monotonic_ns.start
                && state.monotonic_ns.end <= inner.monotonic_ns.end
                && Matrix::read(&output.path)? == mapped.samples,
            "Different original SDK mapping run"
        );
        let mut evidence = BTreeMap::new();
        for (path, sha) in [
            (selected, seal),
            (inputs, input_sha),
            (
                gate.join("outer-command-terminal.json"),
                recorded.outer_command_terminal_sha256,
            ),
            (
                worker.join("terminal.json"),
                recorded.worker_terminal_sha256,
            ),
            (outer.log.path, outer.log.sha256),
            (outer.stderr.path, outer.stderr.sha256),
            (inner.log.path, inner.log.sha256),
            (inner.stderr.path, inner.stderr.sha256),
            (report_path, recorded.report_sha256),
            (activation, terminal.to_owned()),
            (output.path.clone(), output.sha256.clone()),
            (diagnostic.path.clone(), diagnostic.sha256.clone()),
            (metadata, metadata_sha),
            (events, product.events_sha256),
            (product.executable, product.sha256),
            (peer_metadata, peer_meta_sha),
            (peer_build, peer_build_sha),
        ] {
            ensure!(
                path.starts_with(&target) && evidence.insert(path, sha).is_none(),
                "Foreign or repeated lifecycle evidence"
            );
        }
        let original = Self {
            worker,
            report,
            interval: inner.monotonic_ns,
            end,
            evidence,
            peer,
        };
        original.verify()?;
        Ok(original)
    }

    pub(super) fn verify(&self) -> AnyhowResult<&BTreeMap<PathBuf, String>> {
        self.peer.verified()?;
        for (path, hash) in &self.evidence {
            ensure!(
                path.canonicalize()? == *path && regular_digest(path, u64::MAX)? == *hash,
                "Original lifecycle command, stream or program changed: {}",
                path.display()
            );
        }
        Ok(&self.evidence)
    }
}

#[cfg(test)]
mod tests {
    use super::{Command, Failed, Issuer};
    use crate::verify::{
        abi::digest,
        ci::Job,
        execution::{CommandSpec, RunContext},
    };
    use anyhow::Result as AnyhowResult;
    use serde_json::json;
    use std::{env::current_exe, fs, iter::once, time::Duration};

    #[test]
    fn only_the_original_canonical_failure_label_can_select_a_replay() -> AnyhowResult<()> {
        let original = json!({"schema_version":4,"domain":"lifecycle","suite":"gateway","profile":"release",
            "coverage":"incomplete","state":"FAILED","remaining":["fixed_dirty/1000/100"],
            "git_head":"1".repeat(40),"source_sha256":"a".repeat(64),"verification_inputs_sha256":"b".repeat(64),
            "observer_sha256":"c".repeat(64)});
        Failed::read(&original)?;
        for (key, value) in [
            ("schema_version", json!(3)),
            ("state", json!("PASSED")),
            ("domain", json!("foundation")),
            ("coverage", json!("complete")),
            ("remaining", json!([])),
            (
                "remaining",
                json!(["fixed_dirty/1000/100", "fixed_dirty/1000/100"]),
            ),
            ("remaining", json!(["fixed_dirty/1000/+100"])),
            ("remaining", json!(["fixed_dirty/01000/100"])),
            ("remaining", json!(["fixed_dirty/10000/100"])),
            ("remaining", json!(["sparse_dirty/1000/100"])),
            ("remaining", json!(["fixed_dirty/1000/100/"])),
            ("resumption", json!(null)),
            ("retained_fixed", json!(true)),
        ] {
            let mut changed = original.clone();
            changed[key] = value;
            assert!(Failed::read(&changed).is_err(), "{key}");
        }
        Ok(())
    }

    #[test]
    fn retained_logs_cannot_be_swapped_or_shared_even_after_resealing() -> AnyhowResult<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let dir = root.join("target/lifecycle-performance");
        fs::create_dir_all(&dir)?;
        let mut spec =
            CommandSpec::new(&fs::canonicalize("/bin/sh")?, &root, Duration::from_secs(5))?;
        spec.command()
            .args(["-c", "echo original; echo diagnostic >&2; exit 1"]);
        let run = spec.run(&RunContext::install()?, &dir.join("command"), &[])?;
        let mut record = json!(run);
        record["target"] = json!(root.join("target"));
        let file = dir.join("terminal.json");
        fs::write(&file, serde_json::to_vec(&record)?)?;
        let mut command = Command::read(&root, &dir, "terminal.json", &digest(&file)?)?;
        assert!(command.issued(Issuer::Worker).is_err());
        command.argv = ["cargo", "xtask"]
            .into_iter()
            .chain(Job::GatewayLifecycle.invocation().iter().copied())
            .map(str::to_owned)
            .collect();
        command.issued(Issuer::Outer)?;
        assert!(command.issued(Issuer::Worker).is_err());
        command.argv = once(current_exe()?.canonicalize()?.display().to_string())
            .chain(
                Job::GatewayLifecycle
                    .invocation()
                    .iter()
                    .map(|s| s.to_string()),
            )
            .collect();
        command.issued(Issuer::Worker)?;
        command.argv.push("foreign".into());
        assert!(command.issued(Issuer::Worker).is_err());
        let alias = dir.join("other-command");
        fs::create_dir(&alias)?;
        for key in ["log", "stderr"] {
            let name = if key == "log" {
                "command.stdout"
            } else {
                "command.stderr"
            };
            fs::hard_link(dir.join(name), alias.join(name))?;
        }
        let mut other = record.clone();
        other["log"]["path"] = json!(alias.join("command.stdout"));
        other["stderr"]["path"] = json!(alias.join("command.stderr"));
        let aliased = alias.join("terminal.json");
        fs::write(&aliased, serde_json::to_vec(&other)?)?;
        assert!(
            Command::read(&root, &alias, "terminal.json", &digest(&aliased)?).is_err(),
            "Another command reused both streams via hard links"
        );
        for name in ["command.stdout", "command.stderr"] {
            fs::remove_file(alias.join(name))?;
            fs::copy(dir.join(name), alias.join(name))?;
        }
        Command::read(&root, &alias, "terminal.json", &digest(&aliased)?)?;
        for shared in [false, true] {
            let mut swapped = record.clone();
            swapped["log"] = record["stderr"].clone();
            if !shared {
                swapped["stderr"] = record["log"].clone();
            }
            fs::write(&file, serde_json::to_vec(&swapped)?)?;
            assert!(
                Command::read(&root, &dir, "terminal.json", &digest(&file)?).is_err(),
                "Accepted redirected command streams"
            );
        }
        Ok(())
    }
}
