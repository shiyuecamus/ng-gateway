//! Verify both sides of each delivery before counting the acknowledged samples.
//! Nothing is credited on packet length alone. Slow latest-state delivery can
//! legitimately merge generations; full host sample coverage is checked separately.
use super::{
    super::{
        oracle::{quantiles, Measurement, Sample},
        Coordinate, WIDTH,
    },
    handoff::{Accounting, Defect, Subscription, Trace},
    Acks, Confirmed, Destination, Lane, Retired, Role,
};
use crate::verify::{
    abi::digest,
    broker::routing::{self, Event, Route, Subject},
    evidence::{bounded_records, decode, records},
    execution::SUBSCRIBER_BYTES,
    gateway::queues::commissioning,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    path::{Path, PathBuf},
    vec::IntoIter,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    lane: usize,
    connection: u32,
    packet: u16,
    sent_ns: u64,
    pub(super) broker_ack_ns: u64,
    pub(super) ack_ns: u64,
    prefix: String,
    puback: String,
    payload: Body,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    sha256: String,
    bytes: usize,
}

pub(super) struct ResultSet {
    pub(super) confirmations: Acks,
    pub(super) evidence: Value,
}

struct Evaluated {
    counts: Confirmed,
    facts: Value,
}

#[derive(Serialize)]
struct Coverage {
    distinct_points: usize,
    no_ack_ioa: Vec<usize>,
    confirmations_per_point_histogram: BTreeMap<usize, usize>,
    largest_gap_per_point_ns: Value,
}

pub(super) fn reconcile(
    dir: &Path,
    logs: &str,
    setup: &Destination,
    retired: &Retired,
    captured: &Measurement,
    config: Coordinate,
    acquisition: Range<u64>,
) -> AnyhowResult<ResultSet> {
    let origin = acquisition.start;
    let events_path = dir.join("ng-audit.stdout");
    let checksum = digest(&events_path)?;
    let capacity = retired
        .lanes
        .iter()
        .try_fold(0usize, |count, lane| count.checked_add(lane.records))
        .filter(|n| *n <= 2 * setup.max_lane_records)
        .context("Exceeded subscriber event count")?;
    let mut obligations = routing::deliveries(Subject::Telemetry, logs, capacity)?.into_iter();
    ensure!(
        obligations.len() == capacity,
        "Missing acknowledged publication"
    );
    let client = &captured.facts["client"];
    let subscriptions = <[Subscription; 2]>::deserialize(&client["subscribers"])?;
    let drained = commissioning::quiescent(client, acquisition.end)?;
    let handoff = Trace::read(dir, &captured.subscribed, &subscriptions)?;
    let mut opened = Vec::new();
    for (i, lane) in retired.lanes.iter().enumerate() {
        let registered = &subscriptions[i];
        ensure!(
            setup.ports[i] == registered.port
                && lane.client == registered.client
                && lane.client == format!("{}-{i}", setup.client_prefix)
                && registered.device
                    == captured
                        .subscribed
                        .first()
                        .context("No host coordinate")?
                        .device
                && lane.connections == 1
                && (1..=setup.max_lane_records).contains(&lane.records)
                && lane.bytes <= 64 * 1024 * 1024,
            "Wrong MQTT installation, connection or trace size"
        );
        let traffic = Traffic {
            origin,
            config,
            device: &captured.subscribed,
            role: Role::PAIR[i],
            delay: if i == 0 {
                0
            } else {
                setup.slow_ack_delay_ms * 1_000_000
            },
        };
        opened.push(Inspection::open(dir, lane, traffic)?);
    }
    // Keep just the small relay watermarks and the next independently decoded
    // packet. Never retain half a million JSON samples to correlate two lanes.
    bounded_records(&events_path, SUBSCRIBER_BYTES, 512 * 1024, |_, line| {
        let ticket = obligations.next().context("Extra subscriber frame")?;
        let actual: Event = decode(line.as_bytes())?;
        let route = ticket.observe(actual)?;
        let observer = opened
            .iter_mut()
            .find(|s| s.relay.issued.client == route.client)
            .context("Unknown telemetry publisher")?;
        observer.check(route)
    })?;
    ensure!(
        obligations.next().is_none() && digest(&events_path)? == checksum,
        "Missing or altered subscriber frames"
    );
    let mut results = opened
        .into_iter()
        .zip(drained)
        .map(|(review, complete)| review.finish(&handoff, complete));
    let fast = results.next().context("Missing ordinary destination")??;
    let slow = results.next().context("Missing slow destination")??;
    ensure!(results.next().is_none(), "Unexpected delivery route");
    let confirmations = Acks([fast.counts, slow.counts]);
    let evidence = json!({
        "broker_log_sha256":hex::encode(Sha256::digest(logs.as_bytes())),
        "subscriber_sha256":checksum,"handoff_sha256":handoff.sha256,
        "handoff_format":"NGOUT003","absolute_valid":confirmations.complete(),
        "lanes":[fast.facts,slow.facts]
    });
    Ok(ResultSet {
        confirmations,
        evidence,
    })
}

