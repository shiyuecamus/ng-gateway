//! Observe actual installed mappings across a durable route switch and recover the original Kafka payloads.
use super::{
    inspect, positive,
    scans::{RangeCut, Scans, Witness},
    ROUTES,
};
use crate::verify::{
    abi::digest,
    evidence::{read_json, valid_hash},
    gateway::{
        assembly::{Assembly, Graph, Product},
        matrix::Coordinate,
        trials::{self, count, Physical},
        windows::{self, Windows},
        workbook::{Batch, Input},
        Role, HOLDING_REGISTERS_PER_READ,
    },
    kafka::partitions::{self, Topics},
    system::{live::SystemRun, Revision},
    terminal::{ExitPolicy, ProcessFacts, TerminalState},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    thread,
    time::Duration,
};

pub(in crate::verify) const RECOVERY_POINTS: u32 = 1000;

pub(in crate::verify) fn recover(job: &SystemRun<'_>) -> AnyhowResult<Value> {
    let dir = job.work.join("mapped-latest-recovery");
    fs::create_dir(&dir)?;
    let input = Input::Dense {
        points: RECOVERY_POINTS,
    };
    let source = &job.inputs.source.identity;
    let target = job.root.join("target");
    let batch = Batch::generate(
        job.root,
        &target,
        &dir.join("workbooks"),
        &BTreeSet::from([input]),
        source["toolchain"]
            .as_str()
            .context("Missing selected compiler")?,
        job.scope,
    )?;
    let inputs = Physical::open(
        job.root,
        &batch,
        job.scope,
        &job.inputs.modbus,
        &job.inputs.validator,
    )?;
    let assembly = Assembly::capture(
        job.root,
        &target,
        &dir.join("build"),
        Graph::Mapping,
        None,
        job.scope,
    )?;
    let round = Round {
        physical: &inputs,
        assembly: &assembly,
        source: source["source_sha256"]
            .as_str()
            .context("No selected source")?,
        points: RECOVERY_POINTS,
    };
    let mut summary = partitions::mapped(&dir, &job.peer, job.scope, |broker| {
        broker.topics(job.scope, |topics| {
            round.measure(&dir.join("round"), topics, true)
        })
    })?;
    windows::reduce(&mut summary)?;
    summary["workbooks"] = batch.proof;
    summary["build"] = assembly.proof()?;
    summary["products"] = assembly.hashes()?;
    verify_recovery(&summary)?;
    Ok(summary)
}

pub(in crate::verify::gateway) struct Round<'a> {
    pub(in crate::verify::gateway) physical: &'a Physical<'a>,
    pub(in crate::verify::gateway) assembly: &'a Assembly,
    pub(in crate::verify::gateway) source: &'a str,
    pub(in crate::verify::gateway) points: u32,
}

