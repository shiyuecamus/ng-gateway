//! Recompute an observed delivery from physical logs and the installed actor's own counters.
use super::{inspect, Ready, Round, Workload};
use crate::verify::{
    abi::digest,
    evidence::read_json,
    gateway::{
        admission::{self, Counters},
        attempts::Admission,
        delivery, dirty,
        ingress::TraceSet,
        queues::Queues,
        reference::{Shape, NATIVE_WAIT_SOURCE, OBSERVED},
        samples::{self, Inventory, Resources},
        trials::{self, Physical},
        windows, Role, Window,
    },
    terminal::ProcessFacts,
    Comparison,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

impl Round<'_> {
    pub(in crate::verify::gateway) fn measure(
        &self,
        dir: &Path,
        suite: Comparison,
        seen: &mut TraceSet,
    ) -> AnyhowResult<Value> {
        let observation = self.run(dir)?;
        if observation.actor.state == crate::verify::terminal::TerminalState::Passed {
            self.physical
                .verify(dir, &observation.plan, &observation.actor)?;
        }
        self.evaluate(dir, suite, &observation.plan, observation.broker, seen)
    }

    pub(in crate::verify::gateway) fn replay(
        &self,
        dir: &Path,
        suite: Comparison,
        original: &Value,
        seen: &mut TraceSet,
    ) -> AnyhowResult<Value> {
        let ready: Ready = read_json(&dir.join("relay-ready.json"))?;
        let port = u16::deserialize(&original["mqtt"]["server"]["port"])?;
        self.workload
            .check(&ready, port, ready.pid, &super::prefix(dir))?;
        ensure!(
            read_json::<Ready>(&dir.join("broker/ready.json"))? == ready,
            "Changed physical relay listener"
        );
        let plan = self.schedule(dir, &ready)?;
        let server = &original["mqtt"]["server"];
        let terminal = trials::read_terminal(self.physical.root, dir, &plan)?;
        let relay = read_json(&dir.join("relay-terminal.json"))?;
        let subscriber = read_json(&dir.join("subscriber-terminal.json"))?;
        let observed = inspect(
            dir,
            &ready,
            &relay,
            &subscriber,
            &terminal,
            self.peer,
            server,
        )?;
        self.evaluate(
            dir,
            suite,
            &plan,
            json!({"server":server,"observation":observed}),
            seen,
        )
    }

    fn evaluate(
        &self,
        dir: &Path,
        suite: Comparison,
        plan: &Value,
        broker: Value,
        seen: &mut TraceSet,
    ) -> AnyhowResult<Value> {
        let terminal = trials::read_terminal(self.physical.root, dir, plan)?;
        let mut sample = if terminal["state"] == "PASSED" {
            let report = Physical::read_output(&dir.join("output"), plan)?;
            self.workload
                .sample(dir, suite, plan, &report, self.physical.window, seen)?
        } else {
            let Workload::Dirty(shape) = self.workload else {
                anyhow::bail!("Original delivery actor failed: {}", terminal["error"])
            };
            silence(dir, suite, shape, plan)
                .with_context(|| format!("Gateway failure: {}", terminal["error"]))?
        };
        let proof = self.assembly.proof()?;
        sample["products"] = self.assembly.hashes()?;
        sample["source_sha256"] = json!(self.source);
        sample["cargo_events_sha256"] = proof["events_sha256"].clone();
        sample["execution"] = trials::interval(dir, &terminal)?;
        sample["actor"] = json!(ProcessFacts::deserialize(&terminal)?);
        sample["mqtt"] = broker;
        if sample["state"] == "PASSED" {
            self.workload.check_traffic(&sample)?;
        }
        windows::reduce(&mut sample)?;
        Ok(sample)
    }
}

fn silence(dir: &Path, suite: Comparison, shape: Shape, plan: &Value) -> AnyhowResult<Value> {
    ensure!(
        plan["role"] == "baseline"
            && plan["source_sha256"] == NATIVE_WAIT_SOURCE
            && Admission::for_shape(suite, shape) == Some(Admission::Silence)
            && plan["channels"].as_array().is_some_and(|r| r.len() == 1)
            && plan["points"] == shape.points,
        "Ineligible baseline loss"
    );
    let output = dir.join("output");
    let channel: Value = read_json(&output.join("channel-1-applied.json"))?;
    let id = channel["id"]
        .as_u64()
        .filter(|id| *id > 0)
        .context("No applied channel")?;
    let devices = Vec::<u64>::deserialize(&channel["actual_devices"])?;
    let roster = channel["roster"]
        .as_array()
        .context("No original device roster")?;
    let actual = roster
        .iter()
        .map(|d| d["id"].as_u64().context("No device"))
        .collect::<AnyhowResult<BTreeSet<_>>>()?;
    ensure!(
        roster.len() == 10
            && devices.len() == 10
            && actual.len() == 10
            && !actual.contains(&0)
            && actual == devices.into_iter().collect()
            && channel["workbook_sha256"] == plan["channels"][0]["sha256"]
            && channel["current"]["state"] == "active"
            && trials::count(&channel["current"]["appliedRevision"])? > 0
            && channel["current"]["appliedRevision"] == channel["current"]["desiredRevision"],
        "Baseline stall lost the installed workload"
    );
    admission::collect(&output, &BTreeSet::from([id]), Counters::Silence)
}