struct Traffic<'a> {
    origin: u64,
    config: Coordinate,
    device: &'a [Sample],
    role: Role,
    delay: u64,
}

#[derive(Default)]
struct Observed {
    publish_ns: Vec<u64>,
    retirement: BTreeSet<usize>,
    last: BTreeMap<usize, usize>,
    confirmed: BTreeMap<usize, Vec<u64>>,
    ack_messages: u64,
    samples_per_acknowledged_message: BTreeMap<u64, u64>,
    ack_samples: u64,
    released_samples: u64,
    ack_bytes: u64,
    source_samples: u64,
    post_drain_samples: u64,
    after_steady_samples: u64,
    final_ack_ns: u64,
    at_sink: u64,
    first_to_ack: Vec<u64>,
    commit_to_send: Vec<u64>,
    relay_to_ack: Vec<u64>,
    delay: Vec<u64>,
}

impl Observed {
    fn verdict(
        &self,
        role: Role,
        proof: &Accounting,
        coverage: &Coverage,
        drained: bool,
    ) -> (Confirmed, Vec<Defect>) {
        let mut reasons = proof.defects(role);
        if self.ack_samples == 0 || self.ack_messages == 0 || self.ack_samples < self.ack_messages {
            reasons.push(Defect::NoSteadyAcknowledgement);
        }
        if !coverage.no_ack_ioa.is_empty() {
            reasons.push(Defect::PointStarvation);
        }
        if role == Role::Normal && self.post_drain_samples != 0 {
            reasons.push(Defect::NormalDrainExceeded);
        }
        if !drained {
            reasons.push(Defect::UnretiredDestination);
        }
        (
            Confirmed {
                samples: self.ack_samples,
                messages: self.ack_messages,
                correct: reasons.is_empty(),
            },
            reasons,
        )
    }

    /// Bound skew per signal independently of total throughput. A point with
    /// zero confirmations contributes the full observation span as its gap.
    fn coverage(&self, window: Range<u64>) -> AnyhowResult<Coverage> {
        let mut histogram = BTreeMap::<usize, usize>::new();
        let mut largest = Vec::with_capacity(WIDTH);
        let mut missing = Vec::new();
        let mut count = 0usize;
        for offset in 0..WIDTH {
            let receipts = self
                .confirmed
                .get(&offset)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if receipts.is_empty() {
                missing.push(offset + 1);
            }
            let mut previous = window.start;
            let mut worst = 0;
            for &at in receipts {
                ensure!(
                    window.contains(&at) && at >= previous,
                    "Unordered broker confirmation"
                );
                worst = worst.max(at - previous);
                previous = at;
            }
            largest.push(worst.max(window.end - previous));
            *histogram.entry(receipts.len()).or_default() += 1;
            count += receipts.len();
        }
        ensure!(
            count as u64 == self.ack_samples,
            "Per-point acknowledgement drift"
        );
        Ok(Coverage {
            distinct_points: WIDTH - missing.len(),
            no_ack_ioa: missing,
            confirmations_per_point_histogram: histogram,
            largest_gap_per_point_ns: quantiles(largest),
        })
    }
}

