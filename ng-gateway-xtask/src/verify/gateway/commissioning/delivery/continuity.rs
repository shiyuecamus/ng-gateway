//! Modbus FC03 provides register contents, with no source quality or time.
//! Field reads must follow the independent counter trajectory. Changes to
//! freshness carry the old value and the old receipt time, never a new counter.
use super::{
    super::oracle::quantiles,
    handoff::Subscription,
    report::{Receipt, Relay},
    Destination, Retired,
};
use crate::verify::{
    abi::digest,
    broker::routing::{self, Subject},
    evidence::{bounded_records, decode},
    execution::SUBSCRIBER_BYTES,
    gateway::queues::commissioning,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use chrono::DateTime;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Deserialize, Copy, Clone)]
#[serde(rename_all = "camelCase")]
enum Kind {
    Observation,
    Freshness,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Word<'a> {
    point_id: i32,
    point_key: &'a str,
    value: u16,
    value_type: i32,
    freshness: &'a str,
    received_time: &'a str,
    state_changed_at: &'a str,
    update_kind: Kind,
}

impl Word<'_> {
    fn check(&self, key: &str, sample: &Value, client: &Value) -> AnyhowResult<()> {
        let id = match key {
            "counter" => &client["signal"],
            "setpoint" => &client["target"],
            _ => anyhow::bail!("Unregistered station field"),
        };
        ensure!(
            *id == self.point_id
                && self.point_key == key
                && self.value_type == 4
                && sample["sourceQuality"] == json!({"validity":"unknown","raw":null,"test":null})
                && sample.get("sourceTime").is_some_and(Value::is_null)
                && sample["sourceTimeStatus"] == "notProvided"
                && matches!(sample["origin"]["configEpoch"].as_str(), Some("5" | "6"))
                && sample["origin"]["sessionEpoch"]
                    .as_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    .is_some_and(|session| session > 0),
            "Wrong source metadata on {key}"
        );
        let time = &sample["dataTime"];
        let valid = match self.update_kind {
            Kind::Observation => {
                self.freshness == "current"
                    && time["origin"] == "gatewayReceived"
                    && time["time"] == self.received_time
            }
            Kind::Freshness => {
                matches!(self.freshness, "stale" | "recovering")
                    && time["origin"] == "gatewayStateChanged"
                    && time["time"] == self.state_changed_at
            }
        };
        ensure!(
            valid && DateTime::parse_from_rfc3339(self.received_time).is_ok(),
            "Inconsistent clock or observation role on {key}"
        );
        Ok(())
    }
}

#[derive(Default)]
struct Stream {
    messages: u64,
    counters: u64,
    statuses: u64,
    setpoints: BTreeMap<u64, (u64, u64)>,
    last_counter_time: Option<String>,
    last_setpoint: Option<u16>,
    delays: Vec<u64>,
}

impl Stream {
    fn observe(&mut self, data: &str, receipt: &Receipt, client: &Value) -> AnyhowResult<()> {
        let body: Value = decode(data.as_bytes())?;
        ensure!(
            body.as_object().is_some_and(|m| m.len() == 1),
            "Unexpected telemetry device"
        );
        let groups = body["Continuity"]
            .as_array()
            .filter(|g| !g.is_empty())
            .context("Missing measured device")?;
        for group in groups {
            let fields = group["values"]
                .as_object()
                .filter(|f| !f.is_empty())
                .context("Empty device output")?;
            for (key, sample) in fields {
                let word = Word::deserialize(sample)?;
                word.check(key, sample, client)?;
                let value = u64::from(word.value);
                if matches!(word.update_kind, Kind::Freshness) {
                    if key == "counter" {
                        ensure!(
                            self.counters + value == u64::from(u16::MAX)
                                && self.last_counter_time.as_deref() == Some(word.received_time),
                            "A freshness update changed the retained counter"
                        );
                    } else {
                        ensure!(
                            self.last_setpoint == Some(word.value),
                            "A freshness update changed the retained setpoint"
                        );
                    }
                    self.statuses += 1;
                    continue;
                }
                if key == "counter" {
                    self.last_counter_time = Some(word.received_time.to_owned());
                    let sequence = u64::from(u16::MAX)
                        .checked_sub(value)
                        .context("Overflowed station word")?;
                    ensure!(
                        sequence == self.counters + 1,
                        "Counter sequence {sequence} after {}",
                        self.counters
                    );
                    self.counters = sequence;
                } else {
                    ensure!(
                        self.last_setpoint.is_none_or(|prior| prior <= word.value),
                        "Old control value returned after a newer write"
                    );
                    self.last_setpoint = Some(word.value);
                    let revision = sample["origin"]["configEpoch"]
                        .as_str()
                        .context("Missing revision")?
                        .parse::<u64>()?;
                    self.setpoints
                        .entry(value)
                        .or_insert((receipt.broker_ack_ns, revision));
                }
            }
        }
        self.messages += 1;
        self.delays.push(receipt.ack_ns - receipt.broker_ack_ns);
        Ok(())
    }
}

