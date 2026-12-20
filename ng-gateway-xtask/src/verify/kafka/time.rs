//! Derive the four telemetry destinations from the verifier's allocation, not consumer claims.
use super::{valid_id, Broker, Identity};
use crate::verify::peers::{Audience, Reference};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const FORMATS: [&str; 4] = ["envelope_json", "kv", "mapped_json", "timeseries_rows"];

pub(in crate::verify) struct Reading {
    pub(in crate::verify) freshness: Freshness,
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
    let freshness = Freshness::try_from(args.get(2).context("Missing consumer state")?.as_str())?;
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
            && Freshness::deserialize(&body["freshness"]).is_ok_and(|seen| seen == freshness)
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

/// These are the two independently selected time journeys, not general protocol defaults.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(in crate::verify) enum ClockSource {
    Modbus,
    Iec104TestFrame,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(try_from = "&str")]
pub(in crate::verify) enum Freshness {
    Current,
    Stale,
}

impl TryFrom<&str> for Freshness {
    type Error = AnyhowError;

    fn try_from(raw: &str) -> AnyhowResult<Self> {
        match raw {
            "current" => Ok(Self::Current),
            "stale" => Ok(Self::Stale),
            _ => anyhow::bail!("Unknown observed sample phase"),
        }
    }
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(variant_identifier, rename_all = "camelCase")]
enum Availability {
    NotProvided,
    Provided,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(variant_identifier, rename_all = "camelCase")]
enum Origin {
    Source,
    GatewayReceived,
    GatewayStateChanged,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(variant_identifier, rename_all = "camelCase")]
enum Update {
    Observation,
    Freshness,
}

#[derive(Deserialize)]
#[serde(variant_identifier, rename_all = "camelCase")]
enum Validity {
    Unknown,
    Questionable,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SinglePointQuality<'a> {
    protocol: &'a str,
    bytes: [u8; 1],
    bit_len: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Quality<'a> {
    validity: Validity,
    #[serde(deserialize_with = "Option::deserialize")]
    test: Option<bool>,
    #[serde(borrow, deserialize_with = "Option::deserialize")]
    raw: Option<SinglePointQuality<'a>>,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum Fallback {
    Unavailable { status: Availability },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stamp<'a> {
    origin: Origin,
    time: &'a str,
    #[serde(deserialize_with = "Option::deserialize")]
    fallback: Option<Fallback>,
}

/// The broker and the UA metadata property expose the same clock evidence.
/// Transport-specific fields are checked only at their respective boundaries.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SampleFields<'a> {
    freshness: Freshness,
    #[serde(borrow)]
    source_quality: Quality<'a>,
    source_time_status: Availability,
    #[serde(borrow, deserialize_with = "Option::deserialize")]
    source_time: Option<&'a str>,
    received_time: &'a str,
    state_changed_at: &'a str,
    update_kind: Update,
    #[serde(borrow)]
    data_time: Stamp<'a>,
}

/// The host stamps a semantic change on commit. An unchanged read advances
/// receipt time only. Either clock can therefore be the later current instant.
pub(in crate::verify) struct Sample<'a> {
    pub(in crate::verify) freshness: Freshness,
    pub(in crate::verify) timestamp_ms: i64,
    pub(in crate::verify) received: DateTime<FixedOffset>,
    pub(in crate::verify) changed: DateTime<FixedOffset>,
    source_time: Option<&'a str>,
    change_text: &'a str,
}