impl Traffic<'_> {
    fn window(&self) -> Range<u64> {
        self.origin + 5_000_000_000..self.origin + 25_000_000_000
    }

    fn payload(&self, receipt: &Receipt, data: &str, observed: &mut Observed) -> AnyhowResult<()> {
        let packet: Value = decode(data.as_bytes())?;
        let rows = packet["RTU_0_0"]
            .as_array()
            .context("Wrong delivery device")?;
        ensure!(
            packet.as_object().is_some_and(|o| o.len() == 1) && !rows.is_empty(),
            "Broker payload changed device scope"
        );
        let window = self.window();
        let in_window = window.contains(&receipt.broker_ack_ns);
        let mut credited = 0;
        for row in rows {
            let values = row["values"]
                .as_object()
                .filter(|v| !v.is_empty())
                .context("Empty telemetry")?;
            for (key, sample) in values {
                let number = key
                    .strip_prefix("p_0_0_")
                    .context("Unexpected device key")?
                    .parse::<usize>()?;
                ensure!(
                    (1..=WIDTH).contains(&number) && key == &format!("p_0_0_{number}"),
                    "Malformed point coordinate"
                );
                let offset = number - 1;
                // For this device the original trajectory never wraps at either registered cadence.
                let value = sample["value"]
                    .as_u64()
                    .context("Invalid scaled telemetry")?;
                let delta = value
                    .checked_sub(offset as u64)
                    .context("Impossible station scalar")?;
                ensure!(
                    delta.is_multiple_of(127) && delta / 127 < 25_000 / self.config.period_ms,
                    "Changed trajectory"
                );
                let turn = (delta / 127) as usize;
                let index = turn * WIDTH + offset;
                let target = self
                    .device
                    .get(index)
                    .context("Point outside the committed route")?;
                let stamp = DateTime::parse_from_rfc3339(
                    sample["dataTime"]["time"]
                        .as_str()
                        .context("Missing data time")?,
                )?;
                ensure!(
                    target.point > 0
                        && target.wire <= target.committed
                        && target.committed <= receipt.sent_ns
                        && sample["pointId"] == target.point
                        && sample["pointKey"] == *key
                        && sample["valueType"] == 3
                        && sample["sourceQuality"]["validity"] == "good"
                        && row["ts"] == stamp.timestamp_millis()
                        && sample["origin"]["configEpoch"] == "1"
                        && sample["origin"]["sessionEpoch"] == "1",
                    "Stale or incorrect sampled field for {key} in round {turn}: {sample}"
                );
                // Only the shutdown transition can carry the retained final
                // value with a gateway state-change timestamp. It cannot
                // contribute to a missing round, a delivery rate or a delay.
                if sample["updateKind"] == "freshness" {
                    ensure!(
                        receipt.sent_ns >= self.origin + 26_000_000_000
                            && (turn as u64 + 1) * self.config.period_ms == 25000
                            && sample["freshness"] == "recovering"
                            && sample["dataTime"]["origin"] == "gatewayStateChanged"
                            && sample["dataTime"]["time"] == sample["stateChangedAt"]
                            && sample["receivedTime"]
                                .as_str()
                                .is_some_and(|t| DateTime::parse_from_rfc3339(t)
                                    .is_ok_and(|observed| observed <= stamp))
                            && observed.retirement.insert(offset),
                        "Unexpected or repeated disconnect observation for {key}"
                    );
                    continue;
                }
                ensure!(
                    sample["freshness"] == "current"
                        && sample["updateKind"] == "observation"
                        && sample["dataTime"]["origin"] == "gatewayReceived"
                        && sample["dataTime"]["time"] == sample["receivedTime"]
                        && !observed.retirement.contains(&offset),
                    "Wrong sampled delivery state"
                );
                ensure!(
                    observed.publish_ns[index] == 0
                        && observed
                            .last
                            .insert(offset, turn)
                            .is_none_or(|prior| prior < turn),
                    "Repeated or reordered broker value at {key}/{turn}"
                );
                observed.publish_ns[index] = receipt.sent_ns;
                let offered = self.origin + turn as u64 * self.config.period_ms * 1_000_000;
                if !window.contains(&offered) {
                    continue;
                }
                observed.source_samples += 1;
                observed.final_ack_ns = observed.final_ack_ns.max(receipt.ack_ns);
                if receipt.ack_ns >= window.end {
                    observed.after_steady_samples += 1;
                    if receipt.ack_ns >= window.end + 1_000_000_000 {
                        observed.post_drain_samples += 1;
                    }
                }
                if in_window {
                    observed.ack_samples += 1;
                    observed
                        .confirmed
                        .entry(offset)
                        .or_default()
                        .push(receipt.broker_ack_ns);
                    observed
                        .first_to_ack
                        .push(receipt.broker_ack_ns - target.wire);
                    observed
                        .commit_to_send
                        .push(receipt.sent_ns - target.committed);
                    credited += 1;
                }
                if window.contains(&receipt.ack_ns) {
                    observed.released_samples += 1;
                }
            }
        }
        if credited > 0 {
            observed.ack_messages += 1;
            *observed
                .samples_per_acknowledged_message
                .entry(credited)
                .or_default() += 1;
            observed.ack_bytes += u64::try_from(data.len())?;
            observed
                .relay_to_ack
                .push(receipt.broker_ack_ns - receipt.sent_ns);
            observed.delay.push(receipt.ack_ns - receipt.broker_ack_ns);
        }
        observed.at_sink += 1;
        Ok(())
    }
}

