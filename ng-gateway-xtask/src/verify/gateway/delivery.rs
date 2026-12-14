//! Correlate native submissions and a disjoint MQTT connection per destination.
use super::{distribution, number, total, Window};
use crate::verify::evidence::{decode, read_json, records};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
use uuid::Uuid;

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum Kind {
    Observation,
    Freshness,
}

impl Kind {
    fn parse(name: &str) -> AnyhowResult<Self> {
        match name {
            "observation" => Ok(Self::Observation),
            "freshness" => Ok(Self::Freshness),
            _ => anyhow::bail!("Unknown delivery sample kind"),
        }
    }
}
type Key = (u64, Kind);
type Times = BTreeMap<u64, u64>;

struct Attempt {
    id: Uuid,
    start: u64,
    end: u64,
    peaks: [u64; 3],
}
struct Receipt {
    hash: [u8; 32],
    size: u64,
    sent: u64,
    broker: u64,
    ack: u64,
    connection: u64,
    packet: u64,
}

#[derive(Default)]
struct Lane {
    attempts: BTreeMap<Key, Attempt>,
    broker: BTreeMap<Key, Receipt>,
    last: u64,
}

fn read_actors(path: &Path, apps: &[u64], device: u64) -> AnyhowResult<Vec<Lane>> {
    let mut owners = BTreeMap::new();
    let mut lanes = Vec::new();
    for &app in apps {
        ensure!(
            owners.insert(app, lanes.len()).is_none(),
            "Repeated destination"
        );
        lanes.push(Lane::default());
    }
    let mut pending = BTreeMap::new();
    let mut ids = BTreeSet::new();
    let mut previous = 0;
    records(path, |_, line| {
        let tokens: Vec<_> = line.split('\t').collect();
        let [event, clock, app, id, detail @ ..] = tokens.as_slice() else {
            anyhow::bail!("Incomplete delivery trace")
        };
        let lane = *owners
            .get(&number(app)?)
            .context("Unknown installed destination")?;
        let id = Uuid::parse_str(id)?;
        let at = number(clock)?;
        ensure!(at >= previous, "Delivery clock went backwards");
        previous = at;
        match (*event, detail) {
            ("submit", [owner, value, time, kind, a, b, c]) => {
                let value = number(value)?;
                ensure!(
                    device > 0
                        && number(owner)? == device
                        && value <= 65535
                        && number(time)? > 0
                        && ids.insert(id),
                    "Invalid or repeated delivery submission"
                );
                pending.insert(
                    id,
                    (
                        lane,
                        (value, Kind::parse(kind)?),
                        at,
                        [number(a)?, number(b)?, number(c)?],
                    ),
                );
            }
            ("complete", ["broker_ack", a, b, c]) => {
                let (original, key, start, mut peaks) =
                    pending.remove(&id).context("Unknown delivery completion")?;
                ensure!(original == lane, "Different delivery owner");
                for (max, n) in peaks.iter_mut().zip([a, b, c]) {
                    *max = (*max).max(number(n)?);
                }
                ensure!(
                    lanes[lane]
                        .attempts
                        .insert(
                            key,
                            Attempt {
                                id,
                                start,
                                end: at,
                                peaks
                            }
                        )
                        .is_none(),
                    "Repeated physical delivery"
                );
            }
            _ => anyhow::bail!("Delivery did not complete at the broker acknowledgement boundary"),
        }
        Ok(())
    })?;
    ensure!(
        pending.is_empty() && lanes.iter().all(|l| !l.attempts.is_empty()),
        "Unretired delivery attempts"
    );
    Ok(lanes)
}

fn counter(value: &Value, key: &str) -> AnyhowResult<u64> {
    value[key]
        .as_u64()
        .with_context(|| format!("Missing {key}"))
}

fn stimuli(path: &Path) -> AnyhowResult<Times> {
    let mut readings = Times::new();
    let mut latest = None;
    let mut last = Value::Null;
    records(path, |line, raw| {
        last = decode(raw.as_bytes())?;
        if line == 1 {
            ensure!(last["library"] == "3.2.0", "Wrong Modbus peer");
        }
        if last.get("function").is_none() {
            return Ok(());
        }
        let reads = readings.len() as u64 + 1;
        let value = counter(&last, "firstValue")?;
        let at = counter(&last, "atNs")?;
        ensure!(
            last["function"] == 3
                && last["unit"] == 1
                && last["address"] == 0
                && last["quantityOrValue"] == 1
                && last["reads"] == reads
                && last["generation"] == reads
                && last["changedRegisters"] == 1
                && value.checked_add(reads) == Some(65535)
                && latest.is_none_or(|n| at > n),
            "Wrong physical generation"
        );
        readings.insert(value, at);
        latest = Some(at);
        Ok(())
    })?;
    ensure!(
        !readings.is_empty()
            && last["active"] == 0
            && last["writes"] == 0
            && last["reads"] == readings.len(),
        "Modbus peer did not retire"
    );
    Ok(readings)
}

