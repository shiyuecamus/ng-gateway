//! Join the guest observations with the Docker host's independent launch records.
use super::{
    experiment::Environment,
    trace::{self, History, Scope, WorkerTrace},
};
use crate::{
    build_artifacts::is_sha256,
    verify::{abi::digest, evidence::Transcript, execution::RunContext},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, env, fs, io::Write, path::Path};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    Probe,
    Bootstrap,
    Execution,
    Station,
}

#[derive(Deserialize, Serialize)]
#[serde(from = "ObservedTrace")]
pub(super) struct Captured {
    phase: Phase,
    environment: Environment,
    instance: String,
    observer_sha256: String,
    #[serde(flatten)]
    pub(super) history: History,
}

/// Keep the published flat form while checking every field at the decoding boundary.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservedTrace {
    phase: Phase,
    environment: Environment,
    instance: String,
    observer_sha256: String,
    traces: usize,
    processes: usize,
    attempts: u64,
    completed: u64,
    interpreter_attempts: u64,
    interpreter_execs: u64,
    inspected: u64,
    programs: BTreeMap<String, u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    iec_worker: Option<WorkerTrace>,
    original_sha256: String,
    links_sha256: String,
    images_sha256: String,
}

impl From<ObservedTrace> for Captured {
    fn from(row: ObservedTrace) -> Self {
        Self {
            phase: row.phase,
            environment: row.environment,
            instance: row.instance,
            observer_sha256: row.observer_sha256,
            history: History {
                traces: row.traces,
                processes: row.processes,
                attempts: row.attempts,
                completed: row.completed,
                interpreter_attempts: row.interpreter_attempts,
                interpreter_execs: row.interpreter_execs,
                inspected: row.inspected,
                programs: row.programs,
                iec_worker: row.iec_worker,
                original_sha256: row.original_sha256,
                links_sha256: row.links_sha256,
                images_sha256: row.images_sha256,
            },
        }
    }
}

impl Captured {
    pub(super) fn read(
        dir: &Path,
        phase: Phase,
        environment: Environment,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        let observer = env::current_exe()?.canonicalize()?;
        let observer_sha256 = digest(&observer)?;
        let instance = fs::read_to_string("/etc/hostname")?.trim().to_owned();
        let policy = match phase {
            Phase::Probe => Scope::Probe(environment),
            Phase::Bootstrap | Phase::Execution | Phase::Station => Scope::Core,
        };
        let history = trace::read(dir, policy, run)?;
        ensure!(
            digest(&observer)? == observer_sha256,
            "Changed process observer"
        );
        Ok(Self {
            phase,
            environment,
            instance,
            observer_sha256,
            history,
        })
    }

    pub(super) fn verify(
        &self,
        phase: Phase,
        environment: Environment,
        instance: &str,
        verifier: &str,
    ) -> AnyhowResult<()> {
        ensure!(
            self.phase == phase
                && self.environment == environment
                && (phase == Phase::Execution || self.history.iec_worker.is_none())
                && self.instance == instance
                && self.observer_sha256 == verifier
                && is_sha256(verifier),
            "Different {environment:?} {phase:?} producer, observer or execution"
        );
        Ok(())
    }

    pub(super) fn instance(&self) -> &str {
        &self.instance
    }
}

/// Docker supplies the full ID and actual hostname. The guest never selects its
/// own role, image, invocation label or success status during signoff.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    container: String,
    hostname: String,
    image: String,
    label: String,
    user: String,
    network: String,
    status: String,
    exit_code: i32,
    oom_killed: bool,
}

impl Launch {
    fn verify(&self, label: &str, user: &str) -> AnyhowResult<()> {
        ensure!(
            is_sha256(&self.container)
                && self.image.strip_prefix("sha256:").is_some_and(is_sha256)
                && (12..=self.container.len()).contains(&self.hostname.len())
                && self.container.starts_with(&self.hostname)
                && self.label == label
                && self.user == user
                && self.network == "none"
                && self.status == "exited"
                && self.exit_code == 0
                && !self.oom_killed,
            "Wrong or incomplete Docker launch for {label}"
        );
        Ok(())
    }
}

/// These hashes are obtained by the host from the original files while the
/// isolated processes are stopped. The final job separately authenticates the pair.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Origin {
    core: Launch,
    station: Launch,
    pub(super) observed_sha256: String,
    pub(super) station_sha256: String,
    core_sha256: String,
    verifier_sha256: String,
}

fn checksum(record: &impl Serialize, newline: bool) -> AnyhowResult<String> {
    let mut hash = Transcript::default();
    serde_json::to_writer(&mut hash, record)?;
    if newline {
        hash.write_all(b"\n")?;
    }
    Ok(hash.finish())
}

impl Origin {
    pub(super) fn verify(
        &self,
        data: &Value,
        lane: Environment,
        run: &str,
        attempt: &str,
    ) -> AnyhowResult<()> {
        let label = format!("{run}-{attempt}-{}", lane.name());
        self.core.verify(&label, "verifier")?;
        self.station.verify(&format!("{label}-station"), "0:0")?;
        ensure!(
            self.core.image == self.station.image
                && self.core.container != self.station.container
                && self.core.hostname != self.station.hostname
                && is_sha256(&self.verifier_sha256)
                && data["core"]["verifier_sha256"] == self.verifier_sha256
                && data["station"]["selection"]["verifier"] == self.verifier_sha256,
            "Unrelated {lane:?} compiler and commissioning selections"
        );
        let observed = data
            .as_object()
            .context("Missing isolated observation")?
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "origin" | "station"))
            .collect::<BTreeMap<_, _>>();
        ensure!(
            checksum(&data["core"], false)? == self.core_sha256
                && checksum(&data["station"], true)? == self.station_sha256
                && checksum(&observed, true)? == self.observed_sha256,
            "Changed {lane:?} commissioning, core or observation original"
        );
        for (phase, record) in [
            (Phase::Probe, &data["probe"]),
            (Phase::Bootstrap, &data["bootstrap"]),
            (Phase::Execution, &data["execution"]),
            (Phase::Station, &data["station"]["trace"]),
        ] {
            let owner = if phase == Phase::Station {
                &self.station
            } else {
                &self.core
            };
            Captured::deserialize(record)?.verify(
                phase,
                lane,
                &owner.hostname,
                &self.verifier_sha256,
            )?;
        }
        Ok(())
    }

    pub(super) fn independent(&self, other: &Self) -> AnyhowResult<()> {
        ensure!(
            self.core.image != other.core.image
                && [&self.core, &self.station]
                    .iter()
                    .all(|role| [&other.core, &other.station]
                        .iter()
                        .all(|other| role.container != other.container
                            && role.hostname != other.hostname)),
            "Reused isolated image or workload container"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/isolated_sources.rs"]
mod tests;
