//! Observe actual installed mappings across a durable route switch and recover the original Kafka payloads.
use super::{
    inspect, positive,
    scans::{RangeCut, Scans, Witness},
    ROUTES,
};
use crate::verify::{
    abi::digest,
    evidence::{read_json, valid_hash, Fingerprint},
    gateway::{
        assembly::{Assembly, Graph, Product},
        matrix::Coordinate,
        observation::{Resources, Span},
        review::Build,
        trials::{self, count, Physical},
        windows::{self, Windows},
        workbook::{Batch, Input},
        Role, HOLDING_REGISTERS_PER_READ, MEASUREMENT_NS,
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
    num::NonZeroU64,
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
        let publications = publications(role, &sample, self.points, &cuts, offsets, pause)?;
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
        ensure!(
            row.as_object().is_some_and(|fields| fields.len() == 3),
            "Unexpected application revision record"
        );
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
    Resources::deserialize(resources)?.verify_span(Span::Measured(MEASUREMENT_NS))?;
    for side in ["start", "end"] {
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

/// A compact receipt still has to account for every physical publication once.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PhysicalCoverage {
    complete_scans: NonZeroU64,
    reads: NonZeroU64,
    physical_observations: NonZeroU64,
}

/// Only the measured counters and trace identities are scored. The optional
/// replacement examples are diagnostics, never a substitute for an ACK.
#[derive(Deserialize)]
struct Route<'a> {
    published_points: u64,
    broker_physical_points: u64,
    broker_retained_points: u64,
    superseded_at_source: u64,
    superseded_in_ledger: u64,
    physical_publications: NonZeroU64,
    complete_publications: NonZeroU64,
    final_points: u32,
    final_source_version: NonZeroU64,
    final_source_timestamp_ms: u64,
    #[serde(borrow, rename = "final_readback_sha256")]
    _terminal: Fingerprint<'a>,
    #[serde(borrow, rename = "replacement_sha256")]
    _replacements: Fingerprint<'a>,
}

impl Route<'_> {
    fn verify(&self, points: u32, cut: &RangeCut, stalled: bool) -> AnyhowResult<u64> {
        let published = self.physical_publications.get();
        let complete = self.complete_publications.get();
        // Every publish in a route has the same source owner. Its positive versions
        // strictly increase, but may skip. A partial publication misses at least one point.
        ensure!(
            points > 0 && complete <= published && self.final_source_version.get() >= published,
            "Impossible publication count or source version"
        );
        let width = u128::from(points);
        let minimum = u128::from(complete) * width;
        let maximum = minimum + u128::from(published - complete) * (width - 1);
        let replaced =
            u128::from(self.superseded_at_source) + u128::from(self.superseded_in_ledger);
        let delivered =
            u128::from(self.broker_physical_points) + u128::from(self.broker_retained_points);
        ensure!(
            self.final_points == points
                && self.final_source_timestamp_ms == cut.confirmed_timestamp_ms
                && u128::from(published) * width == u128::from(self.published_points)
                && (minimum..=maximum).contains(&u128::from(self.broker_physical_points))
                && (!stalled || replaced > 0)
                && delivered > 0
                && delivered + replaced == u128::from(self.published_points),
            "Incomplete or duplicated physical delivery accounting"
        );
        Ok(published)
    }
}

