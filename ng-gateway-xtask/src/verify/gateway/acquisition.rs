//! Execute the non-broker collection workloads and replay the original host evidence.
use super::{
    admission::Counters,
    assembly::Assembly,
    ingress::TraceSet,
    matrix::Coordinate,
    monitor, native,
    preparation::round,
    samples::{self, Inventory, Resources},
    shutdown, snapshot,
    trials::{self, count, Physical},
    windows,
    workbook::Input,
    Role, Window,
};
use crate::verify::{
    abi::digest,
    terminal::{ProcessFacts, TerminalState},
    Comparison,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, path::Path, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Workload {
    Zero(u32),
    Native,
    Preparation,
    Snapshot,
    Monitor(usize),
}

impl Workload {
    pub(super) fn scope(self) -> &'static str {
        match self {
            Self::Zero(_) => "zero_rule",
            Self::Native => "native_abi",
            Self::Preparation => "collection_prepare",
            Self::Monitor(_) => "websocket",
            Self::Snapshot => "snapshot",
        }
    }

    pub(super) fn input(self) -> AnyhowResult<(Input, u32)> {
        Ok(match self {
            Self::Zero(points @ (1000 | 10000 | 100000)) => (Input::Dense { points }, points),
            Self::Native | Self::Preparation => (Input::Dense { points: 1000 }, 1000),
            Self::Snapshot => (Input::Snapshot {}, 100),
            Self::Monitor(0 | 1 | 32 | 128) => (Input::NamedSingle {}, 1),
            _ => anyhow::bail!("Undeclared Gateway input"),
        })
    }

    fn timeout(self) -> Duration {
        Duration::from_secs(match self {
            Self::Zero(_) | Self::Native => 180,
            Self::Snapshot => 200,
            Self::Preparation => 220,
            Self::Monitor(_) => 210,
        })
    }

    fn selection(self, plan: &mut Value, role: Role, window: Window) {
        match self {
            Self::Zero(_) => plan["observation"] = json!(window),
            Self::Native => {
                plan["observation"] = json!(window);
                plan["native_abi"] = json!(true);
            }
            Self::Preparation => {
                let mut observation = json!(window);
                if role == Role::Candidate {
                    observation["image_allocations"] = json!(true);
                    observation["persistent_plan"] = json!(true);
                }
                plan["preparation"] = observation;
            }
            Self::Monitor(subscribers) => {
                let mut monitor = json!(window);
                monitor["subscribers"] = json!(subscribers);
                plan["monitor"] = monitor;
            }
            Self::Snapshot => plan["snapshot"] = json!(window),
        }
    }
}

pub(super) struct Round<'a> {
    pub(super) workload: Workload,
    pub(super) physical: &'a Physical<'a>,
    pub(super) assembly: &'a Assembly,
    pub(super) source: &'a str,
}

fn hashes(out: &Path, report: &Value, files: &[(&str, &str)]) -> AnyhowResult<()> {
    for &(key, name) in files {
        let path = out.join(name);
        ensure!(
            path.canonicalize()? == path && path.is_file() && digest(&path)? == report[key],
            "Changed measurement trace {name}"
        );
    }
    Ok(())
}

fn readers(channel: &Value) -> AnyhowResult<[u64; 2]> {
    let mut devices = BTreeMap::new();
    for item in channel["roster"]
        .as_array()
        .context("Missing original reader roster")?
    {
        let name = item["name"].as_str().context("Unnamed original reader")?;
        ensure!(
            devices.insert(name, count(&item["id"])?).is_none(),
            "Repeated snapshot device"
        );
    }
    ensure!(devices.len() == 2, "Wrong snapshot reader topology");
    Ok([
        *devices
            .get("snapshot-first")
            .context("Missing first snapshot reader")?,
        *devices
            .get("snapshot-second")
            .context("Missing second snapshot reader")?,
    ])
}

