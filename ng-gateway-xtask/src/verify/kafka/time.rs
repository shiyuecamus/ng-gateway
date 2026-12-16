//! Derive the four telemetry destinations from the verifier's allocation, not consumer claims.
use super::{valid_id, Broker, Identity};
use crate::verify::peers::{Audience, Reference};
use anyhow::{ensure, Context, Result as AnyhowResult};
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const FORMATS: [&str; 4] = ["envelope_json", "kv", "mapped_json", "timeseries_rows"];

pub(in crate::verify) struct Reading {
    pub(in crate::verify) journey: String,
    pub(in crate::verify) role: Reference,
    pub(in crate::verify) args: Vec<String>,
    pub(in crate::verify) version: Value,
    pub(in crate::verify) payload: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lifecycle {
    identity: Identity,
    initial_start: String,
    final_start: String,
    version: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Leases {
    kafka: Lifecycle,
    pulsar: Lifecycle,
    modbus: String,
    iec104: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Phase {
    image: String,
    start: String,
    stop: String,
    exit: i32,
    restart: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Recovery {
    run: String,
    owner: String,
    journey: String,
    resumed_at: i64,
    state_changed_at: String,
    phases: BTreeMap<String, Phase>,
}

fn instant(s: &str) -> AnyhowResult<i64> {
    Ok(DateTime::parse_from_rfc3339(s)?.timestamp_millis())
}

impl Lifecycle {
    fn check(&self, broker: Broker, recoveries: &BTreeMap<String, Recovery>) -> AnyhowResult<()> {
        let identity = &self.identity;
        identity
            .selected(broker, &self.version)
            .context("Unbound time broker")?;
        let mut phases = BTreeMap::new();
        for recovery in recoveries.values() {
            let phase = recovery
                .phases
                .get(&identity.container)
                .context("No broker retirement observation")?;
            ensure!(
                phase.image == identity.image_id
                    && matches!(phase.exit, 0 | 143)
                    && DateTime::parse_from_rfc3339(&phase.start)?
                        < DateTime::parse_from_rfc3339(&phase.stop)?
                    && DateTime::parse_from_rfc3339(&phase.stop)?
                        < DateTime::parse_from_rfc3339(&phase.restart)?
                    && phases.insert(&phase.start, &phase.restart).is_none(),
                "Missing or conflicting {broker:?} interruption"
            );
        }
        let mut epoch = &self.initial_start;
        while let Some(next) = phases.remove(epoch) {
            epoch = next;
        }
        ensure!(
            phases.is_empty()
                && epoch == &self.final_start
                && self.initial_start != self.final_start,
            "Unobserved or unrelated {broker:?} restart"
        );
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Message {
    topic: String,
    body: Value,
    key: String,
    properties: BTreeMap<String, String>,
    broker_time_ms: i64,
    observed_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    headers: Option<Vec<(String, String)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    partition: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timestamp_type: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    acknowledged_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    publish_time_ms: Option<i64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Observation {
    broker: Broker,
    client_version: String,
    expected_topics: Vec<String>,
    matched_topics: Vec<String>,
    records: Vec<Message>,
}

fn sample(body: &Value) -> AnyhowResult<&Value> {
    let mut pending = vec![body];
    let mut found = None;
    while let Some(value) = pending.pop() {
        match value {
            Value::Array(array) => pending.extend(array),
            Value::Object(fields)
                if fields.contains_key("pointId") && fields.contains_key("sourceTimeStatus") =>
            {
                ensure!(
                    found.replace(value).is_none(),
                    "Time publication contains unrelated samples"
                );
            }
            Value::Object(fields) => pending.extend(fields.values()),
            _ => {}
        }
    }
    found.context("Time record without a sample")
}

impl Message {
    fn validate(&self, broker: Broker) -> AnyhowResult<()> {
        ensure!(
            !self.key.is_empty()
                && self.properties.get("device_id") == Some(&self.key)
                && self
                    .properties
                    .get("ts_origin")
                    .is_some_and(|origin| origin == "batch")
                && self.properties.get("ts_ms") == Some(&self.broker_time_ms.to_string())
                && self.broker_time_ms > 0
                && self.observed_at_ms > 0,
            "Wrong transport key, timestamp or timestamp origin"
        );
        match broker {
            Broker::Kafka => {
                let headers = self.headers.as_ref().context("Missing Kafka headers")?;
                ensure!(
                    self.partition.is_some()
                        && self.offset.is_some()
                        && self.timestamp_type == Some(0)
                        && self.message_id.is_none()
                        && self.acknowledged_message_id.is_none()
                        && self.publish_time_ms.is_none()
                        && headers.len() == self.properties.len()
                        && headers
                            .iter()
                            .map(|(k, v)| (k, v))
                            .collect::<BTreeMap<_, _>>()
                            .into_iter()
                            .eq(self.properties.iter()),
                    "Missing Kafka identity or ambiguous headers"
                );
            }
            Broker::Pulsar => ensure!(
                self.message_id
                    .as_deref()
                    .is_some_and(|id| !id.trim().is_empty())
                    && self.acknowledged_message_id == self.message_id
                    && self.publish_time_ms.is_some_and(|ms| ms > 0)
                    && self.partition.is_none()
                    && self.offset.is_none()
                    && self.timestamp_type.is_none()
                    && self.headers.is_none(),
                "Wrong Pulsar acknowledgement or publish time"
            ),
        }
        Ok(())
    }
}

/// Inspect every original transport coordinate. Preserve a full witnessed message per topic.
pub(in crate::verify) fn compact(raw: Value, args: &[String]) -> AnyhowResult<Value> {
    let freshness = args.get(2).context("Missing consumer state")?;
    let mut data: Observation = serde_json::from_value(raw)?;
    ensure!(
        (1..=512).contains(&data.records.len())
            && data.expected_topics == data.matched_topics
            && data.expected_topics.len() == FORMATS.len(),
        "Incomplete consumer observation"
    );
    let mut seen = BTreeSet::new();
    let mut witnessed = BTreeSet::new();
    let mut selected = Vec::new();
    for message in data.records {
        message.validate(data.broker)?;
        ensure!(
            data.expected_topics.contains(&message.topic)
                && seen.insert((
                    message.topic.clone(),
                    message.partition,
                    message.offset,
                    message.message_id.clone()
                )),
            "Unknown topic or repeated transport coordinate"
        );
        let body = sample(&message.body)?;
        if body["pointKey"] == "steady-value"
            && body["freshness"] == *freshness
            && witnessed.insert(message.topic.clone())
        {
            selected.push(message);
        }
    }
    ensure!(
        witnessed.iter().eq(&data.expected_topics),
        "Missing independently observed time topics"
    );
    data.records = selected;
    Ok(serde_json::to_value(data)?)
}

fn topics(broker: Broker, id: &str) -> Vec<String> {
    let prefix = match broker {
        Broker::Kafka => "",
        Broker::Pulsar => "persistent://public/default/",
    };
    FORMATS
        .iter()
        .map(|format| format!("{prefix}ng-time-{id}-{format}"))
        .collect()
}

fn field_time(sample: &Value, name: &str) -> AnyhowResult<i64> {
    instant(
        sample[name]
            .as_str()
            .with_context(|| format!("Missing clock field {name}"))?,
    )
}

fn check_data_time(
    sample: &Value,
    state: &str,
    recovery: &Recovery,
    protocol: &str,
) -> AnyhowResult<()> {
    let supplied = protocol == "iec104";
    ensure!(
        sample["pointId"].as_u64().is_some_and(|x| x > 0)
            && sample["pointKey"] == "steady-value"
            && sample["freshness"] == state
            && sample["sourceTimeStatus"].is_string()
            && sample.get("sourceTime").is_some_and(|s| if supplied {
                s.is_string()
            } else {
                s.is_null()
            }),
        "Wrong telemetry clock owner"
    );
    let (origin, time) = match (state, supplied) {
        ("stale", _) => {
            ensure!(
                sample["stateChangedAt"] == recovery.state_changed_at,
                "Unrelated stale broker publication"
            );
            ("gatewayStateChanged", field_time(sample, "stateChangedAt")?)
        }
        ("current", true) => ("source", field_time(sample, "sourceTime")?),
        ("current", false) => ("gatewayReceived", field_time(sample, "receivedTime")?),
        _ => anyhow::bail!("Unknown time scenario"),
    };
    let data = &sample["dataTime"];
    ensure!(
        data["origin"] == origin && field_time(data, "time")? == time,
        "Clock origin or timestamp mismatch"
    );
    Ok(())
}

fn check_messages(
    read: &Reading,
    broker: Broker,
    lease: &Lifecycle,
    recovery: &Recovery,
    protocol: &str,
) -> AnyhowResult<Vec<(String, String)>> {
    let data = Observation::deserialize(&read.payload)?;
    let name = match broker {
        Broker::Kafka => "kafka",
        Broker::Pulsar => "pulsar",
    };
    let expected = topics(broker, &recovery.run);
    let arguments = &read.args;
    ensure!(
        arguments.len() == 3 + expected.len()
            && arguments[0] == name
            && arguments[1] == broker.endpoint(lease.identity.host_port)
            && matches!(arguments[2].as_str(), "current" | "stale")
            && arguments[3..]
                .iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .eq(&expected)
            && data.broker == broker
            && read.version == data.client_version
            && data.expected_topics == expected
            && data.matched_topics == expected
            && data.records.len() == expected.len(),
        "Broker, client, endpoint or topics differ from launch"
    );
    let mut remaining = expected.into_iter().collect::<BTreeSet<_>>();
    let mut identities = Vec::new();
    for message in data.records {
        message.validate(broker)?;
        ensure!(
            remaining.remove(&message.topic),
            "Unexpected or repeated topic witness"
        );
        let sample = sample(&message.body)?;
        let state = &arguments[2];
        check_data_time(sample, state, recovery, protocol)?;
        if state == "stale" {
            ensure!(
                message.observed_at_ms >= recovery.resumed_at,
                "Stale sample predates recovery"
            );
        } else {
            ensure!(
                message.observed_at_ms < recovery.resumed_at,
                "Current sample after recovery"
            );
            if protocol == "iec104" {
                ensure!(
                    message.broker_time_ms > field_time(sample, "sourceTime")?,
                    "Producer substituted source time"
                );
            }
        }
        if message.topic.ends_with("-timeseries_rows") {
            ensure!(
                sample["ts_ms"] == field_time(&sample["dataTime"], "time")?,
                "Wrong time-series row"
            );
        } else if message.topic.ends_with("-mapped_json") {
            ensure!(
                message.body["mapped"]["sourceTime"] == "1999-01-01T00:00:00Z"
                    && message.body["sampleContract"] == "boot",
                "Lost mapped time control"
            );
        }
        let coordinate = match broker {
            Broker::Kafka => format!(
                "{}:{}",
                message.partition.context("Partition")?,
                message.offset.context("Offset")?
            ),
            Broker::Pulsar => message.message_id.context("Message identity")?,
        };
        identities.push((message.topic, coordinate));
    }
    Ok(identities)
}

fn check_opcua(read: &Reading, recovery: &Recovery, protocol: &str) -> AnyhowResult<()> {
    let [endpoint, namespace, path, state] = read.args.as_slice() else {
        anyhow::bail!("OPC UA probe arguments")
    };
    ensure!(
        endpoint
            .strip_prefix("opc.tcp://127.0.0.1:")
            .and_then(|v| v.strip_suffix('/'))
            .is_some_and(|p| p.parse::<u16>().is_ok_and(|n| n > 0))
            && namespace == "urn:ng:time:points"
            && path == "time-semantics-native/Clock provenance oracle/steady-value",
        "Wrong OPC UA time peer"
    );
    let ua = &read.payload;
    let data = &ua["metadata"];
    let stale = state == "stale";
    ensure!(
        data["freshness"] == *state && (state == "current" || stale) && ua["status"].is_u64(),
        "Wrong independent OPC UA sample"
    );
    let server = if stale {
        instant(&recovery.state_changed_at)?
    } else {
        field_time(data, "receivedTime")?
    };
    ensure!(
        field_time(ua, "serverTimestamp")? == server,
        "OPC UA server timestamp mismatch"
    );
    if protocol == "iec104" {
        ensure!(
            field_time(ua, "sourceTimestamp")? == field_time(data, "sourceTime")?,
            "OPC UA source timestamp mismatch"
        );
    } else {
        ensure!(
            ua.get("sourceTimestamp").is_some_and(Value::is_null)
                && data.get("sourceTime").is_some_and(Value::is_null),
            "Unexpected Modbus source clock"
        );
    }
    Ok(())
}

pub(in crate::verify) fn review(
    report: &Value,
    audience: Audience,
    readings: Vec<Reading>,
) -> AnyhowResult<()> {
    let leases = Leases::deserialize(&report["time_brokers"])?;
    let restarts =
        BTreeMap::<String, Recovery>::deserialize(&report["reference_readbacks"]["restarts"])?;
    let kafka = &leases.kafka.identity;
    let pulsar = &leases.pulsar.identity;
    ensure!(
        leases.iec104.is_some() == (audience == Audience::Browser)
            && leases.iec104.as_ref() != Some(&leases.modbus)
            && kafka.owner == pulsar.owner
            && kafka.container != pulsar.container
            && kafka.host_port != pulsar.host_port
            && kafka.image_id != pulsar.image_id
            && kafka.name != pulsar.name
            && restarts.len() == 1 + usize::from(leases.iec104.is_some()),
        "Duplicate or incomplete time peer selection"
    );
    leases.kafka.check(Broker::Kafka, &restarts)?;
    leases.pulsar.check(Broker::Pulsar, &restarts)?;
    let mut by_journey = BTreeMap::new();
    for (id, recovery) in &restarts {
        let protocol = if id == &leases.modbus {
            "modbus"
        } else {
            ensure!(
                leases.iec104.as_ref() == Some(id),
                "Unallocated reference topic"
            );
            "iec104"
        };
        let journey = &report["journeys"][&recovery.journey];
        ensure!(
            valid_id(id)
                && recovery.run == *id
                && recovery.owner == kafka.owner
                && recovery.phases.len() == 2
                && instant(&recovery.state_changed_at)? < recovery.resumed_at
                && journey["title"]
                    .as_str()
                    .is_some_and(|t| t.starts_with(&format!("native {protocol} ")))
                && by_journey
                    .insert(&recovery.journey, (recovery, protocol))
                    .is_none(),
            "Wrong restart identity or state boundary"
        );
    }
    let mut coordinates = BTreeSet::new();
    for read in readings {
        let &(recovery, protocol) = by_journey
            .get(&read.journey)
            .context("Unrelated time recovery")?;
        let (broker, lease) = match read.role {
            Reference::Kafka => (Broker::Kafka, &leases.kafka),
            Reference::Pulsar => (Broker::Pulsar, &leases.pulsar),
            Reference::OpcuaTime => {
                check_opcua(&read, recovery, protocol)?;
                continue;
            }
            _ => anyhow::bail!("Unexpected consumer"),
        };
        for point in check_messages(&read, broker, lease, recovery, protocol)? {
            ensure!(
                coordinates.insert(point),
                "Replayed transport coordinate across windows"
            );
        }
    }
    Ok(())
}
