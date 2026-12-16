//! Run a fixed, serial comparison. The independent readers finish before the next role opens.
use super::{
    acquisition::{Round as AcquisitionRound, Workload as Host},
    attempts::{self, Admission, Budget, PAIRS},
    cohort::Cohort,
    ingress::TraceSet,
    mapping::round::Round as MappingRound,
    matrix::{Coordinate, Group, Matrix},
    mqtt::{Round as MqttRound, Workload as Broker},
    pairs,
    reference::Shape,
    resume, shutdown,
    staging::Overlay,
    trials::Physical,
    windows, Role,
};
use crate::verify::{
    evidence,
    kafka::{partitions, Session},
    peer::Peer,
    receipts,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{fs, path::Path};

pub(super) struct Experiment<'a> {
    pub(super) physical: &'a Physical<'a>,
    pub(super) peer: &'a Peer,
    pub(super) matrix: &'a Matrix,
    pub(super) cohort: &'a Cohort,
}

#[derive(Default)]
struct Sequence {
    replacements: Budget,
    sources: TraceSet,
}

fn add(base: &mut Value, fields: Value) -> AnyhowResult<()> {
    let Value::Object(fields) = fields else {
        anyhow::bail!("Expected measured fields")
    };
    let target = base.as_object_mut().context("No measured coordinate")?;
    for (key, value) in fields {
        ensure!(
            !target.contains_key(&key),
            "Overlapping observation ownership: {key}"
        );
        target.insert(key, value);
    }
    Ok(())
}

