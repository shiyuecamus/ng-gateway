//! Paired, private slow-subscriber trials. The registered broker, independent
//! subscriber, two native clients, host and original station have one lifetime.
mod continuity;
mod handoff;
mod report;

use super::{images::Images, oracle::Measurement, Coordinate};
use crate::verify::{
    abi::digest,
    broker::{
        observer::{self, Reader},
        routing::Subject,
        Broker,
    },
    evidence::{bounded_bytes, decode, read_json},
    execution::{RunContext, ServiceExit},
    gateway::queues::commissioning,
    peer::Peer,
    peers::{await_file, NATIVE_BROKER},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs, path::Path, time::Duration};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Destination {
    pid: u32,
    ports: [u16; 2],
    broker_port: u16,
    client_prefix: String,
    slow_ack_delay_ms: u64,
    max_lane_records: usize,
    max_pending_packets: usize,
}

impl Destination {
    pub(super) fn install(&self, dir: &Path, images: &Images<'_>) -> AnyhowResult<Value> {
        let (library, expected) = images
            .products
            .get("ng_plugin_thingsboard")
            .context("Missing MQTT plugin")?;
        let file = dir.join(library.file_name().context("No plugin filename")?);
        fs::copy(library, &file)?;
        ensure!(digest(&file)? == *expected, "Changed delivery artifact");
        Ok(self.settings(expected))
    }

    pub(super) fn settings(&self, expected: &str) -> Value {
        json!({"ports":self.ports,"client_prefix":self.client_prefix,"plugin_sha256":expected})
    }

    fn validate(&self, server: u16, pid: u32, prefix: &str) -> AnyhowResult<()> {
        ensure!(
            self.broker_port == server
                && server > 0
                && self.pid == pid
                && pid > 1
                && self.ports[0] != self.ports[1]
                && !self.ports.contains(&0)
                && !self.ports.contains(&server)
                && self.client_prefix == prefix
                && self.slow_ack_delay_ms == 500
                && self.max_lane_records == 32768
                && self.max_pending_packets == 64,
            "Inconsistent subscriber endpoints or delivery policy"
        );
        Ok(())
    }
}

enum Scenario {
    Cadence,
    Stability(Duration),
}

struct Capture<T> {
    value: T,
    start: u64,
    end: u64,
    registered: Destination,
    retired: Retired,
    logs: String,
    evidence: Value,
}

impl<T> Capture<T> {
    fn covered(&self, from: u64, until: u64) -> AnyhowResult<()> {
        ensure!(
            self.start < from && from < until && self.end >= until,
            "Service outside the observed lifetime"
        );
        Ok(())
    }
}