pub(super) struct Relay<'a> {
    trace: PathBuf,
    issued: &'a Lane,
    lane: usize,
    delay: u64,
    receipts: IntoIter<Receipt>,
    prior: BTreeMap<u16, u64>,
    last: Option<(u64, u64)>,
    wire: Sha256,
}

impl<'a> Relay<'a> {
    pub(super) fn open(
        dir: &Path,
        issued: &'a Lane,
        lane: usize,
        delay: u64,
    ) -> AnyhowResult<Self> {
        let trace = dir.join("broker").join(format!("lane-{lane}.jsonl"));
        ensure!(
            trace.canonicalize()? == trace
                && trace.metadata()?.len() == issued.bytes
                && digest(&trace)? == issued.sha256,
            "Missing independent relay input"
        );
        ensure!(
            issued.records > 0 && issued.records <= 32_768 && issued.connections == 1,
            "Missing or unbounded delivery lane"
        );
        let mut receipts = Vec::with_capacity(issued.records);
        records(&trace, |_, line| {
            ensure!(
                receipts.len() < issued.records && line.len() <= 1024,
                "Oversized MQTT delivery receipt"
            );
            receipts.push(decode(line.as_bytes())?);
            Ok(())
        })?;
        ensure!(
            receipts.len() == issued.records,
            "Missing broker confirmation"
        );
        Ok(Self {
            trace,
            issued,
            lane,
            delay,
            receipts: receipts.into_iter(),
            prior: BTreeMap::new(),
            last: None,
            wire: Sha256::new(),
        })
    }

    pub(super) fn check(&mut self, route: &Route) -> AnyhowResult<Receipt> {
        let record = self.receipts.next().context("Missing MQTT relay packet")?;
        let lane = self.lane;
        let data = &route.event.payload;
        ensure!(
            record.lane == lane
                && record.connection == 1
                && route.generation == record.connection
                && record.packet == route.publisher_mid
                && record.packet > 0
                && record.payload.bytes == data.len()
                && hex::encode(Sha256::digest(data.as_bytes())) == record.payload.sha256,
            "Wrong MQTT lane or payload"
        );
        ensure!(
                record.sent_ns <= record.broker_ack_ns
                    && record
                        .ack_ns
                        .checked_sub(record.broker_ack_ns)
                        .is_some_and(|d| d >= self.delay)
                    && self.prior
                        .insert(record.packet, record.ack_ns)
                        .is_none_or(|at| at < record.sent_ns)
                    && self.last
                        .replace((record.sent_ns, record.ack_ns))
                        .is_none_or(
                            |(sent, ack)| sent <= record.sent_ns && ack <= record.broker_ack_ns
                        ),
                "Reused packet or missing delayed PUBACK"
            );
        let prefix = hex::decode(&record.prefix)?;
        let ack = hex::decode(&record.puback)?;
        let id = record.packet.to_be_bytes();
        ensure!(
            prefix.first() == Some(&0x32)
                && prefix.ends_with(&id)
                && ack == [0x40, 2, id[0], id[1]],
            "QoS or PUBACK changed"
        );
        self.wire.update(
            Sha256::new()
                .chain_update(prefix)
                .chain_update(data.as_bytes())
                .finalize(),
        );
        self.wire.update(ack);
        Ok(record)
    }