impl Round<'_> {
    fn schedule(&self, mut mapping: Value) -> AnyhowResult<Value> {
        ensure!(
            matches!(self.points, 1 | 100 | 1000),
            "Unregistered mapped point count"
        );
        let mut data = self.physical.schedule(
            self.assembly,
            self.source,
            Input::Dense {
                points: self.points,
            },
            self.points,
        )?;
        mapping["image"] = json!(self.assembly.get(Product::Kafka)?);
        mapping["warmup_seconds"] = json!(self.physical.window.warmup_seconds);
        mapping["measurement_seconds"] = json!(self.physical.window.measurement_seconds);
        data["mapping"] = mapping;
        Ok(data)
    }

    pub(in crate::verify::gateway) fn measure(
        &self,
        dir: &Path,
        topics: &Topics<'_>,
        stall: bool,
    ) -> AnyhowResult<Value> {
        ensure!(
            !stall || (self.points == RECOVERY_POINTS && self.assembly.role == Role::Candidate),
            "A controlled broker pause is limited to system recovery"
        );
        let run = self.physical.run;
        let output = dir.join("output");
        let plan = self.schedule(topics.schedule())?;
        fs::create_dir(dir)?;
        let mut spec = self
            .physical
            .command(dir, &plan, Duration::from_secs(220))?;
        topics.bind(spec.command());
        let invoke = || spec.run(run, &dir.join("actor"), &[]);
        let (process, pause) = if stall {
            thread::scope(|scope| {
                let child = scope.spawn(invoke);
                let confirmation =
                    Witness::observe(run, topics, &output, self.points, || child.is_finished());
                let observed = child
                    .join()
                    .map_err(|_| anyhow::anyhow!("Mapping process supervisor panicked"))??;
                if let Err(e) = self.physical.record(dir, &observed) {
                    return match confirmation {
                        Ok(_) => Err(e),
                        Err(extra) => Err(e).context(format!("Broker pause: {extra:#}")),
                    };
                }
                Ok((observed, Some(confirmation?)))
            })?
        } else {
            let observed = invoke()?;
            self.physical.record(dir, &observed)?;
            (observed, None)
        };
        let offsets = topics.read(run, &output)?;
        let selected = self.schedule(topics.schedule())?;
        ensure!(selected == plan, "Physical measurement selection changed");
        let report = self.physical.verify(dir, &selected, &process)?;
        let mut sample = self.read(dir, &report, &topics.identity(), offsets, pause.as_ref())?;
        sample["process"] = json!(process.facts);
        Ok(sample)
    }

    pub(in crate::verify::gateway) fn replay(
        &self,
        dir: &Path,
        expected: &Value,
    ) -> AnyhowResult<Value> {
        let broker = &expected["broker"];
        let offsets = partitions::verify(broker, &expected["broker_image"], &expected["offsets"])?;
        let plan = self.schedule(partitions::recorded_schedule(broker)?)?;
        let (state, terminal) = trials::read_terminal(self.physical.root, dir, &plan)?;
        ensure!(
            state == TerminalState::Passed && expected.get("pause").is_none(),
            "Different mapping mode"
        );
        let report = Physical::read_output(&dir.join("output"), &plan)?;
        let mut sample = self.read(dir, &report, broker, offsets, None)?;
        let actor: ProcessFacts = serde_json::from_value(terminal)?;
        sample["process"] = json!(actor);
        windows::reduce(&mut sample)?;
        sample["cargo_events_sha256"] = self.assembly.proof()?["events_sha256"].clone();
        sample["products"] = self.assembly.hashes()?;
        Ok(sample)
    }

    fn read(
        &self,
        dir: &Path,
        report: &Value,
        broker: &Value,
        offsets: [usize; 2],
        pause: Option<&Witness>,
    ) -> AnyhowResult<Value> {
        let output = dir.join("output");
        let role = self.assembly.role;
        let read = |name: &str| read_json::<Value>(&output.join(name));
        ensure!(
            report["scope"] == "mapped_json_observation"
                && report["channels"]
                    .as_array()
                    .is_some_and(|rows| rows.len() == 1),
            "Unexpected mapped host operation"
        );
        let channel = positive(&report["channels"][0], "id")?;
        ensure!(
            read("sqlite-readback.json")?
                == json!([{"channel_id":channel,"devices":1,"points":self.points}]),
            "The installed durable topology differs from the selected mapping scale"
        );
        let revision = read("mapping-revisions.json")?;
        let revisions = &revision["revisions"];
        verify_revisions(revisions)?;
        let observations = windows::files(Coordinate::Mapping(self.points), role)?
            .into_iter()
            .map(|name| Ok((name, digest(&output.join(name))?)))
            .collect::<AnyhowResult<BTreeMap<_, _>>>()?;
        for (key, file) in [
            ("codec_sha256", "mapping-codec.tsv"),
            ("allocation_sha256", "mapping-allocations.tsv"),
            ("field_fences_sha256", "mapping-fences.json"),
        ] {
            ensure!(
                report[key] == observations[file],
                "Changed mapping observation {file}"
            );
        }
        let scans = Scans::load(&output.join("channel-1-peer.jsonl"), self.points)?;
        if let Some(witness) = pause {
            scans.verify_pause(witness)?;
        }
        let mut request = json!({"kind":"measure","points":self.points,"pid":positive(&revision,"pid")?,"app":positive(&revision,"app")?,
            "timing":output.join("mapping-codec.tsv"),"allocations":output.join("mapping-allocations.tsv"),
            "broker":{"a":output.join("broker-a.jsonl"),"b":output.join("broker-b.jsonl")},"complete_peer_scans":scans.complete});
        if role == Role::Candidate {
            ensure!(
                report["delivery_sha256"] == observations["mapping-delivery.tsv"],
                "Mapped source or destination witness changed"
            );
            request["lineage"] = json!(output.join("mapping-delivery.tsv"));
        }
        let mut sample = inspect(&request)?;
        let cuts = RangeCut::both(&read("mapping-fences.json")?)?;
        scans.final_scans(&cuts, &sample)?;
        for (route, count) in ROUTES.into_iter().zip(offsets) {
            ensure!(
                sample["observed_revisions"][route]
                    .as_array()
                    .is_some_and(|items| items.len() == count),
                "Unmatched Kafka partition offset for {route}"
            );
        }
        ensure!(
            read("mapping-drain.json")?
                == json!({"beforeSwitch":offsets[0],"final":{"a":offsets[0],"b":offsets[1]}}),
            "Independent offsets and committed mapping records disagree"
        );
        let resources = read("process-resources.json")?;
        verify_resources(&resources, &read("resident-owners.json")?)?;
        let publications = publications(role, &sample)?;
        sample["physical_coverage"] = scans.coverage(publications)?;
        sample["state"] = json!("PASSED");
        sample["exit_code"] = json!(0);
        sample["source_sha256"] = json!(self.source);
        sample["revisions"] = revisions.clone();
        sample["broker_image"] = broker["identity"]["image_id"].clone();
        sample["input_fences"] = json!(cuts);
        sample["resources"] = resources;
        sample["observations_sha256"] = json!(observations);
        sample["broker"] = broker.clone();
        sample["offsets"] = json!(offsets);
        if let Some(pause) = pause {
            sample["pause"] = json!(pause);
        }
        let proof = windows::capture_sample(dir, Coordinate::Mapping(self.points), role, &sample)?;
        let Value::Object(bindings) = proof else {
            anyhow::bail!("Missing mapping identity")
        };
        sample
            .as_object_mut()
            .context("Expected mapping record")?
            .extend(bindings);
        Ok(sample)
    }
}