impl Lane {
    fn read(&mut self, path: &Path, lane: usize, delay: u64) -> AnyhowResult<()> {
        let mut identities = BTreeSet::new();
        records(path, |_, line| {
            let row: Value = decode(line.as_bytes())?;
            let connection = counter(&row, "connection")?;
            let packet = counter(&row, "packet")?;
            let sent = counter(&row, "sent_ns")?;
            let broker = counter(&row, "broker_ack_ns")?;
            let ack = counter(&row, "ack_ns")?;
            ensure!(
                row["lane"] == lane
                    && (1..=65535).contains(&packet)
                    && identities.insert((connection, packet, sent))
                    && sent <= broker
                    && ack.checked_sub(broker).is_some_and(|n| n >= delay),
                "Incorrect lane, packet identity or delay"
            );
            let payload = row["payload"].as_str().context("No MQTT payload")?;
            let frame: Value = decode(payload.as_bytes())?;
            let rows = &frame["slow-sink-meter"];
            let values = &rows[0]["values"];
            ensure!(
                frame.as_object().is_some_and(|o| o.len() == 1)
                    && rows.as_array().is_some_and(|r| r.len() == 1)
                    && values.as_object().is_some_and(|o| o.len() == 1),
                "Unexpected payload topology"
            );
            let sample = &values["slow-sink-register"];
            let value = counter(sample, "value")?;
            let kind = Kind::parse(
                sample["updateKind"]
                    .as_str()
                    .context("Missing update kind")?,
            )?;
            let freshness = if kind == Kind::Observation {
                "current"
            } else {
                "recovering"
            };
            let record = Receipt {
                connection,
                packet,
                sent,
                broker,
                ack,
                size: payload.len() as u64,
                hash: Sha256::digest(payload.as_bytes()).into(),
            };
            ensure!(
                value <= 65535
                    && sample["freshness"] == freshness
                    && self.broker.insert((value, kind), record).is_none(),
                "Invalid or repeated independent MQTT input"
            );
            self.last = value;
            Ok(())
        })?;
        ensure!(
            !self.broker.is_empty() && self.broker.keys().eq(self.attempts.keys()),
            "Original acknowledgements and broker payloads differ"
        );
        Ok(())
    }

    fn witness(&self, missed: u64, all: &[Self]) -> AnyhowResult<Value> {
        // Each physical value is 65535 minus its generation. Walk the actual actor timeline
        // in reverse value order without comparing process clocks across the peer boundary.
        let preceding = self
            .attempts
            .range((missed, Kind::Observation)..)
            .find(|((_, k), _)| *k == Kind::Observation)
            .context("No preceding dispatch")?
            .1;
        let next = self
            .attempts
            .range(..(missed, Kind::Observation))
            .rev()
            .find(|((_, k), _)| *k == Kind::Observation)
            .context("No later dispatch")?
            .1;
        let concurrent: Vec<_> = all
            .iter()
            .filter_map(|lane| lane.attempts.get(&(missed, Kind::Observation)))
            .filter(|a| (preceding.start..=preceding.end).contains(&a.start))
            .map(|a| a.id)
            .collect();
        ensure!(
            !concurrent.is_empty(),
            "No occupied attempt accounts for omitted input {missed}"
        );
        Ok(
            json!({"value":missed,"pending_attempt":preceding.id,"later_attempt":next.id,"concurrent_attempts":concurrent}),
        )
    }

