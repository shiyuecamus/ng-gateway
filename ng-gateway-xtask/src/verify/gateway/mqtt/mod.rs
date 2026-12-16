//! Reconcile the measured connection with the pinned broker and its independent subscriber.
mod round;

use super::{
    assembly::{Assembly, Product},
    queues,
    reference::{Scope, Shape},
    trials::{self, Physical},
    workbook::Input,
};
use crate::{
    build_artifacts,
    verify::{
        abi::digest,
        broker::{
            observer::{self, Reader},
            routing::{self, Event, Route, Subject},
            Broker,
        },
        evidence::{decode, read_json, records, valid_hash},
        execution::{ProcessOutcome, RunContext, ServiceExit},
        peer::Peer,
        peers::{await_file, NATIVE_BROKER},
        receipts,
        terminal::{self, ExitPolicy, ProcessFacts, TerminalState},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Write,
    ops::Range,
    path::Path,
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Workload {
    Dirty(Shape),
    FanOut(usize),
    SlowSink,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Ready {
    pid: u32,
    ports: Vec<u16>,
    broker_port: u16,
    client_prefix: String,
    slow_ack_delay_ms: u64,
    max_lane_records: usize,
    max_pending_packets: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Retirement {
    pid: u32,
    broker_port: u16,
    lanes: Vec<Lane>,
    active: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lane {
    client: String,
    connections: u32,
    records: usize,
    bytes: u64,
    sha256: String,
    wire_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    lane: usize,
    connection: u32,
    packet: u16,
    sent_ns: u64,
    broker_ack_ns: u64,
    ack_ns: u64,
    prefix: String,
    puback: String,
    payload: String,
}

impl Workload {
    pub(super) fn limits(self) -> AnyhowResult<(usize, u64, usize, usize)> {
        Ok(match self {
            Self::FanOut(n @ (1 | 4 | 16)) => (n, 0, 1024, 16),
            Self::SlowSink => (2, 500, 1024, 16),
            Self::Dirty(Shape {
                scope: Scope::SparseDirty,
                points: 1000,
                changed: 1,
            })
            | Self::Dirty(Shape {
                scope: Scope::FixedDirty,
                points: 1000 | 10000 | 100000,
                changed: 1,
            }) => (1, 0, 1024, 256),
            Self::Dirty(Shape {
                scope: Scope::FixedDirty,
                points: 1000 | 10000 | 100000,
                changed: 100,
            }) => (1, 0, 32768, 256),
            _ => anyhow::bail!("Undeclared measurement lane topology"),
        })
    }

    fn request(self) -> Value {
        match self {
            Self::Dirty(Shape {
                scope: Scope::SparseDirty,
                ..
            }) => json!({"scope":"sparse_dirty"}),
            Self::Dirty(Shape {
                scope: Scope::FixedDirty,
                changed,
                ..
            }) => json!({"scope":"fixed_dirty","changed":changed}),
            Self::FanOut(destinations) => json!({"scope":"fan_out","destinations":destinations}),
            Self::SlowSink => json!({"scope":"slow_sink"}),
        }
    }

    fn check(self, ready: &Ready, port: u16, pid: u32, prefix: &str) -> AnyhowResult<()> {
        let count = ready.ports.len();
        ensure!(
            self.limits()?
                == (
                    count,
                    ready.slow_ack_delay_ms,
                    ready.max_lane_records,
                    ready.max_pending_packets
                )
                && ready.pid == pid
                && pid > 1
                && ready.broker_port == port
                && port > 0
                && ready.client_prefix == prefix
                && !ready.ports.contains(&0)
                && !ready.ports.contains(&port)
                && ready.ports.iter().collect::<BTreeSet<_>>().len() == count,
            "MQTT observer did not bind the selected topology"
        );
        Ok(())
    }
}

pub(super) struct Round<'a> {
    pub(super) workload: Workload,
    pub(super) physical: &'a Physical<'a>,
    pub(super) assembly: &'a Assembly,
    pub(super) source: &'a str,
    pub(super) peer: &'a Peer,
}

pub(super) struct Observed {
    pub(super) plan: Value,
    pub(super) actor: ProcessOutcome,
    pub(super) broker: Value,
}

fn prefix(dir: &Path) -> String {
    format!(
        "foundation{}",
        &hex::encode(Sha256::digest(dir.as_os_str().as_encoded_bytes()))[..16]
    )
}

impl Round<'_> {
    fn schedule(&self, dir: &Path, ready: &Ready) -> AnyhowResult<Value> {
        let (input, points) = match self.workload {
            Workload::Dirty(shape) => (
                Input::Dense {
                    points: shape.points,
                },
                shape.points,
            ),
            _ => (Input::NamedSingle {}, 1),
        };
        let mut plan = self
            .physical
            .schedule(self.assembly, self.source, input, points)?;
        let (key, mut selection) = match self.workload {
            Workload::Dirty(shape) => {
                plan["observation"] = json!(self.physical.window);
                ("dirty", json!(shape))
            }
            Workload::FanOut(_) | Workload::SlowSink => {
                let mut data = self.workload.request();
                data["destinations"] = json!(ready.ports.len());
                data["slow_ack_delay_ms"] = json!(ready.slow_ack_delay_ms);
                data["warmup_seconds"] = json!(self.physical.window.warmup_seconds);
                data["measurement_seconds"] = json!(self.physical.window.measurement_seconds);
                ("fanout", data)
            }
        };
        selection["image"] = json!(self.assembly.get(Product::Thingsboard)?);
        selection["client_prefix"] = json!(ready.client_prefix);
        selection["ports"] = json!(ready.ports);
        selection["acks"] = json!(dir.join("broker"));
        plan[key] = selection;
        Ok(plan)
    }

    /// The controller must obtain the observer's real terminal even after a failed workload.
    pub(super) fn run(&self, dir: &Path) -> AnyhowResult<Observed> {
        self.workload.limits()?;
        fs::create_dir(dir)?;
        let relay = dir.join("broker");
        fs::create_dir(&relay)?;
        let run = self.physical.run;
        let broker = Broker::inspect(&dir.join("mosquitto"), NATIVE_BROKER, run)?;
        let prefix = prefix(dir);
        broker.serve(run,|session|{
            session.ready(run)?;
            let port=session.address.port();
            let request=json!({"broker_port":port,"client_prefix":prefix,"workload":self.workload.request()});
            let mut spec=self.peer.command(&relay,Duration::from_secs(230))?;
            spec.command().arg("observe-puback");
            let start=|scope:&RunContext,pid|->AnyhowResult<_>{
                let raw=await_file(scope,&relay.join("ready.json"),Duration::from_secs(5))?;
                let ready=Ready::deserialize(&raw)?;
                self.workload.check(&ready,port,pid,&prefix)?;
                receipts::terminal(&dir.join("relay-ready.json"),&raw)?;
                let plan=self.schedule(dir,&ready)?;
                let timeout=match self.workload{Workload::Dirty(_)=>180,_=>210};
                let command=self.physical.command(dir,&plan,Duration::from_secs(timeout))?;
                let actor=command.run(scope,&dir.join("actor"),&[])?;
                let stored=self.physical.persist(dir,&actor);
                Ok((actor,stored,ready,plan))
            };
            let (((actor,stored,ready,plan),service),subscriber)=observer::with_client(
                dir,session,Subject::Telemetry,Reader::Measurement,run,||
                spec.with_service(run,&dir.join("relay"),&serde_json::to_vec(&request)?,ServiceExit::Success,start))?;
            let process=serde_json::to_value(&service)?;
            let client=serde_json::to_value(&subscriber)?;
            receipts::terminal(&dir.join("relay-terminal.json"),&process)?;
            receipts::terminal(&dir.join("subscriber-terminal.json"),&client)?;
            stored?;
            if actor.state!=TerminalState::Failed {actor.require_success()?;}
            let logs=session.logs(run)?;
            let identity=session.identity(run)?;
            let monitor=dir.join("broker.log");
            let mut output=File::create_new(&monitor)?;
            Write::write_all(&mut output,logs.as_bytes())?;
            output.sync_all()?;
            ensure!(read_json::<Ready>(&relay.join("ready.json"))?==ready
                && read_json::<Ready>(&dir.join("relay-ready.json"))?==ready
                && read_json::<Value>(&dir.join("relay-terminal.json"))?==process
                && read_json::<Value>(&dir.join("subscriber-terminal.json"))?==client
                && self.schedule(dir,&ready)?==plan && read_json::<Value>(&dir.join("schedule.json"))?==plan,
                "Replaced MQTT observation or role schedule");
            let actor_terminal=trials::read_terminal(self.physical.root,dir,&plan)?;
            ensure!(actor_terminal["state"]==json!(actor.state)
                && actor_terminal["log"]==json!(actor.log) && actor_terminal["stderr"]==json!(actor.stderr),
                "Substituted actor terminal");
            let checked=inspect(dir,&ready,&process,&client,&actor_terminal,self.peer,&identity)?;
            Ok(Observed{plan,actor,broker:json!({"server":identity,"observation":checked})})
        })
    }
}

fn interval(row: &Value) -> AnyhowResult<Range<u64>> {
    let value = &row["monotonic_ns"];
    let range = value["start"]
        .as_u64()
        .context("Missing observation start")?
        ..value["end"].as_u64().context("Missing observation end")?;
    ensure!(!range.is_empty(), "Invalid observation interval");
    Ok(range)
}

fn check_process(dir: &Path, name: &str, terminal: &Value, policy: ExitPolicy) -> AnyhowResult<()> {
    ensure!(
        ProcessFacts::deserialize(terminal)?.verdict(policy)? == TerminalState::Passed
            && terminal["state"] == "PASSED",
        "Unretired or failed {name}"
    );
    for (key, ext) in [("log", "stdout"), ("stderr", "stderr")] {
        let actual = &terminal[key];
        let path = dir.join(name).with_extension(ext);
        ensure!(
            actual["path"] == json!(path)
                && path.canonicalize()? == path
                && path.is_file()
                && actual["bytes"] == path.metadata()?.len()
                && actual["sha256"] == digest(&path)?,
            "Changed MQTT process output"
        );
    }
    Ok(())
}

fn inspect(
    dir: &Path,
    ready: &Ready,
    relay: &Value,
    subscriber: &Value,
    actor: &Value,
    peer: &Peer,
    identity: &Value,
) -> AnyhowResult<Value> {
    let work = dir.join("broker");
    check_process(dir, "relay", relay, ExitPolicy::Service)?;
    check_process(dir, "ng-audit", subscriber, ExitPolicy::Command)?;
    let command = Vec::<String>::deserialize(&subscriber["argv"])?;
    let args = observer::arguments(Subject::Telemetry, Reader::Measurement);
    ensure!(
        relay["argv"] == json!([peer.verified()?, "observe-puback"])
            && relay["cwd"] == json!(work)
            && subscriber["cwd"] == json!(dir)
            && command.len() == 5 + args.len()
            && Path::new(&command[0])
                .file_name()
                .is_some_and(|n| n == "docker")
            && command[1] == "--host"
            && command[2].starts_with("unix:///")
            && command[3] == "exec"
            && identity["container"] == command[4]
            && command[5..] == args
            && identity["image"] == NATIVE_BROKER
            && identity["port"] == ready.broker_port,
        "Unrelated publisher or subscriber program"
    );
    let monitor = interval(subscriber)?;
    let service = interval(relay)?;
    let observed = interval(actor)?;
    ensure!(
        monitor.start <= service.start
            && service.start <= observed.start
            && observed.end <= service.end
            && service.end <= monitor.end,
        "Incomplete MQTT service lifetime"
    );
    let retired: Retirement = read_json(&dir.join("relay.stdout"))?;
    ensure!(
        retired.pid == ready.pid
            && retired.broker_port == ready.broker_port
            && retired.active == 0
            && retired.lanes.len() == ready.ports.len(),
        "Different MQTT observer or unretired destination"
    );
    let path = dir.join("broker.log");
    let logs = terminal::log(&path)?;
    let mut events = Vec::new();
    records(&dir.join("ng-audit.stdout"), |_, line| {
        ensure!(
            events.len() < ready.ports.len() * ready.max_lane_records,
            "Too many subscriber events"
        );
        events.push(decode::<Event>(line.as_bytes())?);
        Ok(())
    })?;
    let routes = routing::link(Subject::Telemetry, &logs, events)?;
    routing::check_order(&routes)?;
    let mut by_client = BTreeMap::<&str, Vec<&Route>>::new();
    for route in &routes {
        by_client.entry(&route.client).or_default().push(route);
    }
    for (index, lane) in retired.lanes.iter().enumerate() {
        ensure!(
            lane.client == format!("{}-{index}", ready.client_prefix)
                && lane.connections > 0
                && (1..=ready.max_lane_records).contains(&lane.records)
                && lane.bytes <= 64 * 1024 * 1024,
            "Wrong destination, connection or trace capacity"
        );
        let selected = by_client
            .remove(lane.client.as_str())
            .context("No independent MQTT subscription")?;
        let delay = if index == 1 {
            ready.slow_ack_delay_ms
        } else {
            0
        };
        lane.review(&work, index, &observed, delay, &selected)?;
    }
    ensure!(by_client.is_empty(), "Extra telemetry publisher");
    Ok(
        json!({"client_prefix":ready.client_prefix,"lanes":retired.lanes,
        "broker_log_sha256":digest(&path)?,"consumer_sha256":subscriber["log"]["sha256"],
        "observer_sha256":peer.sha256,"relay_terminal_sha256":digest(&dir.join("relay-terminal.json"))?,
        "client_terminal_sha256":digest(&dir.join("subscriber-terminal.json"))?,
        "relay":ProcessFacts::deserialize(relay)?,"subscriber":ProcessFacts::deserialize(subscriber)?}),
    )
}

impl Lane {
    /// Publisher and subscriber packet identifiers have separate owners. The independent
    /// payload is joined through Mosquitto's delivery order and never through byte counts.
    fn review(
        &self,
        base: &Path,
        lane: usize,
        period: &Range<u64>,
        delay_ms: u64,
        deliveries: &[&Route],
    ) -> AnyhowResult<()> {
        let trace = base.join(format!("lane-{lane}.jsonl"));
        ensure!(
            trace.canonicalize()? == trace
                && trace.is_file()
                && self.bytes == trace.metadata()?.len()
                && digest(&trace)? == self.sha256
                && deliveries.len() == self.records,
            "Foreign or incomplete MQTT observations"
        );
        let mut prior = BTreeMap::new();
        let mut last = BTreeMap::new();
        let mut wire = Sha256::new();
        let mut expected = deliveries.iter();
        records(&trace, |_, line| {
            let row: Record = decode(line.as_bytes())?;
            let route = expected.next().context("Unexpected MQTT relay receipt")?;
            ensure!(
                route.client == self.client
                    && route.generation == row.connection
                    && (1..=self.connections).contains(&row.connection)
                    && row.lane == lane
                    && route.publisher_mid == row.packet
                    && row.packet > 0
                    && route.event.payload == row.payload,
                "Mismatched MQTT payload, lane, connection or identifier"
            );
            ensure!(
                period.contains(&row.sent_ns)
                    && row.sent_ns <= row.broker_ack_ns
                    && period.contains(&row.ack_ns)
                    && row
                        .ack_ns
                        .checked_sub(row.broker_ack_ns)
                        .is_some_and(|d| d >= delay_ms * 1_000_000)
                    && prior
                        .insert((row.connection, row.packet), row.ack_ns)
                        .is_none_or(|t| t < row.sent_ns)
                    && last
                        .insert(row.connection, (row.sent_ns, row.ack_ns))
                        .is_none_or(|(sent, forwarded)| sent < row.sent_ns
                            && forwarded <= row.broker_ack_ns),
                "Delayed, repeated or crossed MQTT confirmation"
            );
            let prefix = hex::decode(&row.prefix)?;
            let ack = hex::decode(&row.puback)?;
            let id = row.packet.to_be_bytes();
            ensure!(
                prefix.first() == Some(&0x32)
                    && prefix.ends_with(&id)
                    && ack == [0x40, 2, id[0], id[1]],
                "Original QoS 1 MQTT frame changed"
            );
            wire.update(
                Sha256::new()
                    .chain_update(prefix)
                    .chain_update(row.payload.as_bytes())
                    .finalize(),
            );
            wire.update(ack);
            Ok(())
        })?;
        ensure!(
            expected.next().is_none()
                && hex::encode(wire.finalize()) == self.wire_sha256
                && digest(&trace)? == self.sha256,
            "Original MQTT bytes differ or receipts disappeared"
        );
        Ok(())
    }
}

impl Workload {
    pub(super) fn check_traffic(self, sample: &Value) -> AnyhowResult<()> {
        let mqtt = &sample["mqtt"];
        let session = &mqtt["server"];
        let proof = &mqtt["observation"];
        let (count, _, max_records, _) = self.limits()?;
        let lanes = Vec::<Lane>::deserialize(&proof["lanes"])?;
        let queues = sample["queues"]
            .as_array()
            .context("No original queue evidence")?;
        let prefix = proof["client_prefix"]
            .as_str()
            .context("No publisher client")?;
        ensure!(
            session["image"] == NATIVE_BROKER
                && valid_hash(&session["container"])
                && session["image_id"]
                    .as_str()
                    .and_then(|s| s.strip_prefix("sha256:"))
                    .is_some_and(build_artifacts::is_sha256)
                && session["port"]
                    .as_u64()
                    .is_some_and(|n| (1..=65535).contains(&n))
                && prefix
                    .strip_prefix("foundation")
                    .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                && [
                    "broker_log_sha256",
                    "consumer_sha256",
                    "observer_sha256",
                    "relay_terminal_sha256",
                    "client_terminal_sha256"
                ]
                .iter()
                .all(|&k| valid_hash(&proof[k]))
                && lanes.len() == count
                && queues.len() == count,
            "Changed independent MQTT service or role set"
        );
        for (status, policy) in [
            (&proof["relay"], ExitPolicy::Service),
            (&proof["subscriber"], ExitPolicy::Command),
            (&sample["actor"], ExitPolicy::Command),
        ] {
            ensure!(
                ProcessFacts::deserialize(status)?.verdict(policy)? == TerminalState::Passed,
                "Unsuccessful MQTT producer, observer or subscriber"
            );
        }
        let mut identities = BTreeSet::new();
        for (i, lane) in lanes.iter().enumerate() {
            ensure!(
                lane.client == format!("{prefix}-{i}")
                    && lane.connections > 0
                    && (1..=max_records).contains(&lane.records)
                    && (1..=64 * 1024 * 1024).contains(&lane.bytes)
                    && build_artifacts::is_sha256(&lane.sha256)
                    && identities.insert(&lane.sha256)
                    && build_artifacts::is_sha256(&lane.wire_sha256),
                "Missing MQTT destination trace"
            );
            let delivered = match self {
                Self::Dirty(_) => {
                    ensure!(
                        sample["broker_sha256"] == lane.sha256
                            && sample["broker_acks"]
                                .as_u64()
                                .zip(sample["broker_acks_after_drain"].as_u64())
                                .is_some_and(|(n, tail)| n > 0
                                    && n.checked_add(tail) == Some(lane.records as u64)),
                        "Acknowledgement cutoff differs from the original broker trace"
                    );
                    sample["acknowledged_deliveries"]
                        .as_u64()
                        .context("Missing delivery confirmation count")?
                }
                Self::FanOut(_) | Self::SlowSink => {
                    ensure!(
                        sample["destinations"]
                            .as_array()
                            .is_some_and(|v| v.len() == count)
                            && sample["destinations"][i]["lane"] == i
                            && sample["destinations"][i]["accepted"]
                                .as_u64()
                                .is_some_and(|n| n > 0 && n <= lane.records as u64),
                        "Unconfirmed destination measurement"
                    );
                    lane.records as u64
                }
            };
            queues::verify(&queues[i], delivered)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/mqtt_routes.rs"]
mod tests;