pub(in crate::verify) fn verify_revisions(revisions: &Value) -> AnyhowResult<()> {
    let [before, after] = revisions
        .as_array()
        .context("Missing mapping revisions")?
        .as_slice()
    else {
        anyhow::bail!("Expected the installed mapping before and after the route switch")
    };
    let applied = |row: &Value| {
        Revision::active(
            &row["configurationState"],
            &row["desiredRevision"],
            &row["appliedRevision"],
        )
    };
    ensure!(
        applied(before)?.immediately_precedes(applied(after)?),
        "The installed Kafka application did not apply the exact next durable revision"
    );
    Ok(())
}

fn verify_resources(resources: &Value, residency: &Value) -> AnyhowResult<()> {
    let start = &resources["start"];
    let end = &resources["end"];
    ensure!(
        count(&start["monotonic_ns"])? < count(&end["monotonic_ns"])?
            && start["cpu_time_ns"]
                .as_u64()
                .zip(end["cpu_time_ns"].as_u64())
                .is_some_and(|(a, b)| a <= b),
        "Missing actual Gateway process samples"
    );
    for side in ["start", "end"] {
        for key in ["rss_bytes", "threads", "open_file_descriptors"] {
            positive(&resources[side], key)?;
        }
        let row = &residency[side];
        ensure!(
            count(&row["native"]["images"]["used"])? >= 2
                && count(&row["native"]["bytes"]["used"])? > 0,
            "Missing measured native image owner"
        );
        count(&row["retained"]["retained"]["used"])?;
    }
    Ok(())
}