    pub(super) fn finish(mut self, delivered: u64) -> AnyhowResult<()> {
        ensure!(
            self.receipts.next().is_none()
                && delivered == self.issued.records as u64
                && hex::encode(self.wire.finalize()) == self.issued.wire_sha256
                && digest(&self.trace)? == self.issued.sha256,
            "Incomplete independent MQTT proof"
        );
        Ok(())
    }
}

struct Inspection<'a> {
    relay: Relay<'a>,
    traffic: Traffic<'a>,
    totals: Observed,
}

impl<'a> Inspection<'a> {
    fn open(dir: &Path, issued: &'a Lane, traffic: Traffic<'a>) -> AnyhowResult<Self> {
        let relay = Relay::open(dir, issued, traffic.role.index(), traffic.delay)?;
        let totals = Observed {
            publish_ns: vec![0; traffic.device.len()],
            ..Default::default()
        };
        Ok(Self {
            relay,
            traffic,
            totals,
        })
    }

    fn check(&mut self, route: Route) -> AnyhowResult<()> {
        let record = self.relay.check(&route)?;
        self.traffic
            .payload(&record, &route.event.payload, &mut self.totals)
    }

    fn finish(self, handoff: &Trace, drained: bool) -> AnyhowResult<Evaluated> {
        let Self {
            relay,
            traffic,
            totals: observed,
        } = self;
        let issued = relay.issued;
        relay.finish(observed.at_sink)?;
        let offered = 20_000 / traffic.config.period_ms * WIDTH as u64;
        ensure!(
            observed.source_samples <= offered,
            "Excess steady delivery samples"
        );
        let histogram = &observed.samples_per_acknowledged_message;
        ensure!(
            histogram.values().sum::<u64>() == observed.ack_messages
                && histogram.iter().map(|(points, n)| points * n).sum::<u64>()
                    == observed.ack_samples,
            "Packet packing evidence disagrees with the independent subscriber"
        );
        let coverage = observed.coverage(traffic.window())?;
        let accounting = handoff.reconcile(
            traffic.role,
            traffic.config,
            traffic.device,
            &observed.publish_ns,
            observed.source_samples,
        )?;
        let (counts, defects) = observed.verdict(traffic.role, &accounting, &coverage, drained);
        let facts = json!({
            "role":traffic.role,"absolute_valid":counts.valid(),"failures":defects,
            "point_coverage":coverage,"handoff":accounting,"quiescent":drained,
            "forwarded_after_steady":observed.after_steady_samples,
            "forwarded_after_acquisition_drain":observed.post_drain_samples,
            "last_ack_forwarded_ns":observed.final_ack_ns,
            "client":issued.client,"steady_samples_offered":offered,"steady_seen_including_drain":observed.source_samples,
            "not_seen_at_independent_subscriber":offered-observed.source_samples,
            "acknowledged_samples":observed.ack_samples, "acknowledged_messages":observed.ack_messages,
            "samples_per_acknowledged_message":histogram,
            "acknowledged_samples_per_second":observed.ack_samples as f64/20.0,
            "acknowledged_messages_per_second":observed.ack_messages as f64/20.0,
            "acknowledged_payload_bytes":observed.ack_bytes,"forwarded_samples":observed.released_samples,
            "source_to_broker_ack_ns":quantiles(observed.first_to_ack),
            "commit_to_relay_ns":quantiles(observed.commit_to_send),
            "relay_to_broker_ack_ns":quantiles(observed.relay_to_ack),
            "broker_ack_to_forward_ns":quantiles(observed.delay),
            "packets_including_warmup_and_drain":observed.at_sink,
            "shutdown_state_updates":observed.retirement.len(),
            "coverage":"one complete device, latest-state policy; matches distinct source coordinates only"
        });
        Ok(Evaluated { counts, facts })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::{super::CHANNELS, retention},
        *,
    };
    use std::fs;