fn publications(
    role: Role,
    sample: &Value,
    points: u32,
    cuts: &BTreeMap<String, RangeCut>,
    offsets: [usize; 2],
    pause: Option<&Witness>,
) -> AnyhowResult<u64> {
    match role {
        Role::Baseline => {
            ensure!(
                sample["compilation_source"] == "encoder"
                    && sample.get("delivery_coverage").is_none()
                    && pause.is_none(),
                "Unexpected activation or recovery on the reference encoder"
            );
            let records = BTreeMap::<&str, NonZeroU64>::deserialize(&sample["physical_records"])?;
            ensure!(
                records.keys().copied().eq(ROUTES),
                "Unexpected encoder route"
            );
            records
                .values()
                .try_fold(count(&sample["newer_retained_observations"])?, |sum, n| {
                    sum.checked_add(n.get())
                        .context("Too many physical publications")
                })
        }
        Role::Candidate => {
            let delivery = &sample["delivery_coverage"];
            let routes = delivery["routes"]
                .as_object()
                .context("Missing named delivery routes")?;
            let fragments = usize::deserialize(&delivery["broker_fragments"])?;
            ensure!(
                sample["compilation_source"] == "activation"
                    && offsets[0].checked_add(offsets[1]) == Some(fragments)
                    && routes.len() == cuts.len(),
                "Invalid activation or broker offsets"
            );
            if let Some(witness) = pause {
                witness.verify_switch(offsets[0], &cuts["a"])?;
            }
            let mut total = 0u64;
            // The independently verified physical cuts fix the exact route inventory.
            for (route, cut) in cuts {
                let raw = routes
                    .get(route)
                    .filter(|v| v.is_object())
                    .with_context(|| format!("Missing delivery record on {route}"))?;
                let n = Route::deserialize(raw)?
                    .verify(points, cut, pause.is_some() && route == "a")
                    .with_context(|| format!("Unmatched final physical observation on {route}"))?;
                total = total
                    .checked_add(n)
                    .context("Too many physical publications")?;
            }
            Ok(total)
        }
    }
}

/// Review independent cutoffs and broker acknowledgements for steady and interrupted mapping.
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
    ensure!(
        sample["physical_coverage"].is_object() && sample.get("pause").is_none_or(Value::is_object),
        "Expected named physical coverage and pause records"
    );
    let coverage = PhysicalCoverage::deserialize(&sample["physical_coverage"])?;
    let cuts = RangeCut::both(&sample["input_fences"])?;
    let pause = sample.get("pause").map(Witness::deserialize).transpose()?;
    let observed = publications(role, sample, points, &cuts, offsets, pause.as_ref())?;
    verify_revisions(&sample["revisions"])?;
    let requests = u64::from(points.div_ceil(HOLDING_REGISTERS_PER_READ));
    let reads = coverage.reads.get();
    ensure!(
        valid_hash(&sample["observed_revisions_sha256"])
            && requests > 0
            && coverage.complete_scans.get() >= observed
            && coverage
                .complete_scans
                .get()
                .checked_mul(requests)
                .is_some_and(|minimum| minimum <= reads)
            && coverage.physical_observations.get() == observed
            && cuts["b"].last_read as u64 == reads,
        "Insufficient physical support for mapped publications"
    );
    for (name, cut) in cuts {
        let reserved = cut.last_read - cut.first_read + 1;
        ensure!(
            (requests..=u64::from(points)).contains(&(reserved as u64)),
            "Invalid final FC03 scan for {name}"
        );
    }
    Ok(())
}

pub(in crate::verify) fn verify_recovery(sample: &Value) -> AnyhowResult<()> {
    ensure!(
        sample["pause"].is_object(),
        "Missing interrupted mapping evidence"
    );
    Windows::default().sample(
        Coordinate::Mapping(RECOVERY_POINTS),
        Role::Candidate,
        sample,
    )?;
    let proof = &sample["window_proof"];
    let terminal = Fingerprint::try_from(&proof["terminal_sha256"])?;
    let mut terminals = BTreeSet::from([<&str>::from(terminal).to_owned()]);
    let build = &sample["build"];
    Build::deserialize(build)?.check(Graph::Mapping, Role::Candidate, &mut terminals)?;
    ensure!(
        ProcessFacts::projection(&sample["process"])?.verdict(ExitPolicy::Command)?
            == TerminalState::Passed
            && build["products"] == proof["products"]
            && sample["products"] == proof["products"],
        "Unmatched broker recovery, observation or program"
    );
    Ok(())
}