fn capture<T>(
    run: &RunContext,
    dir: &Path,
    peer: &Peer,
    scenario: Scenario,
    launch: impl FnOnce(&RunContext, &Destination) -> AnyhowResult<T>,
) -> AnyhowResult<Capture<T>> {
    let broker = Broker::inspect(&dir.join("mosquitto"), NATIVE_BROKER, run)?;
    let relay = dir.join("broker");
    fs::create_dir(&relay)?;
    let prefix = format!("foundation{}", &Uuid::new_v4().simple().to_string()[..16]);
    let (reader, workload, timeout) = match scenario {
        Scenario::Cadence => (
            Reader::Commissioning,
            "commissioning",
            Duration::from_secs(500),
        ),
        Scenario::Stability(timeout) => (Reader::Stability, "stability", timeout),
    };
    broker.serve(run, |session| {
        session.ready(run)?;
        let port = session.address.port();
        let mut spec = peer.command(&relay, timeout)?;
        spec.command().arg("observe-puback");
        let input = serde_json::to_vec(
            &json!({"broker_port":port,"client_prefix":prefix,"workload":{"scope":workload}}),
        )?;
        let (((value, registered), service), subscriber) =
            observer::with_client(dir, session, Subject::Telemetry, reader, run, || {
                spec.with_service(
                    run,
                    &dir.join("relay"),
                    &input,
                    ServiceExit::Success,
                    |scope, pid| {
                        let path = relay.join("ready.json");
                        await_file(scope, &path, Duration::from_secs(5))?;
                        let raw = bounded_bytes(&path, 4096)?;
                        let ready: Destination = decode(raw.as_slice())?;
                        ready.validate(port, pid, &prefix)?;
                        let facts = launch(scope, &ready)?;
                        ensure!(
                            raw == bounded_bytes(&path, 4096)?,
                            "Subscriber changed during trial"
                        );
                        Ok((facts, ready))
                    },
                )
            })?;
        service.require_success()?;
        subscriber.require_success()?;
        peer.verified()?;
        let identity = session.identity(run)?;
        let logs = session.logs(run)?;
        let retired: Retired = read_json(&dir.join("relay.stdout"))?;
        ensure!(
            subscriber.monotonic_ns.start <= service.monotonic_ns.start
                && service.monotonic_ns.end <= subscriber.monotonic_ns.end
                && retired.pid == registered.pid
                && retired.broker_port == port
                && retired.active == 0
                && identity["image"] == NATIVE_BROKER
                && identity["port"] == port,
            "Service or subscriber outside the observed lifetime"
        );
        let evidence = json!({
            "broker":identity,"subscriber":subscriber.facts,"relay":service.facts,
            "subscriber_sha256":subscriber.log.context("No subscriber log")?.sha256,
            "operator":peer.sha256,"receipts":retired
        });
        Ok(Capture {
            value,
            registered,
            retired,
            logs,
            evidence,
            start: service.monotonic_ns.start,
            end: service.monotonic_ns.end,
        })
    })
}

pub(super) fn serve(
    run: &RunContext,
    dir: &Path,
    peer: &Peer,
    config: Coordinate,
    launch: impl FnOnce(&RunContext, &Destination) -> AnyhowResult<Measurement>,
) -> AnyhowResult<Measurement> {
    let captured = capture(run, dir, peer, Scenario::Cadence, launch)?;
    let origin = captured.value.facts["client"]["origin_ns"]
        .as_u64()
        .context("Missing client clock")?;
    // The cadence registry fixes 5 s warmup, 20 s measurement, then
    // exactly 1 s for acquisition drain. No client poll defines this boundary.
    let acquisition_end = origin
        .checked_add(26_000_000_000)
        .context("Cadence deadline overflow")?;
    captured.covered(origin, acquisition_end)?;
    let mut measured = captured.value;
    let route = report::reconcile(
        dir,
        &captured.logs,
        &captured.registered,
        &captured.retired,
        &measured,
        config,
        origin..acquisition_end,
    )?;
    measured.broker = Some(route.confirmations);
    measured.facts["delivery"] = captured.evidence;
    measured.facts["delivery"]["evidence"] = route.evidence;
    Ok(measured)
}