    #[test]
    fn actual_subscriber_coordinates_exclude_warmup_drain_and_same_value_substitution(
    ) -> AnyhowResult<()> {
        let origin = 1_000_000_000;
        let mut submitted = vec![Sample::default(); 25 * WIDTH];
        for turn in [4, 5, 6, 24] {
            let wire = origin + (turn as u64) * 1_000_000_000;
            submitted[turn * WIDTH] = Sample {
                device: 1,
                point: 7,
                wire,
                committed: wire + 100,
            };
        }
        let source = Traffic {
            origin,
            device: &submitted,
            config: Coordinate {
                events: CHANNELS,
                devices: 10,
                period_ms: 1000,
            },
            role: Role::Normal,
            delay: 0,
        };
        let mut totals = Observed {
            publish_ns: vec![0; submitted.len()],
            ..Default::default()
        };
        let packet = |turn| {
            json!({"RTU_0_0":[{"ts":1,"values":{"p_0_0_1":{
                "pointId":7,"pointKey":"p_0_0_1","valueType":3,"value":127*turn,"updateKind":"observation",
                "sourceQuality":{"validity":"good"},"freshness":"current",
                "dataTime":{"time":"1970-01-01T00:00:00.001Z","origin":"gatewayReceived"},
                "receivedTime":"1970-01-01T00:00:00.001Z",
                "origin":{"configEpoch":"1","sessionEpoch":"1"}
            }}}]})
        };
        let mut receipt = Receipt {
            lane: 0,
            connection: 1,
            packet: 1,
            sent_ns: origin + 5_000_001_000,
            broker_ack_ns: origin + 5_000_002_000,
            ack_ns: origin + 5_000_003_000,
            prefix: String::new(),
            puback: String::new(),
            payload: Body {
                sha256: String::new(),
                bytes: 0,
            },
        };
        source.payload(&receipt, &packet(4).to_string(), &mut totals)?;
        assert_eq!(totals.ack_samples, 0);
        assert!(totals.samples_per_acknowledged_message.is_empty());
        for (key, value) in [
            ("pointId", json!(9)),
            ("pointKey", json!("p_0_1_1")),
            ("freshness", json!("stale")),
            ("value", json!(600)),
        ] {
            let mut bad = packet(5);
            bad["RTU_0_0"][0]["values"]["p_0_0_1"][key] = value;
            assert!(source
                .payload(&receipt, &bad.to_string(), &mut totals)
                .is_err());
        }
        let body = packet(5).to_string();
        source.payload(&receipt, &body, &mut totals)?;
        assert!(source.payload(&receipt, &body, &mut totals).is_err());
        receipt.sent_ns = origin + 24_900_000_000;
        receipt.broker_ack_ns = origin + 25_000_000_000;
        receipt.ack_ns = origin + 25_000_001_000;
        source.payload(&receipt, &packet(6).to_string(), &mut totals)?;
        assert_eq!(
            (
                totals.source_samples,
                totals.ack_samples,
                totals.released_samples
            ),
            (2, 1, 1)
        );
        let mut last = packet(24);
        let frame = &mut last["RTU_0_0"][0];
        frame["ts"] = json!(3);
        let final_sample = &mut frame["values"]["p_0_0_1"];
        final_sample["updateKind"] = json!("freshness");
        final_sample["freshness"] = json!("recovering");
        final_sample["stateChangedAt"] = json!("1970-01-01T00:00:00.003Z");
        final_sample["dataTime"] =
            json!({"time":"1970-01-01T00:00:00.003Z","origin":"gatewayStateChanged"});
        assert!(source
            .payload(&receipt, &last.to_string(), &mut totals)
            .is_err());
        receipt.sent_ns = origin + 26_000_000_000;
        receipt.broker_ack_ns = receipt.sent_ns + 100;
        receipt.ack_ns = receipt.sent_ns + 200;
        source.payload(&receipt, &last.to_string(), &mut totals)?;
        assert!(source
            .payload(&receipt, &last.to_string(), &mut totals)
            .is_err());
        let coverage = totals.coverage(source.window())?;
        assert_eq!(coverage.distinct_points, 1);
        assert_eq!(coverage.confirmations_per_point_histogram[&0], 999);
        assert_eq!(coverage.confirmations_per_point_histogram[&1], 1);
        assert_eq!(totals.retirement.len(), 1);
        assert_eq!(
            totals.samples_per_acknowledged_message,
            BTreeMap::from([(1, 1)])
        );
        assert_eq!(totals.publish_ns[24 * WIDTH], 0);
        assert_eq!(
            (
                totals.ack_messages,
                totals.source_samples,
                totals.ack_samples
            ),
            (1, 2, 1)
        );
        Ok(())
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Omission {
        None,
        SelectedLast,
        LastRound,
        LastRoundPlusOne,
        Starve,
        Pending,
        AfterDrain,
    }

    /// Recreate the two-sided false positives at the registered 1s cadence.
    /// Independent evidence is constructed point by point, including the
    /// last steady round. No production classifier supplies the expected counts.
    fn exercise(fault: Omission) -> AnyhowResult<Acks> {
        let config = Coordinate {
            events: 10,
            devices: 10,
            period_ms: 1000,
        };
        let base = 1_000_000_000;
        let mut source = Vec::new();
        let mut raw = b"NGOUT003".to_vec();
        let mut observations = Role::PAIR.map(|_| Observed {
            publish_ns: vec![0; 25 * WIDTH],
            ..Default::default()
        });
        let targets = Role::PAIR.map(|role| Subscription {
            app: role.index() as i32 + 1,
            device: 1,
            client: format!("lane-{}", role.index()),
            port: 2000 + role.index() as u16,
        });
        for turn in 0..25 {
            let wire = base + turn as u64 * 1_000_000_000;
            for point in 0..WIDTH {
                let committed = wire + 100 * point as u64 + 10;
                source.push(Sample {
                    point: point as i32 + 1,
                    device: 1,
                    wire,
                    committed,
                });
                let coordinates = |revision: usize| (revision * 127 + point) as i16;
                for role in Role::PAIR {
                    let fast = role == Role::Normal;
                    if fast
                        && (turn == 24
                            && matches!(fault, Omission::LastRound | Omission::LastRoundPlusOne)
                            || turn == 23 && point == 999 && fault == Omission::LastRoundPlusOne)
                    {
                        continue;
                    }
                    let ledger = &mut observations[role.index()];
                    let start = committed + 10 * role.index() as u64;
                    let mut mark = |time: u64, tag: u8, prior: i16| {
                        raw.extend(time.to_le_bytes());
                        raw.extend(targets[role.index()].app.to_le_bytes());
                        raw.extend(1_i32.to_le_bytes());
                        raw.extend((point as i32 + 1).to_le_bytes());
                        raw.extend(coordinates(turn).to_le_bytes());
                        raw.extend([tag, if tag == 2 { 2 } else { 0 }]);
                        raw.extend(prior.to_le_bytes());
                    };
                    if turn == 0 {
                        mark(start + 1, 1, 0);
                    } else {
                        mark(start + 1, 3, coordinates(turn - 1));
                    }
                    if !fast && !(turn == 10 || turn == 24 || turn == 17 && point < 120) {
                        continue;
                    }
                    mark(start + 2, 2, 0);
                    if fast && turn == 24 && point == 999 && fault == Omission::SelectedLast {
                        continue;
                    }
                    ledger.publish_ns[turn * WIDTH + point] = start + 3;
                    if turn < 5 {
                        continue;
                    }
                    ledger.source_samples += 1;
                    if !fast && fault == Omission::Starve && point == 500 {
                        continue;
                    }
                    ledger.confirmed.entry(point).or_default().push(start + 4);
                    ledger.ack_samples += 1;
                }
            }
        }
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("handoff.bin");
        fs::write(&file, &raw)?;
        let trace = Trace::read(dir.path(), &source, &targets)?;
        if fault == Omission::None {
            // A valid record length and a freshly recomputed file digest must
            // not authorize another signal's predecessor or an old trace.
            // Two real routes share the same serialized ledger clock.
            // Rewinding the second route behind selection on the first is invalid.
            let mut reverse = raw.clone();
            reverse.copy_within(8..16, 60);
            fs::write(&file, &reverse)?;
            assert!(Trace::read(dir.path(), &source, &targets).is_err());
            let end = raw.len();
            raw[end - 28..end - 26].copy_from_slice(&100_i16.to_le_bytes());
            fs::write(&file, &raw)?;
            assert!(Trace::read(dir.path(), &source, &targets).is_err());
            raw[end - 28..end - 26].copy_from_slice(&((23 * 127 + 999) as i16).to_le_bytes());
            raw[7] = b'1';
            fs::write(&file, &raw)?;
            assert!(Trace::read(dir.path(), &source, &targets).is_err());
        }
        let mut results = Vec::new();
        for (role, mut observed) in Role::PAIR.into_iter().zip(observations) {
            let normal = role == Role::Normal;
            observed.ack_messages = if normal { 400 } else { 40 };
            observed.post_drain_samples = u64::from(normal && fault == Omission::AfterDrain);
            let proof = trace.reconcile(
                role,
                config,
                &source,
                &observed.publish_ns,
                observed.source_samples,
            )?;
            let coverage = observed.coverage(base + 5_000_000_000..base + 25_000_000_000)?;
            let (counts, reasons) = observed.verdict(
                role,
                &proof,
                &coverage,
                normal || fault != Omission::Pending,
            );
            if normal {
                let expected = match fault {
                    Omission::SelectedLast => 19999,
                    Omission::LastRound => 19000,
                    Omission::LastRoundPlusOne => 18999,
                    _ => 20000,
                };
                assert_eq!(counts.samples, expected);
                if expected != 20000 {
                    assert!(reasons.contains(&Defect::MissingFinalValue));
                }
                if fault == Omission::SelectedLast {
                    assert!(reasons.contains(&Defect::UnobservedSelection));
                }
                if fault == Omission::AfterDrain {
                    assert!(reasons.contains(&Defect::NormalDrainExceeded));
                }
            } else {
                assert_eq!(observed.source_samples, 2120);
                assert_eq!(observed.ack_messages, 40);
                assert_eq!(proof.missing, 17880);
                if fault == Omission::Starve {
                    assert!(reasons.contains(&Defect::PointStarvation));
                }
                if fault == Omission::Pending {
                    assert!(reasons.contains(&Defect::UnretiredDestination));
                }
            }
            results.push(counts);
        }
        Ok(Acks([results[0], results[1]]))
    }

    #[test]
    fn a_missing_last_message_or_an_entire_turn_fails_both_sides_even_at_the_relative_threshold(
    ) -> AnyhowResult<()> {
        let good = exercise(Omission::None)?;
        assert!(good.complete());
        assert!(retention([Some(good), Some(good)]).valid);
        for fault in [
            Omission::SelectedLast,
            Omission::LastRound,
            Omission::LastRoundPlusOne,
            Omission::Starve,
            Omission::Pending,
            Omission::AfterDrain,
        ] {
            let missing = exercise(fault)?;
            assert!(!missing.complete(), "{fault:?}");
            for pair in [[good, missing], [missing, good], [missing, missing]] {
                assert!(!retention(pair.map(Some)).valid, "{fault:?}");
            }
        }
        Ok(())
    }
}