impl Experiment<'_> {
    fn sample(
        &self,
        kind: Coordinate,
        role: Role,
        dir: &Path,
        broker: Option<&Session<'_>>,
        unique: &mut TraceSet,
    ) -> AnyhowResult<Value> {
        self.physical.run.check_active()?;
        let (assembly, source) = self.cohort.select(self.matrix, kind, role)?;
        let physical = self.physical;
        let contract = self.matrix.suite;
        let result = match kind {
            Coordinate::Host(workload) => AcquisitionRound {
                workload,
                physical,
                assembly,
                source,
            }
            .measure(dir, contract, unique),
            Coordinate::Broker(workload) => MqttRound {
                workload,
                physical,
                assembly,
                source,
                peer: self.peer,
            }
            .measure(dir, contract, unique),
            Coordinate::Mapping(points) => {
                let settings = MappingRound {
                    physical,
                    assembly,
                    source,
                    points,
                };
                let broker = broker.context("Missing independent Kafka owner")?;
                let mut sample =
                    broker.topics(physical.run, |topics| settings.measure(dir, topics, false))?;
                windows::reduce(&mut sample)?;
                sample["cargo_events_sha256"] = assembly.proof()?["events_sha256"].clone();
                sample["products"] = assembly.hashes()?;
                Ok(sample)
            }
        }
        .with_context(|| format!("{} {} {}", contract.name(), kind.label(), role.name()))?;
        self.physical.run.check_active()?;
        Ok(result)
    }

    fn paired(
        &self,
        dir: &Path,
        kind: Coordinate,
        broker: Option<&Session<'_>>,
        unique: &mut TraceSet,
    ) -> AnyhowResult<Value> {
        let zero = matches!(kind, Coordinate::Host(Host::Zero(_)));
        let mut rows = Vec::new();
        for pair in 1..=PAIRS {
            let order = Role::order(pair);
            let mut records = json!({});
            for role in order {
                let folder = dir.join(format!("{pair}-{}", role.name()));
                records[role.name()] = self
                    .sample(kind, role, &folder, broker, unique)
                    .with_context(|| format!("{} pair {pair}", kind.label()))?;
            }
            let failed = zero && records["baseline"]["state"] == "FAILED";
            let mut row = json!({"pair":pair,"order":order});
            row[if zero { "measured" } else { "results" }] = records;
            rows.push(row);
            if failed {
                break;
            }
        }
        let mut result = self.compare(kind, Value::Array(rows))?;
        if let Coordinate::Host(Host::Zero(points)) = kind {
            let books = self.physical.batch.channels(kind.input()?)?;
            let control = self.matrix.zero.select(u64::from(points))?;
            result["workbook_sha256"] =
                json!(books.iter().map(|b| &b["sha256"]).collect::<Vec<_>>());
            result["baseline_role"] = json!(control.name());
            result["baseline_observed_source_sha256"] = json!(control.overlay().hash());
            result["complete"] = json!(result["comparison"]["meets_minimum_throughput"] == true);
            if self.matrix.zero.guarded(u64::from(points)) {
                let decision = pairs::lifecycle(
                    &json!({"scale":result,"method":self.matrix.zero.header()?["baseline_method"],"policy":self.matrix.policy["comparison"]}),
                )?;
                result["complete"] = json!(decision["combined"] == true);
                result["original_rate_guard"] = decision["original_rate_guard"].clone();
            }
            if result["comparison"]["meets_ingress_p99_target"] == false {
                result["latency_deviation"] = json!({"target_percent":110,"observed_ratio":result["comparison"]["ingress_p99_ratio"],
                    "delta_ns":result["comparison"]["ingress_p99_delta_ns"],"status":"target_exceeded"});
            }
        }
        Ok(result)
    }

    fn compare(&self, kind: Coordinate, observations: Value) -> AnyhowResult<Value> {
        let rows = observations
            .as_array()
            .context("No measurements for comparison")?;
        let verdict = pairs::compare(
            self.physical.root,
            kind.into(),
            &self.matrix.policy["comparison"],
            rows,
        )?;
        let mut row = verdict.publish(observations)?;
        add(&mut row, kind.describe())?;
        Ok(row)
    }

    pub(super) fn complete_replacement(&self, dir: &Path, shape: Shape) -> AnyhowResult<Value> {
        ensure!(
            resume::lifecycle_fault(self.matrix.suite, shape),
            "Not a registered continuation"
        );
        fs::create_dir(dir)?;
        self.change_rounds(dir, shape, &mut Sequence::default())
    }

    fn change_rounds(
        &self,
        dir: &Path,
        shape: Shape,
        sequence: &mut Sequence,
    ) -> AnyhowResult<Value> {
        let item = Coordinate::Broker(Broker::Dirty(shape));
        let suite = self.matrix.suite;
        let Some(overlay) = self.matrix.overlay(item)? else {
            let mut samples = Vec::new();
            for n in 1..=PAIRS {
                let record = self.sample(
                    item,
                    Role::Candidate,
                    &dir.join(format!("{n}-candidate")),
                    None,
                    &mut sequence.sources,
                )?;
                samples.push(
                    json!({"round":n,"order":[Role::Candidate],"results":{"candidate":record}}),
                );
            }
            let mut row = pairs::limited(suite, shape, &samples, self.matrix.limited(shape)?)?;
            row["candidate_rounds"] = Value::Array(samples);
            add(&mut row, item.describe())?;
            return Ok(row);
        };
        let Overlay::Dirty(variant) = overlay else {
            anyhow::bail!("Incorrect frozen variant")
        };
        let mut result =
            attempts::collect(suite, shape, &mut sequence.replacements, None, |ticket| {
                self.sample(
                    item,
                    ticket.role,
                    &dir.join(ticket.name()),
                    None,
                    &mut sequence.sources,
                )
            })?;
        let mut summary = self.compare(item, result["pairs"].take())?;
        summary["baseline_variant"] = json!(variant.name());
        for condition in [Admission::Collector, Admission::Silence] {
            if let Some(value) = result.get_mut(condition.field()) {
                summary[condition.field()] = value.take();
            }
        }
        Ok(summary)
    }

    fn group(
        &self,
        group: Group,
        base: &Path,
        sequence: &mut Sequence,
        broker: Option<&Session<'_>>,
    ) -> AnyhowResult<Value> {
        let mut report = self.cohort.header(self.matrix, group)?;
        let mut rows = Vec::new();
        for kind in self.matrix.coordinates(group)? {
            let dir = base.join(kind.label());
            fs::create_dir(&dir)?;
            let row = match kind {
                Coordinate::Broker(Broker::Dirty(shape)) => {
                    self.change_rounds(&dir, shape, sequence)?
                }
                _ => {
                    let mut selected = self.paired(&dir, kind, broker, &mut sequence.sources)?;
                    if matches!(kind, Coordinate::Host(Host::Zero(10_000)))
                        && shutdown::eligible(self.matrix.suite, 10_000, &selected)
                    {
                        let fresh = dir.join("replacement");
                        fs::create_dir(&fresh)?;
                        let mut replacement =
                            self.paired(&fresh, kind, broker, &mut sequence.sources)?;
                        replacement["rejected_reference_shutdown"] =
                            shutdown::review(self.matrix.suite, &selected, &replacement)?;
                        selected = replacement;
                    }
                    selected
                }
            };
            eprintln!(
                "{} {} measured with coverage {}",
                self.matrix.suite.name(),
                kind.label(),
                row["complete"]
            );
            rows.push(row);
        }
        if let Some(key) = group.name() {
            report["complete"] = json!(rows.iter().all(|r| r["complete"] == true));
            report[key] = Value::Array(rows);
        } else {
            ensure!(rows.len() == 1, "Unexpected single-workload summary");
            add(&mut report, rows.pop().context("Missing host measurement")?)?;
        }
        Ok(report)
    }

    /// Topic names and offsets are newly selected for each mapping side of each comparison.
    pub(super) fn observe(&self, base: &Path) -> AnyhowResult<Value> {
        let mut samples = json!({});
        let mut sequence = Sequence::default();
        for &group in self.matrix.suite.groups() {
            self.physical.run.check_active()?;
            let work = base.join(group.key());
            fs::create_dir(&work)?;
            let mut collect =
                |broker: Option<&Session<'_>>| self.group(group, &work, &mut sequence, broker);
            let result = if group == Group::Mapping {
                partitions::mapped(&work, self.peer, self.physical.run, |session| {
                    collect(Some(session))
                })
            } else {
                collect(None)
            };
            let measured = result.with_context(|| {
                format!("Read {} original {}", self.matrix.suite.name(), group.key())
            })?;
            let path = work.join("comparison.json");
            receipts::terminal(&path, &measured)?;
            let record: Value = evidence::read_json(&path)?;
            ensure!(
                record == measured,
                "Changed measurement record {}",
                group.key()
            );
            samples[group.key()] = record;
        }
        Ok(samples)
    }
}