fn collector(dir: &Path, inventory: &Inventory, counts: Value) -> AnyhowResult<Value> {
    let mut raw = BTreeMap::new();
    for &name in Admission::Collector.required() {
        let folder = if name == "ingress.tsv" {
            dir.join("output")
        } else {
            dir.into()
        };
        raw.insert(name, digest(&folder.join(name))?);
    }
    Ok(
        json!({"state":"FAILED","exit_code":0,"detail":crate::verify::gateway::resume::COLLECTOR_FAILURE,
        "collectors":counts,"real_modbus_reads":inventory.reads,
            "ingress_sha256":raw["ingress.tsv"],"broker_sha256":digest(&dir.join("broker/lane-0.jsonl"))?,
            "dirty_sha256":digest(&dir.join("output/dirty-delivery.tsv"))?,"raw_sha256":raw}),
    )
}

impl Workload {
    pub(in crate::verify::gateway) fn sample(
        self,
        dir: &Path,
        suite: Comparison,
        plan: &Value,
        report: &Value,
        window: Window,
        seen: &mut TraceSet,
    ) -> AnyhowResult<Value> {
        let out = dir.join("output");
        let inventory = Inventory::read(&out, plan, report)?;
        let samples = Resources::read(&out, plan)?;
        let input = samples::ingress(&out, report, window, seen)?;
        let queue_file = out.join("delivery-queues.json");
        let queues = Queues::open(&queue_file, self)?;
        let mut result = match self {
            Self::Dirty(shape) => {
                let role = Role::deserialize(&report["role"])?;
                ensure!(
                    report["scope"] == format!("{}_observation", shape.scope.name())
                        && report["dirty_sha256"] == digest(&out.join("dirty-delivery.tsv"))?
                        && report["dirty_queue_sha256"] == digest(&queue_file)?,
                    "Changed dirty trace or drain boundary"
                );
                let counts = match inventory.counters(&out, Counters::Normal) {
                    Err(original)
                        if role == Role::Baseline
                            && plan["source_sha256"] == OBSERVED
                            && (Admission::for_shape(suite, shape)
                                == Some(Admission::Collector)
                                || crate::verify::gateway::resume::lifecycle_fault(
                                    suite, shape,
                                )) =>
                    {
                        let fault = inventory
                            .counters(&out, Counters::CollectorFailure)
                            .with_context(|| format!("Original collector failure: {original:#}"))?;
                        return collector(dir, &inventory, fault);
                    }
                    value => value?,
                };
                let broker = dir.join("broker/lane-0.jsonl");
                let mut facts = dirty::measure(&json!({"output":out,"broker":broker,
                    "channels":report["channels"],"shape":shape,"window":window,"ingress":input.data,
                    "drained_bytes":queues.cutoff()?,"typed":role==Role::Candidate}))?;
                let completed = trials::count(&facts["acknowledged_deliveries"])?;
                facts["queues"] = json!(queues.confirm(&[completed])?);
                facts["collectors"] = counts;
                facts["resident_owners"] = samples.resident;
                facts["dirty_sha256"] = report["dirty_sha256"].clone();
                facts["broker_sha256"] = json!(digest(&broker)?);
                facts
            }
            Self::FanOut(_) | Self::SlowSink => {
                let name = if self == Self::SlowSink {
                    "slow_sink_observation"
                } else {
                    "fan_out_observation"
                };
                ensure!(
                    report["scope"] == name
                        && report["delivery_sha256"] == digest(&out.join("delivery-actor.tsv"))?
                        && report["delivery_tail_sha256"]
                            == digest(&out.join("delivery-window-tail.json"))?,
                    "Changed fan-out or tail evidence"
                );
                let device = &report["channels"][0]["actual_devices"][0];
                let mut data = delivery::measure(
                    &json!({"output":out,"broker":dir.join("broker"),
                    "device":device,"apps":queues.apps(),"window":window,"delay_ms":self.limits()?.1}),
                )?;
                let counts = Vec::<u64>::deserialize(&data["counts"])?;
                let mut facts = data["samples"].take();
                facts["queues"] = json!(queues.confirm(&counts)?);
                facts["residency"] = samples.resident;
                facts["delivery_sha256"] = report["delivery_sha256"].clone();
                facts["delivery_tail_sha256"] = report["delivery_tail_sha256"].clone();
                facts
            }
        };
        result["state"] = json!("PASSED");
        result["exit_code"] = json!(0);
        result["ingress"] = input.data;
        result["ingress_sha256"] = json!(input.sha256);
        result["real_modbus_reads"] = json!(inventory.reads);
        result["resources"] = samples.process;
        Ok(result)
    }
}