/// Review the independent cutoffs and broker acknowledgements for both steady
/// and interrupted mapping. A boundary belongs to only one physical route.
pub(in crate::verify::gateway) fn verify_window(
    sample: &Value,
    points: u32,
    role: Role,
) -> AnyhowResult<()> {
    let offsets = partitions::verify(
        &sample["broker"],
        &sample["broker_image"],
        &sample["offsets"],
    )?;
    let coverage = &sample["physical_coverage"];
    let expected = match role {
        Role::Baseline => "encoder",
        Role::Candidate => "activation",
    };
    ensure!(
        sample["compilation_source"] == expected,
        "Wrong mapping compilation owner"
    );
    let observed = publications(role, sample)?;
    let cuts = RangeCut::both(&sample["input_fences"])?;
    verify_revisions(&sample["revisions"])?;
    let complete = positive(coverage, "complete_scans")?;
    let requests = u64::from(points.div_ceil(HOLDING_REGISTERS_PER_READ));
    let reads = positive(coverage, "reads")?;
    ensure!(
        valid_hash(&sample["observed_revisions_sha256"])
            && requests > 0
            && observed > 0
            && complete >= observed
            && complete
                .checked_mul(requests)
                .is_some_and(|minimum| minimum <= reads)
            && coverage["physical_observations"] == observed
            && cuts["b"].last_read as u64 == reads,
        "Insufficient physical support for mapped publications"
    );
    for (name, cut) in &cuts {
        let reserved = cut.last_read - cut.first_read + 1;
        ensure!(
            (requests..=u64::from(points)).contains(&(reserved as u64)),
            "Invalid final FC03 scan for {name}"
        );
    }
    match role {
        Role::Baseline => {
            ensure!(
                sample.get("delivery_coverage").is_none(),
                "Unrelated baseline mapping lineage"
            );
        }
        Role::Candidate => {
            let delivery = &sample["delivery_coverage"];
            ensure!(
                delivery["broker_fragments"] == offsets.iter().sum::<usize>()
                    && delivery["routes"]
                        .as_object()
                        .is_some_and(|routes| routes.len() == cuts.len()),
                "Invalid activation or broker offset"
            );
            for (name, cut) in &cuts {
                let route = &delivery["routes"][name];
                ensure!(
                    route["final_source_timestamp_ms"] == cut.confirmed_timestamp_ms
                        && route["final_points"] == points
                        && positive(route, "complete_publications")?
                            <= positive(route, "physical_publications")?,
                    "Unmatched final physical observation"
                );
            }
        }
    }
    Ok(())
}

pub(in crate::verify) fn verify_recovery(sample: &Value) -> AnyhowResult<()> {
    let proof = &sample["window_proof"];
    Windows::default().sample(
        Coordinate::Mapping(RECOVERY_POINTS),
        Role::Candidate,
        sample,
    )?;
    let build = &sample["build"];
    let operator = &sample["pause"];
    Witness::deserialize(operator)?.verify()?;
    ensure!(
        ProcessFacts::deserialize(&sample["process"])?.verdict(ExitPolicy::Command)?
            == TerminalState::Passed
            && build["role"] == Role::Candidate.name()
            && valid_hash(&build["events_sha256"])
            && valid_hash(&build["metadata_sha256"])
            && valid_hash(&build["terminal_sha256"])
            && build["terminal_sha256"] != proof["terminal_sha256"]
            && build["products"] == proof["products"]
            && sample["products"] == proof["products"]
            && ["host", "image", "kafka"]
                .iter()
                .all(|&key| valid_hash(&proof["products"][key]))
            && count(&operator["initial_broker_offset"])? <= count(&sample["offsets"][0])?
            && count(&operator["last_read"])? < count(&sample["input_fences"]["a"]["first_read"])?,
        "Unmatched broker recovery, observation or program"
    );
    Ok(())
}

fn publications(role: Role, sample: &Value) -> AnyhowResult<u64> {
    let mut total = match role {
        Role::Baseline => count(&sample["newer_retained_observations"])?,
        Role::Candidate => 0,
    };
    for key in ROUTES {
        let n = match role {
            Role::Candidate => {
                let route = &sample["delivery_coverage"]["routes"][key];
                ensure!(
                    valid_hash(&route["final_readback_sha256"])
                        && valid_hash(&route["replacement_sha256"]),
                    "Missing point recovery digests"
                );
                positive(route, "physical_publications")?
            }
            Role::Baseline => positive(&sample["physical_records"], key)?,
        };
        total = total
            .checked_add(n)
            .context("Too many physical publications")?;
    }
    Ok(total)
}