impl<'a> Sample<'a> {
    fn read(raw: &'a Value, source: ClockSource) -> AnyhowResult<Self> {
        let sample = SampleFields::deserialize(raw).with_context(|| match source {
            ClockSource::Modbus => "Invalid Modbus clock observation",
            ClockSource::Iec104TestFrame => "Invalid IEC 104 test frame observation",
        })?;
        match source {
            ClockSource::Modbus => ensure!(
                sample.source_time.is_none()
                    && sample.source_time_status == Availability::NotProvided
                    && matches!(
                        sample.source_quality,
                        Quality {
                            validity: Validity::Unknown,
                            test: None,
                            raw: None,
                        }
                    ),
                "Modbus sample invented a source clock or quality"
            ),
            // The peer clears the CP56 invalid flag but leaves the ASDU test bit set.
            ClockSource::Iec104TestFrame => ensure!(
                sample.source_time == Some("2026-06-05T03:18:01.234Z")
                    && sample.source_time_status == Availability::Provided
                    && matches!(
                        sample.source_quality,
                        Quality {
                            validity: Validity::Questionable,
                            test: Some(true),
                            raw: Some(SinglePointQuality {
                                protocol: "iec104-siq",
                                bytes: [0x01],
                                bit_len: 8,
                            }),
                        }
                    ),
                "Changed IEC 104 test indication, SIQ or source time"
            ),
        }
        let received = DateTime::parse_from_rfc3339(sample.received_time)?;
        let changed = DateTime::parse_from_rfc3339(sample.state_changed_at)?;
        let (origin, time, fallback) = match (sample.freshness, source) {
            (Freshness::Stale, _) => {
                ensure!(
                    sample.update_kind == Update::Freshness && changed > received,
                    "Unrelated stale time transition"
                );
                (Origin::GatewayStateChanged, changed, None)
            }
            (Freshness::Current, clock) => {
                ensure!(
                    sample.update_kind == Update::Observation,
                    "Wrong current update"
                );
                match clock {
                    ClockSource::Iec104TestFrame => (
                        Origin::Source,
                        DateTime::parse_from_rfc3339(
                            sample.source_time.context("Missing IEC source time")?,
                        )?,
                        None,
                    ),
                    ClockSource::Modbus => (
                        Origin::GatewayReceived,
                        received,
                        Some(Fallback::Unavailable {
                            status: Availability::NotProvided,
                        }),
                    ),
                }
            }
        };
        let data = &sample.data_time;
        ensure!(
            data.origin == origin
                && DateTime::parse_from_rfc3339(data.time)? == time
                && data.fallback == fallback,
            "Clock origin, fallback or timestamp mismatch"
        );
        Ok(Self {
            freshness: sample.freshness,
            timestamp_ms: time.timestamp_millis(),
            received,
            changed,
            source_time: sample.source_time,
            change_text: sample.state_changed_at,
        })
    }

    pub(in crate::verify) fn publication(
        raw: &'a Value,
        source: ClockSource,
    ) -> AnyhowResult<Self> {
        ensure!(
            raw["pointId"].as_u64().is_some_and(|n| n > 0)
                && raw["pointKey"] == "steady-value"
                && match source {
                    ClockSource::Modbus => raw["value"].as_u64() == Some(10),
                    ClockSource::Iec104TestFrame => raw["value"].as_bool() == Some(true),
                },
            "Wrong telemetry point or steady value"
        );
        Self::read(raw, source)
    }

    fn observed(&self, phase: Freshness, recovery: &Recovery) -> AnyhowResult<()> {
        ensure!(
            self.freshness == phase
                && match phase {
                    Freshness::Current => {
                        let disconnect = DateTime::parse_from_rfc3339(&recovery.state_changed_at)?;
                        self.received < disconnect && self.changed < disconnect
                    }
                    Freshness::Stale => self.change_text == recovery.state_changed_at,
                },
            "Clock observation belongs to a different recovery"
        );
        Ok(())
    }
}

fn check_data_time(
    sample: &Value,
    state: Freshness,
    recovery: &Recovery,
    source: ClockSource,
) -> AnyhowResult<i64> {
    let metadata = Sample::publication(sample, source)?;
    metadata.observed(state, recovery)?;
    Ok(metadata.timestamp_ms)
}

