//! Re-read every retained raw role. This code never opens a transport or starts a producer.
use super::{
    acquisition::{Round as AcquisitionRound, Workload as AcquisitionWorkload},
    attempts::{Admission, Attempt, PAIRS},
    ingress::TraceSet,
    mapping::round::Round as MappingRound,
    matrix::Coordinate,
    mqtt::{Round as MqttRound, Workload},
    rounds::Experiment,
    trials, Role,
};
use crate::verify::{abi::digest, evidence::read_json, terminal};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path, slice};

#[derive(Default)]
pub(super) struct Replay {
    ingress: TraceSet,
    terminals: BTreeSet<String>,
    time: u64,
}

impl Replay {
    pub(super) fn end(&self) -> u64 {
        self.time
    }

    fn slot(
        &mut self,
        run: &Experiment<'_>,
        dir: &Path,
        coordinate: Coordinate,
        role: Role,
        original: &Value,
    ) -> AnyhowResult<()> {
        let physical = run.physical;
        physical.run.check_active()?;
        let (assembly, source) = run.cohort.select(run.matrix, coordinate, role)?;
        let record: Value = read_json(&dir.join("terminal.json"))?;
        let execution = trials::interval(dir, &record)?;
        let digest = execution["terminal_sha256"]
            .as_str()
            .context("Missing process digest")?;
        let end = terminal::measurement_end(&json!({"terminal":record,"previous":self.time}))?;
        ensure!(
            self.terminals.insert(digest.to_owned()),
            "Duplicate process in retained measurement"
        );
        self.time = trials::count(&end)?;
        let actual = match coordinate {
            Coordinate::Host(workload) => AcquisitionRound {
                physical,
                assembly,
                source,
                workload,
            }
            .replay(dir, &mut self.ingress)?,
            Coordinate::Mapping(points) => MappingRound {
                physical,
                assembly,
                source,
                points,
            }
            .replay(dir, original)?,
            Coordinate::Broker(workload) => MqttRound {
                physical,
                assembly,
                source,
                peer: run.peer,
                workload,
            }
            .replay(dir, run.matrix.suite, original, &mut self.ingress)?,
        };
        ensure!(
            actual == *original,
            "The raw {} {} observation does not reproduce the reported sample",
            coordinate.label(),
            role.name()
        );
        Ok(())
    }

    pub(super) fn coordinate(
        &mut self,
        exp: &Experiment<'_>,
        dir: &Path,
        key: Coordinate,
        row: &Value,
    ) -> AnyhowResult<()> {
        ensure!(
            dir.is_dir() && dir.canonicalize()? == dir,
            "Missing original measurement folder"
        );
        let mut folders = BTreeSet::new();
        let mut replay = |folder: String, role: Role, sample: &Value| -> AnyhowResult<()> {
            ensure!(folders.insert(folder.clone()), "Reused role directory");
            self.slot(exp, &dir.join(&folder), key, role, sample)
                .with_context(|| format!("Retained {folder}"))
        };
        if exp.matrix.overlay(key)?.is_none() {
            let candidates = row["candidate_rounds"]
                .as_array()
                .context("No observed limited rounds")?;
            ensure!(candidates.len() == PAIRS, "Missing limited rounds");
            for (i, round) in candidates.iter().enumerate() {
                replay(
                    format!("{}-candidate", i + 1),
                    Role::Candidate,
                    &round["results"]["candidate"],
                )?;
            }
        } else {
            let rows = row["pairs"].as_array().context("Missing original pairs")?;
            let dirty = if let Coordinate::Broker(Workload::Dirty(shape)) = key {
                Some(shape)
            } else {
                None
            };
            let zero = matches!(key, Coordinate::Host(AcquisitionWorkload::Zero(_)));
            let mut attempts = 0usize;
            for (i, pair) in rows.iter().enumerate() {
                let order = Role::order(i + 1);
                let final_attempt = if dirty.is_some() {
                    usize::try_from(trials::count(&pair["attempt"])?)?
                } else {
                    1
                };
                ensure!(
                    (1..=PAIRS + 1).contains(&final_attempt)
                        && pair["pair"] == i + 1
                        && pair["order"] == json!(order),
                    "Changed original attempt roster"
                );
                for attempt in 1..=final_attempt {
                    for role in order {
                        let sample = if attempt == final_attempt {
                            &pair[if zero { "measured" } else { "results" }][role.name()]
                        } else {
                            let cause = Admission::for_shape(
                                exp.matrix.suite,
                                dirty.context("Foreign attempt")?,
                            )
                            .context("Unapproved attempt")?;
                            let entry = &row[cause.field()][attempts];
                            ensure!(
                                entry["pair"] == i + 1
                                    && entry["attempt"] == attempt
                                    && entry["order"] == json!(order),
                                "Omitted earlier attempt"
                            );
                            &entry[role.name()]
                        };
                        let folder = if let Some(shape) = dirty {
                            Attempt {
                                shape,
                                pair: i + 1,
                                attempt,
                                role,
                            }
                            .name()
                        } else {
                            format!("{}-{}", i + 1, role.name())
                        };
                        replay(folder, role, sample)?;
                    }
                    if attempt < final_attempt {
                        attempts += 1;
                    }
                }
            }
        }
        for file in dir.read_dir()? {
            let file = file?;
            ensure!(
                file.file_type()?.is_dir()
                    && folders.remove(file.file_name().to_str().context("Unnamed role")?),
                "Unexpected role in prior lifecycle evidence"
            );
        }
        ensure!(folders.is_empty(), "Missing original lifecycle windows");
        Ok(())
    }

    pub(super) fn all(
        &mut self,
        exp: &Experiment<'_>,
        work: &Path,
        report: &Value,
    ) -> AnyhowResult<Value> {
        let mut bindings = json!({});
        for &group in exp.matrix.suite.groups() {
            let area = work.join(group.key());
            let path = area.join("comparison.json");
            let previous: Value = read_json(&path)?;
            ensure!(
                path.canonicalize()? == path
                    && previous == report["host_measurements"][group.key()],
                "Substituted original worker group"
            );
            let sha = digest(&path)?;
            let header = exp.cohort.header(exp.matrix, group)?;
            ensure!(
                header.as_object().is_some_and(|fields| fields
                    .iter()
                    .all(|(name, value)| previous[name] == *value)),
                "Recorded comparison roles do not match the original products"
            );
            let recorded = if let Some(key) = group.name() {
                previous[key]
                    .as_array()
                    .context("Missing original scales")?
                    .as_slice()
            } else {
                slice::from_ref(&previous)
            };
            let expected = exp.matrix.coordinates(group)?;
            ensure!(
                recorded.len() == expected.len(),
                "Missing original workload coordinates"
            );
            for (coordinate, record) in expected.into_iter().zip(recorded) {
                ensure!(
                    record.get("rejected_reference_shutdown").is_none(),
                    "Lifecycle cannot borrow a foundation replacement"
                );
                self.coordinate(exp, &area.join(coordinate.label()), coordinate, record)?;
            }
            ensure!(
                sha == digest(&path)?,
                "Changed original group after raw replay"
            );
            bindings[group.key()] = json!(sha);
        }
        Ok(bindings)
    }
}