    fn summarize(
        &self,
        index: usize,
        lanes: &[Self],
        selected: &BTreeSet<u64>,
        confirmed: &BTreeSet<u64>,
        witness: bool,
    ) -> AnyhowResult<Value> {
        let mut peaks = [0; 3];
        let mut size = 0;
        let mut delivery = Vec::new();
        let mut latency = Vec::new();
        let mut omitted: Vec<_> = confirmed.difference(selected).copied().collect();
        omitted.reverse();
        let mut replacements = Vec::new();
        if witness {
            for &value in &omitted {
                replacements.push(self.witness(value, lanes)?);
            }
        }
        for &id in selected {
            let attempt = &self.attempts[&(id, Kind::Observation)];
            let message = &self.broker[&(id, Kind::Observation)];
            for (peak, counter) in peaks.iter_mut().zip(attempt.peaks) {
                *peak = (*peak).max(counter);
            }
            total(&mut size, message.size)?;
            delivery.push(attempt.end - attempt.start);
            latency.push(message.ack - message.sent);
        }
        Ok(
            json!({"lane":index,"accepted":selected.len(),"peaks":{"inflight":peaks[0],"queued_events":peaks[1],"mailbox":peaks[2]},
            "omitted_input_values":omitted,"witnessed_replacements":replacements,"last_acknowledged_input":self.last,
            "encoded_bytes":size,"delivery_ns":distribution(delivery)?,"ack_ns":distribution(latency)?}),
        )
    }
}

fn reconcile(lanes: &[Lane], times: &Times, window: Window, slow: bool) -> AnyhowResult<Value> {
    let mut bodies = BTreeMap::new();
    for lane in lanes {
        for (key, record) in &lane.broker {
            ensure!(
                times.contains_key(&key.0)
                    && bodies
                        .insert(key, record.hash)
                        .is_none_or(|old| old == record.hash),
                "Identical physical batches encoded differently or unknown physical input"
            );
        }
    }
    let normal = lanes.first().context("Missing normal destination")?;
    let first = normal
        .broker
        .keys()
        .filter_map(|&(id, kind)| (kind == Kind::Observation).then_some(times[&id]))
        .min()
        .context("No normal observations")?;
    let range = window.bounds(first)?;
    let offered = times
        .iter()
        .filter(|(_, time)| range.contains(time))
        .map(|(&id, _)| id)
        .collect::<BTreeSet<_>>();
    let mut accepted = offered.clone();
    let mut confirmed = BTreeSet::new();
    let mut selected = Vec::new();
    for (index, lane) in lanes.iter().enumerate() {
        let seen = offered
            .iter()
            .copied()
            .filter(|&v| lane.broker.contains_key(&(v, Kind::Observation)))
            .collect::<BTreeSet<_>>();
        ensure!(!seen.is_empty(), "No acknowledged physical observations");
        if !slow || index == 0 {
            accepted.retain(|v| seen.contains(v));
        }
        confirmed.extend(&seen);
        selected.push(seen);
    }
    ensure!(!accepted.is_empty(), "No common accepted points");
    let checkpoint = times
        .iter()
        .filter(|(id, at)| {
            **at >= range.end
                && lanes
                    .iter()
                    .all(|l| l.broker.contains_key(&(**id, Kind::Observation)))
        })
        .map(|(&id, _)| id)
        .next()
        .context("The destinations did not confirm a shared physical observation")?;
    ensure!(
        lanes
            .iter()
            .all(|l| times.get(&l.last).is_some_and(|n| *n >= times[&checkpoint])),
        "A destination regressed behind the shared post-window observation"
    );
    let destinations = lanes
        .iter()
        .enumerate()
        .map(|(i, l)| l.summarize(i, lanes, &selected[i], &confirmed, !slow || i == 0))
        .collect::<AnyhowResult<Vec<_>>>()?;
    let concurrent = if slow {
        ensure!(lanes.len() == 2, "Unexpected slow-sink topology");
        let mut fast: Vec<_> = selected[0]
            .iter()
            .map(|&id| normal.broker[&(id, Kind::Observation)].ack)
            .collect();
        fast.sort_unstable();
        let count = selected[1]
            .iter()
            .filter(|&&id| {
                let delayed = &lanes[1].broker[&(id, Kind::Observation)];
                fast.get(fast.partition_point(|t| *t < delayed.broker))
                    .is_some_and(|t| *t < delayed.ack)
            })
            .count();
        ensure!(count > 0, "No fast progress during slow acknowledgement");
        Some(count)
    } else {
        None
    };
    let mut missing: Vec<_> = offered.difference(&confirmed).copied().collect();
    missing.reverse();
    Ok(
        json!({"accepted_points":accepted.len(),"offered_points":offered.len(),"window_ns":range.end-range.start,"undelivered_input_values":missing,
        "post_window_confirmed_input":checkpoint,"destinations":destinations,"slow_windows_with_fast_ack":concurrent}),
    )
}