fn check_messages(
    read: &Reading,
    broker: Broker,
    lease: &Lifecycle,
    recovery: &Recovery,
    protocol: ClockSource,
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
            && Freshness::try_from(arguments[2].as_str())? == read.freshness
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
        let time = check_data_time(sample, read.freshness, recovery, protocol)?;
        if read.freshness == Freshness::Stale {
            ensure!(
                message.observed_at_ms >= recovery.resumed_at,
                "Stale sample predates recovery"
            );
        } else {
            ensure!(
                message.observed_at_ms < recovery.resumed_at,
                "Current sample after recovery"
            );
            if protocol == ClockSource::Iec104TestFrame {
                ensure!(
                    message.broker_time_ms > time,
                    "Producer substituted source time"
                );
            }
        }
        if message.topic.ends_with("-timeseries_rows") {
            ensure!(sample["ts_ms"] == time, "Wrong time-series row");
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

fn check_opcua(read: &Reading, recovery: &Recovery, protocol: ClockSource) -> AnyhowResult<()> {
    let [endpoint, namespace, path, state] = read.args.as_slice() else {
        anyhow::bail!("OPC UA probe arguments")
    };
    ensure!(
        endpoint
            .strip_prefix("opc.tcp://127.0.0.1:")
            .and_then(|v| v.strip_suffix('/'))
            .is_some_and(|p| p.parse::<u16>().is_ok_and(|n| n > 0))
            && namespace == "urn:ng:time:points"
            && path == "time-semantics-native/Clock provenance oracle/steady-value"
            && Freshness::try_from(state.as_str())? == read.freshness,
        "Wrong OPC UA time peer"
    );
    let ua = &read.payload;
    let measured = Sample::read(&ua["metadata"], protocol)?;
    measured.observed(read.freshness, recovery)?;
    // Both selected samples are Uncertain while current: Modbus has no source
    // quality and the IEC 104 indication is a test. Staleness takes precedence.
    let (server, status) = match read.freshness {
        Freshness::Stale => (measured.changed, 0x8031_0000u32), // BadNoCommunication
        Freshness::Current => (measured.received, 0x4000_0000), // Uncertain
    };
    ensure!(
        u32::deserialize(&ua["status"])? == status
            && field_time(ua, "serverTimestamp")? == server.timestamp_millis(),
        "OPC UA status or server timestamp mismatch"
    );
    match measured.source_time {
        Some(time) => ensure!(
            field_time(ua, "sourceTimestamp")? == instant(time)?,
            "OPC UA source timestamp mismatch"
        ),
        None => ensure!(
            ua.get("sourceTimestamp").is_some_and(Value::is_null),
            "Unexpected Modbus source clock"
        ),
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
        let (protocol, title) = if id == &leases.modbus {
            (ClockSource::Modbus, "native modbus ")
        } else {
            ensure!(
                leases.iec104.as_ref() == Some(id),
                "Unallocated reference topic"
            );
            (ClockSource::Iec104TestFrame, "native iec104 ")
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
                    .is_some_and(|t| t.starts_with(title))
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

#[cfg(test)]
mod tests {
    use super::{
        check_data_time, check_opcua, ClockSource, Freshness, Reading, Recovery, Reference, Sample,
    };
    use anyhow::{Context, Result as AnyhowResult};
    use serde::Deserialize;
    use serde_json::{json, Value};

    // reference_peer.c "time" mode sends M_SP_TB_1, COT 0x83 and SIQ 0x01.
    fn timed_test_point() -> Value {
        let time = "2026-06-05T03:18:01.234Z";
        json!({
            "pointId": 1, "pointKey": "steady-value", "value": true,
            "freshness": "current", "updateKind": "observation",
            "sourceTime": time, "sourceTimeStatus": "provided",
            "receivedTime": "2026-06-05T03:18:02.100Z", "stateChangedAt": "2026-06-05T03:18:02.100Z",
            "dataTime": {"origin": "source", "time": time, "fallback": null},
            "sourceQuality": {"validity": "questionable", "test": true,
                "raw": {"protocol": "iec104-siq", "bytes": [1], "bitLen": 8}}
        })
    }

    #[test]
    fn a_valid_cp56_timestamp_cannot_erase_the_asdu_test_flag() -> AnyhowResult<()> {
        let sample = timed_test_point();
        for (key, replacement) in [
            ("/sourceQuality/validity", json!("good")),
            ("/sourceQuality/validity", json!("unknown")),
            ("/sourceQuality/validity", json!({"questionable":null})),
            ("/sourceQuality/test", json!(false)),
            ("/sourceQuality/test", Value::Null),
            ("/sourceQuality/raw/protocol", json!("iec104-diq")),
            ("/sourceQuality/raw/bitLen", json!(1)),
            ("/sourceQuality/raw/bytes", json!([0])),
            ("/sourceQuality/raw/bytes", json!([1, 0])),
            ("/sourceQuality/raw/bytes", json!([129])),
            ("/sourceQuality/raw", Value::Null),
        ] {
            let mut changed = sample.clone();
            *changed.pointer_mut(key).context("Missing quality field")? = replacement;
            assert!(
                Sample::publication(&changed, ClockSource::Iec104TestFrame).is_err(),
                "{key}"
            );
        }
        Ok(())
    }

    #[test]
    fn current_clocks_are_bounded_by_disconnect_not_by_each_other() -> AnyhowResult<()> {
        let stale = "2026-06-05T03:19:05Z";
        let recovery = Recovery::deserialize(
            &json!({"run":"test","owner":"owner","journey":"clock","resumedAt":1800000000000i64,"stateChangedAt":stale,"phases":{}}),
        )?;
        let verify = |point: &Value| {
            check_data_time(
                point,
                Freshness::Current,
                &recovery,
                ClockSource::Iec104TestFrame,
            )
        };
        let mut point = timed_test_point();
        // The first semantic commit follows receipt. Later identical reads keep that commit.
        point["stateChangedAt"] = json!("2026-06-05T03:18:02.100001Z");
        let original = verify(&point)?;
        point["receivedTime"] = json!("2026-06-05T03:18:02.600Z");
        assert_eq!(verify(&point)?, original);
        for field in ["stateChangedAt", "receivedTime"] {
            for invalid in [stale, "2026-06-05T03:19:06Z", "not-a-clock"] {
                let mut replaced = point.clone();
                replaced[field] = json!(invalid);
                assert!(verify(&replaced).is_err(), "{field}: {invalid}");
            }
        }
        Ok(())
    }

    #[test]
    fn missing_source_time_cannot_impersonate_a_provided_or_stale_clock() -> AnyhowResult<()> {
        let received = "2026-06-05T03:18:02.100Z";
        let changed = "2026-06-05T03:19:05Z";
        let recovery = Recovery::deserialize(
            &json!({"run":"test","owner":"owner","journey":"clock","resumedAt":1800000000000i64,"stateChangedAt":changed,"phases":{}}),
        )?;
        let row = json!({"pointId":1,"pointKey":"steady-value","value":10,"freshness":"current","updateKind":"observation",
            "sourceTime":null,"sourceTimeStatus":"notProvided","receivedTime":received,"stateChangedAt":received,
            "sourceQuality":{"validity":"unknown","test":null,"raw":null},"dataTime":{"origin":"gatewayReceived","time":received,
            "fallback":{"kind":"unavailable","status":"notProvided"}}});
        check_data_time(&row, Freshness::Current, &recovery, ClockSource::Modbus)?;
        let mut accepted = Vec::new();
        for (field, value) in [
            ("/sourceTimeStatus", json!("provided")),
            ("/sourceTimeStatus", json!("unregistered")),
            ("/sourceQuality/validity", json!("good")),
            ("/sourceQuality/test", json!(false)),
            (
                "/sourceQuality/raw",
                json!({"protocol":"iec104-siq","bytes":[1],"bitLen":8}),
            ),
            ("/dataTime/fallback", Value::Null),
            ("/dataTime/fallback/status", json!("notBound")),
            ("/value", json!(0)),
            ("/updateKind", json!("freshness")),
        ] {
            let mut altered = row.clone();
            *altered.pointer_mut(field).context("No clock field")? = value;
            if check_data_time(&altered, Freshness::Current, &recovery, ClockSource::Modbus).is_ok()
            {
                accepted.push(field);
            }
        }
        for key in ["raw", "test"] {
            let mut missing = row.clone();
            missing["sourceQuality"]
                .as_object_mut()
                .context("Missing source quality")?
                .remove(key);
            assert!(Sample::publication(&missing, ClockSource::Modbus).is_err());
        }
        let mut ua = Reading {
            freshness: Freshness::Current,
            journey: "clock".into(),
            role: Reference::OpcuaTime,
            version: Value::Null,
            args: [
                "opc.tcp://127.0.0.1:9000/",
                "urn:ng:time:points",
                "time-semantics-native/Clock provenance oracle/steady-value",
                "current",
            ]
            .map(str::to_owned)
            .to_vec(),
            payload: json!({"metadata":row,"status":0x4000_0000,"serverTimestamp":received,"sourceTimestamp":null}),
        };
        check_opcua(&ua, &recovery, ClockSource::Modbus)?;
        ua.payload["status"] = json!(0);
        if check_opcua(&ua, &recovery, ClockSource::Modbus).is_ok() {
            accepted.push("status");
        }
        let source = "2026-06-05T03:18:01.234Z";
        let timed = timed_test_point();
        check_data_time(
            &timed,
            Freshness::Current,
            &recovery,
            ClockSource::Iec104TestFrame,
        )?;
        ua.payload["metadata"] = timed.clone();
        ua.payload["sourceTimestamp"] = json!(source);
        assert!(check_opcua(&ua, &recovery, ClockSource::Iec104TestFrame).is_err());
        ua.payload["status"] = json!(0x4000_0000);
        check_opcua(&ua, &recovery, ClockSource::Iec104TestFrame)?;
        for (clock, mut stale) in [
            (ClockSource::Iec104TestFrame, timed),
            (ClockSource::Modbus, row),
        ] {
            stale["freshness"] = json!("stale");
            stale["updateKind"] = json!("freshness");
            stale["stateChangedAt"] = json!(changed);
            stale["dataTime"] =
                json!({"time":changed,"origin":"gatewayStateChanged","fallback":null});
            check_data_time(&stale, Freshness::Stale, &recovery, clock)?;
            ua.args[3] = "stale".to_owned();
            ua.freshness = Freshness::Stale;
            ua.payload = json!({"metadata":stale,"status":0x8031_0000u32,"serverTimestamp":changed,"sourceTimestamp":stale["sourceTime"]});
            check_opcua(&ua, &recovery, clock)?;
            ua.payload["status"] = json!(0x4000_0000);
            assert!(check_opcua(&ua, &recovery, clock).is_err());
            ua.payload["status"] = json!(0x8031_0000u32);
            ua.payload["serverTimestamp"] = json!(received);
            assert!(check_opcua(&ua, &recovery, clock).is_err());
            stale["dataTime"]
                .as_object_mut()
                .context("No stamp")?
                .remove("fallback");
            assert!(check_data_time(&stale, Freshness::Stale, &recovery, clock).is_err());
        }
        assert!(
            accepted.is_empty(),
            "Accepted contradictory clocks: {accepted:?}"
        );
        Ok(())
    }
}