pub(super) fn reconcile(
    dir: &Path,
    logs: &str,
    retired: &Retired,
    setup: &Destination,
    trial: &Value,
    acquisition_end: u64,
) -> AnyhowResult<Value> {
    let client = &trial["client"];
    let apps = <[Subscription; 2]>::deserialize(&client["subscribers"])?;
    let count = retired
        .lanes
        .iter()
        .try_fold(0usize, |a, b| a.checked_add(b.records))
        .filter(|n| *n <= 2 * setup.max_lane_records)
        .context("Invalid subscriber length")?;
    let mut expected = routing::deliveries(Subject::Telemetry, logs, count)?.into_iter();
    ensure!(expected.len() == count, "Absent broker receipt");
    let mut relays = Vec::new();
    for (i, lane) in retired.lanes.iter().enumerate() {
        ensure!(
            lane.client == format!("{}-{i}", setup.client_prefix)
                && apps[i].client == lane.client
                && apps[i].port == setup.ports[i]
                && client["device"] == apps[i].device,
            "Wrong subscriber role"
        );
        relays.push(Relay::open(
            dir,
            lane,
            i,
            if i == 0 { 0 } else { 500_000_000 },
        )?);
    }
    let mut streams = [Stream::default(), Stream::default()];
    let original = dir.join("ng-audit.stdout");
    let expected_sha = trial["delivery"]["subscriber_sha256"]
        .as_str()
        .context("Missing subscriber identity")?;
    ensure!(
        digest(&original)? == expected_sha,
        "Replaced subscriber log"
    );
    bounded_records(&original, SUBSCRIBER_BYTES, 512 * 1024, |_, line| {
        let route = expected
            .next()
            .context("Extra subscriber payload")?
            .observe(decode(line.as_bytes())?)?;
        let i = retired
            .lanes
            .iter()
            .position(|a| a.client == route.client)
            .context("Foreign publisher")?;
        let record = relays[i].check(&route)?;
        streams[i].observe(&route.event.payload, &record, client)
    })?;
    ensure!(
        expected.next().is_none() && digest(&original)? == expected_sha,
        "Missing or altered observations"
    );
    let commands = client["controls"]
        .as_array()
        .context("No control evidence")?;
    let mut settings = BTreeSet::from([1]);
    for command in commands {
        ensure!(
            settings.insert(
                command["value"]
                    .as_u64()
                    .context("Missing requested value")?
            ),
            "Repeated command input"
        );
    }
    let drained = commissioning::quiescent(client, acquisition_end)?;
    let mut outputs = Vec::new();
    for (i, (stream, relay)) in streams.into_iter().zip(relays).enumerate() {
        relay.finish(stream.messages)?;
        ensure!(stream.counters>0 && trial["station"]["reads"]==stream.counters
            && stream.setpoints.keys().eq(settings.iter()) && drained[i], "Unaccounted reads, control feedback or pending work on lane {i} ({} counters, {} setpoints)",stream.counters,stream.setpoints.len());
        let feedback = commands
            .iter()
            .map(|cmd| -> AnyhowResult<u64> {
                let (at, revision) =
                    stream.setpoints[&cmd["value"].as_u64().context("Missing input")?];
                ensure!(
                    cmd["revision"] == revision,
                    "Feedback from another configuration"
                );
                at.checked_sub(cmd["started"].as_u64().context("Missing start")?)
                    .context("Feedback before operator request")
            })
            .collect::<AnyhowResult<Vec<_>>>()?;
        let delays = quantiles(stream.delays);
        ensure!(
            i == 0 || delays["max"].as_u64().is_some_and(|v| v >= 7_000_000_000),
            "Missing delayed PUBACK"
        );
        outputs.push(json!({"client":apps[i].client,"messages":stream.messages,"counter_samples":stream.counters,
            "ack_forward_delay_ns":delays,"freshness_updates":stream.statuses, "control_to_confirmed_telemetry_ns":quantiles(feedback),
            "distinct_setpoints":stream.setpoints.len(),"quiescent":drained[i]}));
    }
    Ok(json!(outputs))
}

#[cfg(test)]
mod tests {
    use super::{json, AnyhowResult, Kind, Word};
    use serde::Deserialize;

    #[test]
    fn source_quality_and_freshness_are_independent_for_a_real_fc03_word() -> AnyhowResult<()> {
        let client = json!({"signal":8,"target":9});
        let mut sample = json!({"pointId":8,"pointKey":"counter","value":65534,"valueType":4,
            "sourceQuality":{"validity":"unknown","raw":null,"test":null},
            "sourceTime":null,"sourceTimeStatus":"notProvided",
            "receivedTime":"2026-12-27T05:56:14.533037Z",
            "stateChangedAt":"2026-12-27T05:56:14.533072Z",
            "origin":{"configEpoch":"5","sessionEpoch":"1"},
            "freshness":"current","updateKind":"observation",
            "dataTime":{"origin":"gatewayReceived","time":"2026-12-27T05:56:14.533037Z"}});
        let first = Word::deserialize(&sample)?;
        first.check("counter", &sample, &client)?;
        assert!(matches!(first.update_kind, Kind::Observation));
        assert!(first.check("setpoint", &sample, &client).is_err());
        let mut changed = sample.clone();
        changed["sourceQuality"]["validity"] = json!("good");
        assert!(Word::deserialize(&changed)?
            .check("counter", &changed, &client)
            .is_err());
        sample["updateKind"] = json!("freshness");
        sample["freshness"] = json!("stale");
        assert!(Word::deserialize(&sample)?
            .check("counter", &sample, &client)
            .is_err());
        sample["dataTime"] =
            json!({"origin":"gatewayStateChanged","time":sample["stateChangedAt"]});
        let delayed = Word::deserialize(&sample)?;
        delayed.check("counter", &sample, &client)?;
        assert!(matches!(delayed.update_kind, Kind::Freshness));
        Ok(())
    }
}