impl Round<'_> {
    fn schedule(&self) -> AnyhowResult<Value> {
        let (input, points) = self.workload.input()?;
        let mut plan = self
            .physical
            .schedule(self.assembly, self.source, input, points)?;
        self.workload
            .selection(&mut plan, self.assembly.role, self.physical.window);
        Ok(plan)
    }

    pub(super) fn measure(
        &self,
        dir: &Path,
        suite: Comparison,
        seen: &mut TraceSet,
    ) -> AnyhowResult<Value> {
        let plan = self.schedule()?;
        fs::create_dir(dir)?;
        let spec = self.physical.command(dir, &plan, self.workload.timeout())?;
        let result = spec.run(self.physical.run, &dir.join("actor"), &[])?;
        self.physical.persist(dir, &result)?;
        self.physical.run.check_active()?;
        ensure!(
            plan == self.schedule()?,
            "Changed collection workload selection"
        );
        if let Err(failed) = result.require_success() {
            if self.workload == Workload::Zero(10000)
                && self.assembly.role == Role::Baseline
                && suite != Comparison::Lifecycle
                && result.state == TerminalState::Failed
            {
                return shutdown::authenticate(self.physical.root, dir, &plan)
                    .with_context(|| format!("Original collection failure: {failed:#}"));
            }
            return Err(failed);
        }
        self.physical.verify(dir, &plan, &result)?;
        self.replay(dir, seen)
    }

    pub(super) fn replay(&self, dir: &Path, seen: &mut TraceSet) -> AnyhowResult<Value> {
        let plan = self.schedule()?;
        let (state, terminal) = trials::read_terminal(self.physical.root, dir, &plan)?;
        ensure!(
            state == TerminalState::Passed,
            "Unverified host measurement"
        );
        let verified = Physical::read_output(&dir.join("output"), &plan)?;
        let mut value = self.read(dir, &plan, &verified, seen)?;
        let actor = ProcessFacts::deserialize(&terminal)?;
        value["actor"] = json!(actor);
        value["execution"] = trials::interval(dir, &terminal)?;
        value["products"] = self.assembly.hashes()?;
        value["cargo_events_sha256"] = self.assembly.proof()?["events_sha256"].clone();
        value["source_sha256"] = json!(self.source);
        windows::reduce(&mut value)?;
        Ok(value)
    }

    fn read(
        &self,
        dir: &Path,
        plan: &Value,
        report: &Value,
        seen: &mut TraceSet,
    ) -> AnyhowResult<Value> {
        let output = dir.join("output");
        let role = self.assembly.role;
        let window = self.physical.window;
        ensure!(
            report["scope"] == format!("{}_observation", self.workload.scope()),
            "Wrong observed scope"
        );
        let inventory = Inventory::read(&output, plan, report)?;
        let resources = Resources::read(&output, plan)?;
        let mut sample = match self.workload {
            Workload::Zero(_) | Workload::Native => {
                let trace = samples::ingress(&output, report, window, seen)?;
                let counters = inventory.counters(&output, Counters::Normal)?;
                let mut data = if self.workload == Workload::Native {
                    hashes(&output, report, &[("native_abi_sha256", "native-abi.tsv")])?;
                    let mut native = native::measure(
                        &output.join("native-abi.tsv"),
                        role,
                        1000,
                        window,
                        &trace.data,
                        role == Role::Candidate,
                    )?;
                    let observations = count(&native["retirements"])?;
                    let peer = &inventory.reads[0];
                    ensure!(
                        observations > 0 && peer.complete_scans >= observations,
                        "Native observations exceed independent physical coverage"
                    );
                    native["physical_coverage"] = json!({"reads":peer.reads,"complete_scans":peer.complete_scans,"physical_observations":observations});
                    native["native_abi_sha256"] = report["native_abi_sha256"].clone();
                    native["resources"] = resources.process;
                    native
                } else {
                    json!({"process":resources.process,"configuration_sha256":report["configuration_sha256"]})
                };
                data["ingress"] = trace.data;
                data["ingress_sha256"] = json!(trace.sha256);
                data["collectors"] = counters;
                data["resident_owners"] = resources.resident;
                data
            }
            Workload::Preparation => round::read(&output, report, role, &resources.process, true)?,
            Workload::Monitor(clients) => {
                let mut item = monitor::measure(&output, role, clients, window)?;
                item["resources"] = resources.process;
                item["residency"] = resources.resident;
                item["state"] = json!("PASSED");
                item["exit_code"] = json!(0);
                let binding =
                    windows::capture_sample(dir, Coordinate::Host(self.workload), role, &item)?;
                for key in [
                    "window_proof",
                    "window_sha256",
                    "observations_sha256",
                    "source_sha256",
                ] {
                    item[key] = binding[key].clone();
                }
                item
            }
            Workload::Snapshot => {
                hashes(
                    &output,
                    report,
                    &[
                        ("ingress_sha256", "ingress.tsv"),
                        ("monitor_sha256", "monitor-transport.tsv"),
                        ("publications_sha256", "snapshot-publications.tsv"),
                        ("readers_sha256", "snapshot-readers.tsv"),
                    ],
                )?;
                let selected = readers(&report["channels"][0])?;
                let mut item = snapshot::measure(&output, selected, role, window)?;
                item["resources"] = resources.process;
                item["resident"] = resources.resident;
                for key in [
                    "ingress_sha256",
                    "monitor_sha256",
                    "publications_sha256",
                    "readers_sha256",
                ] {
                    item[key] = report[key].clone();
                }
                item
            }
        };
        sample["real_modbus_reads"] = json!(inventory.reads);
        sample["state"] = json!(if matches!(self.workload, Workload::Zero(_)) {
            "OBSERVED"
        } else {
            "PASSED"
        });
        sample["exit_code"] = json!(0);
        Ok(sample)
    }
}