pub(in crate::verify) fn measure(facts: &Value) -> AnyhowResult<Value> {
    let dir = Path::new(
        facts["output"]
            .as_str()
            .context("Missing delivery output")?,
    );
    let apps: Vec<u64> = serde_json::from_value(facts["apps"].clone())?;
    let delay = counter(facts, "delay_ms")?
        .checked_mul(1_000_000)
        .context("Delay overflow")?;
    let mut lanes = read_actors(
        &dir.join("delivery-actor.tsv"),
        &apps,
        counter(facts, "device")?,
    )?;
    let times = stimuli(&dir.join("channel-1-peer.jsonl"))?;
    let broker = Path::new(facts["broker"].as_str().context("No independent relay")?);
    for (i, lane) in lanes.iter_mut().enumerate() {
        lane.read(
            &broker.join(format!("lane-{i}.jsonl")),
            i,
            if i == 1 { delay } else { 0 },
        )?;
    }
    let tail: Value = read_json(&dir.join("delivery-window-tail.json"))?;
    let watermark = counter(&tail["watermark"], "value")?;
    let after = counter(&tail["after"], "value")?;
    let ack = lanes
        .first()
        .and_then(|l| l.broker.get(&(after, Kind::Observation)))
        .context("Missing post-window delivery")?;
    ensure!(
        times.contains_key(&watermark)
            && times.contains_key(&after)
            && times[&after] > times[&watermark]
            && tail["watermark"]["generation"] == 65535 - watermark
            && tail["after"]["connection"] == ack.connection
            && tail["after"]["packet"] == ack.packet,
        "Wrong acknowledgement for later physical reply"
    );
    let measurements = reconcile(
        &lanes,
        &times,
        serde_json::from_value(facts["window"].clone())?,
        delay > 0,
    )?;
    Ok(
        json!({"counts":lanes.iter().map(|l|l.broker.len()).collect::<Vec<_>>(),"samples":measurements}),
    )
}

#[cfg(test)]
mod tests {
    use super::{reconcile, Attempt, Kind, Lane, Receipt, Times, Window};
    use anyhow::Result as AnyhowResult;
    use uuid::Uuid;

    #[test]
    fn common_confirmations_require_a_concurrent_owner_and_checkpoint() -> AnyhowResult<()> {
        let times = Times::from([
            (9, 0),
            (8, 6_000_000_000),
            (7, 6_100_000_000),
            (6, 6_200_000_000),
            (5, 25_200_000_000),
            (4, 25_300_000_000),
        ]);
        let mut lanes = Vec::new();
        for values in [&[9, 8, 6, 5][..], &[9, 8, 7, 6, 5, 4][..]] {
            let mut lane = Lane::default();
            for &id in values {
                let key = (id, Kind::Observation);
                let start = times[&id];
                lane.attempts.insert(
                    key,
                    Attempt {
                        id: Uuid::new_v4(),
                        start,
                        end: start + 150_000_000,
                        peaks: [1, 0, 0],
                    },
                );
                lane.broker.insert(
                    key,
                    Receipt {
                        size: 1,
                        hash: [id as u8; 32],
                        sent: 1,
                        broker: 1,
                        ack: 2,
                        connection: 0,
                        packet: 1,
                    },
                );
                lane.last = id;
            }
            lanes.push(lane);
        }
        let check = |lanes: &[Lane]| {
            reconcile(
                lanes,
                &times,
                Window {
                    warmup_seconds: 5,
                    measurement_seconds: 20,
                },
                false,
            )
        };
        let proof = check(&lanes)?;
        assert_eq!(proof["accepted_points"], 2);
        assert_eq!(proof["post_window_confirmed_input"], 5);
        assert_eq!(proof["destinations"][0]["omitted_input_values"][0], 7);
        for (i, (n, tail)) in [(2, 5), (3, 4)].into_iter().enumerate() {
            assert_eq!(proof["destinations"][i]["accepted"], n);
            assert_eq!(proof["destinations"][i]["last_acknowledged_input"], tail);
        }
        let id = (5, Kind::Observation);
        let prior = lanes[1].broker.remove(&id).expect("checkpoint");
        assert!(check(&lanes).is_err());
        lanes[1].broker.insert(id, prior);
        let id = (6, Kind::Observation);
        lanes[1].broker.get_mut(&id).expect("physical payload").hash = [99; 32];
        assert!(check(&lanes).is_err());
        lanes[1].broker.get_mut(&id).expect("physical payload").hash = [6; 32];
        lanes[0]
            .attempts
            .get_mut(&(8, Kind::Observation))
            .expect("pending")
            .end = 6_050_000_000;
        assert!(check(&lanes).is_err());
        Ok(())
    }
}
