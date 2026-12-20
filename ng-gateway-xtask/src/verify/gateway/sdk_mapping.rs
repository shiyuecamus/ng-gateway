//! Measure public SDK mapping in its own ordinary Release executable.
use super::{distribution, number};
use crate::verify::{
    abi::digest,
    cargo::BenchProgram,
    evidence::{records, valid_hash},
    execution::{CommandSpec, RunContext},
    receipts,
    terminal::{ExitPolicy, ProcessFacts, TerminalState},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::Path, time::Duration};

const POINTS: [u64; 3] = [1, 100, 1000];
const TRIALS: u64 = 5;
const ITERATIONS: u64 = 64;
const STAGES: [&str; 3] = ["compile_ns", "materialize_input_ns", "apply_ns"];
const HEADER: &str = "points,trial,iteration,compile_ns,materialize_input_ns,apply_ns";
const COUNT: usize = POINTS.len() * TRIALS as usize * ITERATIONS as usize;

#[derive(Eq, PartialEq)]
pub(super) struct Matrix(Vec<[u64; 3]>);

pub(in crate::verify) struct Measurement {
    pub(super) samples: Matrix,
    pub(super) process: ProcessFacts,
}

impl Matrix {
    pub(super) fn read(path: &Path) -> AnyhowResult<Self> {
        let mut values = BTreeMap::new();
        records(path, |line, text| {
            if line == 1 {
                ensure!(text == HEADER, "Unexpected SDK mapping measurement columns");
                return Ok(());
            }
            let mut fields = text.split(',');
            let mut next = || number(fields.next().context("Missing SDK mapping column")?);
            let id = (next()?, next()?, next()?);
            ensure!(
                POINTS.contains(&id.0)
                    && (1..=TRIALS).contains(&id.1)
                    && (1..=ITERATIONS).contains(&id.2),
                "Unregistered mapping sample {id:?}"
            );
            let sample = [next()?, next()?, next()?];
            ensure!(
                fields.next().is_none()
                    && !sample.contains(&0)
                    && values.insert(id, sample).is_none(),
                "Zero, duplicate or malformed SDK sample {id:?}"
            );
            Ok(())
        })?;
        ensure!(values.len() == COUNT, "Missing required mapping samples");
        Ok(Self(values.into_values().collect()))
    }

    pub(super) fn inspect(&self) -> AnyhowResult<(Value, String)> {
        ensure!(self.0.len() == COUNT, "Missing mapping iterations");
        let mut input = self.0.iter();
        let mut sha = Sha256::new();
        sha.update(HEADER.as_bytes());
        sha.update(b"\n");
        let mut trials = Vec::new();
        for points in POINTS {
            for trial in 1..=TRIALS {
                let mut times: [Vec<u64>; 3] = Default::default();
                for iteration in 1..=ITERATIONS {
                    let data = input.next().context("Missing SDK timing")?;
                    ensure!(!data.contains(&0), "Missing stage measurement");
                    let [compile, materialize, apply] = data;
                    sha.update(format!(
                        "{points},{trial},{iteration},{compile},{materialize},{apply}\n"
                    ));
                    for (series, &n) in times.iter_mut().zip(data) {
                        series.push(n);
                    }
                }
                let mut stages = STAGES.into_iter().zip(times).collect::<Vec<_>>();
                stages.sort_unstable_by_key(|(key, _)| *key);
                for (stage, series) in stages {
                    let mut row = distribution(series)?;
                    row["point_count"] = json!(points);
                    row["trial"] = json!(trial);
                    row["stage"] = json!(stage);
                    row["observations"] = json!(ITERATIONS);
                    trials.push(row);
                }
            }
        }
        Ok((
            json!({"iterations":COUNT,"trials":trials}),
            hex::encode(sha.finalize()),
        ))
    }
}

pub(in crate::verify) fn capture(
    root: &Path,
    target: &Path,
    work: &Path,
    run: &RunContext,
) -> AnyhowResult<Value> {
    fs::create_dir(work)?;
    let program = BenchProgram::SdkMapping;
    let product = program.build(root, target, work, run)?;
    let command = CommandSpec::new(&product.executable, root, Duration::from_secs(120))?;
    let observed = command.run(run, &work.join("mapping-samples"), &[])?;
    let terminal = work.join("mapping-terminal.json");
    receipts::terminal(&terminal, &json!(observed))?;
    observed.require_success()?;
    let log = observed.log.context("No SDK measurements")?;
    let data = Matrix::read(&log.path)?;
    let (mut result, canonical) = data.inspect()?;
    ensure!(
        log.sha256 == canonical
            && digest(&log.path)? == log.sha256
            && product.sha256 == digest(&product.executable)?
            && product.events_sha256 == digest(&work.join("build.stdout"))?,
        "SDK mapping output, executable or compilation changed"
    );
    result["stage_samples_ns"] = json!(data.0);
    result["sha256"] = json!(log.sha256);
    result["terminal_sha256"] = json!(digest(&terminal)?);
    result["program"] = json!(program.name());
    result["feature"] = json!("modbus");
    result["profile"] = json!("release");
    result["process"] = json!(observed.facts);
    result["artifact_sha256"] = json!(product.sha256);
    result["cargo_events_sha256"] = json!(product.events_sha256);
    verify(&result)?;
    Ok(result)
}

pub(in crate::verify) fn verify(record: &Value) -> AnyhowResult<Measurement> {
    let process = ProcessFacts::projection(&record["process"])?;
    ensure!(
        record["profile"] == "release"
            && record["program"] == BenchProgram::SdkMapping.name()
            && record["feature"] == "modbus"
            && ["artifact_sha256", "cargo_events_sha256", "terminal_sha256"]
                .iter()
                .all(|&key| valid_hash(&record[key]))
            && process.verdict(ExitPolicy::Command)? == TerminalState::Passed,
        "Unbound SDK mapping executable"
    );
    let samples = Matrix(Vec::<[u64; 3]>::deserialize(&record["stage_samples_ns"])?);
    let (observed, sha) = samples.inspect()?;
    ensure!(
        record["sha256"] == sha
            && record["iterations"] == observed["iterations"]
            && record["trials"] == observed["trials"],
        "SDK mapping receipt does not match its iterations"
    );
    Ok(Measurement { samples, process })
}