/// Reuse the two exact MQTT roles. A single intentionally late PUBACK
/// exercises the real progress alarm independently from the cadence trials.
pub(super) fn stability(
    run: &RunContext,
    dir: &Path,
    peer: &Peer,
    window: Duration,
    launch: impl FnOnce(&RunContext, &Destination) -> AnyhowResult<Value>,
) -> AnyhowResult<Value> {
    let timeout = window
        .checked_add(Duration::from_secs(240))
        .context("Stability timeout overflow")?;
    let captured = capture(run, dir, peer, Scenario::Stability(timeout), launch)?;
    let client = &captured.value["client"];
    let start = client["start"].as_u64().context("No stability start")?;
    let end = client["end"].as_u64().context("No stability finish")?;
    let acquisition_end = start
        .checked_add(u64::try_from(window.as_nanos())?)
        .context("Stability deadline overflow")?;
    ensure!(end >= acquisition_end, "Premature stability cutoff");
    captured.covered(start, end)?;
    commissioning::verify(client, start, end)?;
    let mut result = captured.value;
    result["delivery"] = captured.evidence;
    result["delivery"]["evidence"] = continuity::reconcile(
        dir,
        &captured.logs,
        &captured.retired,
        &captured.registered,
        &result,
        acquisition_end,
    )?;
    Ok(result)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Retired {
    pid: u32,
    broker_port: u16,
    lanes: [Lane; 2],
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

/// Install both roles in a fixed order. Neither may lend samples to the other.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Role {
    Normal,
    Slow,
}
impl Role {
    const PAIR: [Self; 2] = [Self::Normal, Self::Slow];
    fn index(self) -> usize {
        match self {
            Self::Normal => 0,
            Self::Slow => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
struct Confirmed {
    samples: u64,
    messages: u64,
    correct: bool,
}

impl Confirmed {
    fn valid(self) -> bool {
        self.correct && self.samples > 0 && self.messages > 0 && self.samples >= self.messages
    }
}

#[derive(Clone, Copy)]
pub(super) struct Acks([Confirmed; 2]);

impl Acks {
    pub(super) fn complete(self) -> bool {
        self.0.into_iter().all(Confirmed::valid)
    }
}

#[derive(Serialize)]
pub(super) struct Retention {
    pub(super) valid: bool,
    scope: &'static str,
    lanes: Option<[Comparison; 2]>,
}
#[derive(Serialize)]
struct Comparison {
    role: Role,
    baseline_correct: bool,
    candidate_correct: bool,
    baseline_samples: u64,
    candidate_samples: u64,
    acknowledged_samples_ratio: Option<f64>,
    baseline_messages: u64,
    candidate_messages: u64,
    acknowledged_messages_ratio: Option<f64>,
    samples_retained: bool,
    messages_retained: bool,
}

impl Comparison {
    fn valid(&self) -> bool {
        self.baseline_correct
            && self.candidate_correct
            && self.samples_retained
            && self.messages_retained
    }
    fn compare(role: Role, a: Confirmed, b: Confirmed) -> Self {
        let ratio = |base: u64, next: u64| (base > 0).then(|| next as f64 / base as f64);
        let retained =
            |base: u64, next: u64| base > 0 && u128::from(next) * 100 >= u128::from(base) * 95;
        Self {
            role,
            baseline_correct: a.valid(),
            candidate_correct: b.valid(),
            baseline_samples: a.samples,
            candidate_samples: b.samples,
            baseline_messages: a.messages,
            candidate_messages: b.messages,
            acknowledged_samples_ratio: ratio(a.samples, b.samples),
            acknowledged_messages_ratio: ratio(a.messages, b.messages),
            samples_retained: retained(a.samples, b.samples),
            messages_retained: retained(a.messages, b.messages),
        }
    }
}

pub(super) fn retention(pair: [Option<Acks>; 2]) -> Retention {
    let lanes = match pair {
        [Some(a), Some(b)] => Some(
            Role::PAIR.map(|role| Comparison::compare(role, a.0[role.index()], b.0[role.index()])),
        ),
        _ => None,
    };
    Retention{
        valid:lanes.as_ref().is_some_and(|both|both.iter().all(Comparison::valid)),
        lanes,scope:"independent subscriber coordinates joined to steady PUBACKs; lane completeness, samples and messages evaluated separately",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn normal(samples: u64) -> Acks {
        Acks([
            Confirmed {
                samples,
                messages: 400,
                correct: true,
            },
            Confirmed {
                samples: 2120,
                messages: 40,
                correct: true,
            },
        ])
    }

    #[test]
    fn either_independent_path_can_fail_confirmation_retention() {
        let a = normal(20000);
        let mut b = normal(19000);
        b.0[1].samples = 2014;
        b.0[1].messages = 38;
        assert!(retention([Some(a), Some(b)]).valid);
        for i in 0..2 {
            let mut bad = b;
            bad.0[i].samples -= 1;
            assert!(!retention([Some(a), Some(bad)]).valid);
            let mut bad = b;
            bad.0[i].messages = if i == 0 { 379 } else { 37 };
            assert!(!retention([Some(a), Some(bad)]).valid);
            let mut bad = a;
            bad.0[i].correct = false;
            for subjects in [[a, bad], [bad, a], [bad, bad]] {
                assert!(!retention(subjects.map(Some)).valid);
            }
        }
        assert!(!retention([None, Some(a)]).valid);
        assert!(!retention([Some(a), None]).valid);
    }
}
