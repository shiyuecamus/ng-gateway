//! Reconcile the offered batches with actual publications, picks and independent MQTT ACKs.
use super::{number, total, Window};
use crate::verify::evidence::{decode, read_json, records};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};
use uuid::Uuid;

type Batch = [u64; 4];
type Change = (u64, u64);
type Published = BTreeMap<Change, u64>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Deserialize)]
#[serde(variant_identifier, rename_all = "snake_case")]
enum Kind {
    Observation,
    Freshness,
    #[serde(rename = "sourceGap")]
    SourceGap,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Deserialize)]
#[serde(variant_identifier, rename_all = "snake_case")]
enum Freshness {
    Unknown,
    Current,
    Recovering,
    Stale,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Deserialize)]
struct Sample {
    value: Option<u64>,
    #[serde(rename = "updateKind")]
    kind: Kind,
    freshness: Freshness,
}

impl Sample {
    fn observed(self) -> bool {
        self.kind == Kind::Observation && self.freshness == Freshness::Current
    }

    fn parse(text: &str, typed: bool) -> AnyhowResult<Self> {
        let mut fields = text.split(':');
        let value = match fields.next().context("Empty scalar")? {
            "-" => None,
            raw => Some(number(raw)?),
        };
        let (kind, freshness) = if typed {
            let kind = match fields.next() {
                Some("observation") => Kind::Observation,
                Some("freshness") => Kind::Freshness,
                Some("sourceGap") => Kind::SourceGap,
                _ => anyhow::bail!("Missing original sample classification"),
            };
            let freshness = match fields.next() {
                Some("unknown") => Freshness::Unknown,
                Some("current") => Freshness::Current,
                Some("recovering") => Freshness::Recovering,
                Some("stale") => Freshness::Stale,
                _ => anyhow::bail!("Unknown original sample classification"),
            };
            ensure!(
                kind != Kind::SourceGap || freshness == Freshness::Stale,
                "A source gap must be stale"
            );
            (kind, freshness)
        } else {
            (Kind::Observation, Freshness::Current)
        };
        ensure!(fields.next().is_none(), "Unexpected sample suffix");
        Ok(Self {
            value,
            kind,
            freshness,
        })
    }
}

type Samples = BTreeMap<u64, Sample>;

fn samples(fields: &[&str], typed: bool) -> AnyhowResult<Samples> {
    let mut row = Samples::new();
    for field in fields {
        let (id, text) = field.split_once('=').context("Missing point value")?;
        let point = number(id)?;
        ensure!(
            point > 0 && row.insert(point, Sample::parse(text, typed)?).is_none(),
            "Repeated or invalid dirty point identity"
        );
    }
    Ok(row)
}

struct Commit {
    id: Batch,
    time: u64,
    accepted: u64,
    unavailable: u64,
    changed: u64,
    points: Samples,
}

struct Attempt {
    id: Uuid,
    time: u64,
    count: u64,
    points: Samples,
    completion: Option<(u64, bool)>,
}

#[derive(Default)]
struct Trace {
    offers: BTreeMap<Batch, u64>,
    commits: Vec<Commit>,
    builds: Vec<[u64; 4]>,
    scans: Vec<[u64; 4]>,
    retries: Vec<u64>,
    attempts: Vec<Attempt>,
    replacements: BTreeMap<Change, Vec<(u64, Option<Uuid>, u64)>>,
}

fn counters<const N: usize>(fields: &[&str]) -> AnyhowResult<[u64; N]> {
    ensure!(fields.len() == N, "Wrong dirty trace field count");
    let mut values = [0; N];
    for (value, field) in values.iter_mut().zip(fields) {
        *value = number(field)?;
    }
    Ok(values)
}

impl Trace {
    fn read(path: &Path, typed: bool) -> AnyhowResult<Self> {
        let mut trace = Self::default();
        let mut commits = BTreeSet::new();
        let mut attempts = BTreeMap::new();
        records(path, |line, text| {
            ensure!(line <= 200_000, "Excessive dirty trace");
            let fields: Vec<_> = text.split('\t').collect();
            let [event, clock, rest @ ..] = fields.as_slice() else {
                anyhow::bail!("Missing dirty trace fields")
            };
            let at = number(clock)?;
            match *event {
                "offer" | "commit" => {
                    let id: Batch = counters(rest.get(..4).context("Missing batch identity")?)?;
                    ensure!(
                        !id.contains(&0),
                        "Invalid original dirty collection identity"
                    );
                    if *event == "offer" {
                        ensure!(
                            rest.len() == 4 && trace.offers.insert(id, at).is_none(),
                            "A dirty batch was offered twice"
                        );
                    } else {
                        let [accepted, unavailable, changed] =
                            counters(rest.get(4..7).context("Incomplete commit")?)?;
                        let points = samples(&rest[7..], false)?;
                        let width = accepted
                            .checked_add(unavailable)
                            .context("Oversized batch")?;
                        ensure!(
                            commits.insert(id)
                                && width > 0
                                && points.len() as u64 == changed.min(100)
                                && changed <= width
                                && trace.offers.get(&id).is_some_and(|time| *time <= at),
                            "The dirty batch was not committed by its original offered attempt"
                        );
                        trace.commits.push(Commit {
                            id,
                            time: at,
                            accepted,
                            unavailable,
                            changed,
                            points,
                        });
                    }
                }
                "build" => {
                    let [device, points, envelopes] = counters(rest)?;
                    ensure!(
                        device > 0 && (points == 0) == (envelopes == 0),
                        "Invalid actual snapshot build"
                    );
                    trace.builds.push([at, device, points, envelopes]);
                }
                "scan" => {
                    let [visited, waiting, selected] = counters(rest)?;
                    ensure!(
                        visited > 0 && waiting.checked_add(selected).is_some_and(|n| visited >= n),
                        "Invalid actual ready queue visits"
                    );
                    trace.scans.push([at, visited, waiting, selected]);
                }
                "retry" => {
                    let [point] = counters(rest)?;
                    ensure!(point > 0, "Missing retry point");
                    trace.retries.push(at);
                }
                "submit" => {
                    let [identity, size, entries @ ..] = rest else {
                        anyhow::bail!("Incomplete submission")
                    };
                    let id = Uuid::parse_str(identity)?;
                    let count = number(size)?;
                    let points = samples(entries, typed)?;
                    ensure!(
                        attempts.insert(id, trace.attempts.len()).is_none()
                            && count > 0
                            && points.len() as u64 == count.min(100),
                        "Duplicate or incomplete latest-state submission"
                    );
                    trace.attempts.push(Attempt {
                        id,
                        time: at,
                        count,
                        points,
                        completion: None,
                    });
                }
                "complete" => {
                    let [id, ack] = rest else {
                        anyhow::bail!("Incomplete ACK")
                    };
                    let index = attempts
                        .get(&Uuid::parse_str(id)?)
                        .context("No pending delivery")?;
                    let attempt = &mut trace.attempts[*index];
                    ensure!(
                        attempt.completion.is_none()
                            && at >= attempt.time
                            && matches!(*ack, "0" | "1"),
                        "Actual acknowledgement did not name its pending delivery"
                    );
                    attempt.completion = Some((at, *ack == "1"));
                }
                "replace" => {
                    let (id, detail) =
                        rest.split_first().context("Missing replacement identity")?;
                    let [point, old, new] = counters(detail)?;
                    ensure!(
                        point > 0 && old <= 65535 && new <= 65535 && old != new,
                        "Invalid replacement"
                    );
                    let pending = if *id == "ready" {
                        None
                    } else {
                        Some(Uuid::parse_str(id)?)
                    };
                    trace
                        .replacements
                        .entry((point, old))
                        .or_default()
                        .push((at, pending, new));
                }
                _ => anyhow::bail!("Unexpected dirty workload boundary {event}"),
            }
            Ok(())
        })?;
        Ok(trace)
    }
}

#[derive(Deserialize)]
struct Ack {
    connection: u64,
    packet: u16,
    sent_ns: u64,
    broker_ack_ns: u64,
    ack_ns: u64,
    lane: u64,
    payload: String,
}

#[derive(Default)]
struct Broker {
    prefix: usize,
    tail: usize,
    groups: BTreeMap<Samples, (usize, usize)>,
}

impl Broker {
    fn read(
        path: &Path,
        device: &str,
        points: &BTreeMap<String, u64>,
        cutoff: u64,
        typed: bool,
    ) -> AnyhowResult<Self> {
        ensure!(
            cutoff > 0 && cutoff <= fs::metadata(path)?.len(),
            "Invalid MQTT acknowledgement prefix"
        );
        let mut broker = Self::default();
        let mut acknowledgements = BTreeSet::new();
        let mut bytes = 0;
        let mut boundary = false;
        let mut observed = false;
        records(path, |line, raw| {
            ensure!(line <= 200_000, "Too many dirty MQTT acknowledgements");
            bytes += raw.len() as u64 + 1;
            boundary |= bytes == cutoff;
            let ack: Ack = decode(raw.as_bytes())?;
            ensure!(
                ack.lane == 0
                    && ack.packet > 0
                    && ack.sent_ns > 0
                    && ack.sent_ns <= ack.broker_ack_ns
                    && ack.broker_ack_ns <= ack.ack_ns
                    && acknowledgements.insert((ack.connection, ack.packet, ack.sent_ns)),
                "Missing original dirty-work MQTT acknowledgement"
            );
            let payload: Value = decode(ack.payload.as_bytes())?;
            ensure!(
                payload.as_object().is_some_and(|v| v.len() == 1),
                "Unexpected device in dirty MQTT payload"
            );
            let mut all = BTreeSet::new();
            let mut signature = Samples::new();
            let mut active = 0;
            for block in payload[device].as_array().context("Wrong MQTT device")? {
                ensure!(
                    block["ts"].as_u64().is_some_and(|n| n > 0),
                    "Missing MQTT publish time"
                );
                for (key, value) in block["values"]
                    .as_object()
                    .context("Invalid dirty samples")?
                {
                    let id = *points.get(key).context("Unrelated dirty point")?;
                    ensure!(all.insert(id), "Repeated point across timestamps");
                    if typed {
                        ensure!(value.get("value").is_some(), "Missing typed value");
                    }
                    let sample: Sample = serde_json::from_value(value.clone())?;
                    if sample.observed() {
                        ensure!(
                            sample.value.is_some_and(|n| n <= 65535),
                            "Missing original UInt16 observation"
                        );
                        active += 1;
                    }
                    if typed || sample.observed() {
                        ensure!(
                            sample.value.is_none_or(|n| n <= 65535),
                            "Invalid original UInt16 observation"
                        );
                        signature.insert(id, sample);
                    }
                }
            }
            ensure!(!all.is_empty(), "Empty broker payload");
            if bytes <= cutoff {
                broker.prefix += 1;
                let scored = active > 0 && (typed || active == all.len());
                observed |= scored;
                if typed || scored {
                    broker.groups.entry(signature).or_insert((line, 0)).1 += 1;
                }
            } else {
                broker.tail += 1;
            }
            Ok(())
        })?;
        ensure!(
            boundary && observed,
            "Queue drain omitted a complete independent MQTT acknowledgement prefix"
        );
        Ok(broker)
    }

    /// Consume a disjoint packet cover atomically, never spend a partial match on failure.
    fn consume(&mut self, points: &Samples) -> usize {
        if let Some((_, pending)) = self.groups.get_mut(points) {
            if *pending > 0 {
                *pending -= 1;
                return 1;
            }
        }
        let mut fragments: Vec<_> = self
            .groups
            .iter()
            .filter(|(group, (_, n))| {
                *n > 0 && group.iter().all(|(id, val)| points.get(id) == Some(val))
            })
            .map(|(g, (i, _))| (*i, g))
            .collect();
        fragments.sort_unstable_by_key(|entry| entry.0);
        let mut accounted = BTreeSet::new();
        let mut selected = Vec::new();
        for (_, group) in fragments {
            if group.keys().any(|id| accounted.contains(id)) {
                continue;
            }
            accounted.extend(group.keys().copied());
            selected.push(group.clone());
            if accounted.len() == points.len() {
                break;
            }
        }
        if accounted.len() != points.len() {
            return 0;
        }
        for key in &selected {
            if let Some((_, pending)) = self.groups.get_mut(key) {
                *pending -= 1;
            }
        }
        selected.len()
    }
}

#[derive(Default, Serialize)]
struct Confirmation {
    delivered: Vec<(u64, u64, Uuid)>,
    proved: Vec<Uuid>,
    fragmented: usize,
}

impl Trace {
    fn confirmed(&self, dirty: &Published, broker: &mut Broker) -> AnyhowResult<Confirmation> {
        let mut proof = Confirmation::default();
        let mut witnessed = BTreeSet::new();
        for attempt in &self.attempts {
            let actual: Vec<_> = attempt
                .points
                .iter()
                .filter_map(|(&id, sample)| {
                    let pair = (id, sample.value?);
                    (sample.observed() && dirty.contains_key(&pair)).then_some(pair)
                })
                .collect();
            let packets = if attempt.count == attempt.points.len() as u64
                && matches!(attempt.completion, Some((_, true)))
            {
                broker.consume(&attempt.points)
            } else {
                0
            };
            if packets == 0 {
                ensure!(
                    actual.is_empty(),
                    "Original measured dirty delivery {} lacks an independent retained broker ACK",
                    attempt.id
                );
                continue;
            }
            if !attempt.points.values().any(|s| s.observed()) {
                continue;
            }
            proof.proved.push(attempt.id);
            proof.fragmented += usize::from(packets > 1 && !actual.is_empty());
            for pair in actual {
                ensure!(
                    dirty[&pair] <= attempt.time && witnessed.insert(pair),
                    "Duplicate or premature measured delivery"
                );
                proof.delivered.push((pair.0, pair.1, attempt.id));
            }
        }
        Ok(proof)
    }
}

fn physical(path: &Path, count: u64, hold: &Value, window: Window) -> AnyhowResult<BTreeSet<u64>> {
    let mut generations = BTreeSet::new();
    let mut first = None;
    let mut previous = None;
    let mut held = false;
    let mut frames = 0;
    let mut last = Value::Null;
    records(path, |line, raw| {
        ensure!(line <= 200_000, "Excessive Modbus trace");
        last = decode(raw.as_bytes())?;
        if line == 1 {
            ensure!(
                last["mode"] == "tcp" && last["library"] == "3.2.0",
                "Wrong independent Modbus peer"
            );
            return Ok(());
        }
        if last.get("function").is_none() {
            return Ok(());
        }
        frames += 1;
        let address = last["address"].as_u64().context("No Modbus register")?;
        let size = last["quantityOrValue"]
            .as_u64()
            .context("No register size")?;
        ensure!(
            last["function"] == 3
                && last["reads"] == frames
                && last["writes"] == 0
                && size > 0
                && address.checked_add(size).is_some_and(|n| n <= 1000),
            "Invalid physical response"
        );
        if last["unit"] == 1 && address == 0 && size >= count {
            let generation = last["generation"]
                .as_u64()
                .context("No physical generation")?;
            let value = last["firstValue"]
                .as_u64()
                .context("Missing initial register")?;
            let at = last["atNs"].as_u64().context("No physical timestamp")?;
            ensure!(
                value.checked_add(generation) == Some(65535)
                    && last["changedRegisters"] == count
                    && previous.is_none_or(|p| at > p),
                "Wrong physical generation"
            );
            if last["held"] == true {
                ensure!(
                    generation == generations.len() as u64 && generations.contains(&value),
                    "Value changed while held"
                );
                if !held {
                    ensure!(
                        last == hold["reply"]
                            && window.bounds(first.context("No physical change")?)?.end <= at,
                        "Peer held the physical input too early"
                    );
                    held = true;
                }
            } else {
                ensure!(
                    !held
                        && generation == generations.len() as u64 + 1
                        && generations.insert(value),
                    "Independent register generation resumed or repeated"
                );
                first.get_or_insert(at);
                previous = Some(at);
            }
        } else {
            ensure!(
                last.get("generation").is_none() && last.get("changedRegisters").is_none(),
                "Unrelated physical response changed"
            );
        }
        Ok(())
    })?;
    ensure!(
        held && last["active"] == 0 && last["reads"] == frames && last["writes"] == 0,
        "Physical input did not hold and retire"
    );
    Ok(generations)
}

impl Trace {
    fn superseded(
        &self,
        dirty: &Published,
        published: &Published,
        proof: &Confirmation,
    ) -> AnyhowResult<Vec<Value>> {
        let delivered = proof
            .delivered
            .iter()
            .map(|&(id, n, _)| (id, n))
            .collect::<BTreeSet<_>>();
        let allowed = proof.proved.iter().copied().collect::<BTreeSet<_>>();
        let mut pending = BTreeMap::new();
        let mut outcomes: BTreeMap<u64, Vec<(u64, u64, Uuid)>> = BTreeMap::new();
        for attempt in self.attempts.iter().filter(|a| allowed.contains(&a.id)) {
            pending.insert(attempt.id, attempt);
            for (&id, sample) in &attempt.points {
                if let Some(number) = sample.value.filter(|_| sample.observed()) {
                    outcomes
                        .entry(id)
                        .or_default()
                        .push((attempt.time, number, attempt.id));
                }
            }
        }
        let mut omitted = Vec::new();
        for (&key, &since) in dirty {
            if delivered.contains(&key) {
                continue;
            }
            let (point, value) = key;
            let mut replacement = None;
            for &(at, prior, new) in self.replacements.get(&key).into_iter().flatten() {
                if new >= value
                    || at < since
                    || published.get(&(point, new)).is_none_or(|&time| time > at)
                {
                    continue;
                }
                if let Some(id) = prior {
                    let Some(attempt) = pending.get(&id) else {
                        continue;
                    };
                    if !attempt.points.get(&point).is_some_and(|s| s.observed())
                        || attempt.time > at
                        || attempt.completion.is_none_or(|(end, _)| at > end)
                    {
                        continue;
                    }
                }
                if let Some((_, _, delivery)) =
                    outcomes
                        .get(&point)
                        .into_iter()
                        .flatten()
                        .find(|&&(when, n, _)| {
                            n <= new
                                && at <= when
                                && published
                                    .get(&(point, n))
                                    .is_some_and(|&time| since < time && time <= when)
                        })
                {
                    replacement = Some(json!([
                        point,
                        value,
                        prior.map_or_else(|| "ready".to_owned(), |id| id.to_string()),
                        new,
                        delivery
                    ]));
                    break;
                }
            }
            omitted.push(replacement.with_context(||format!("Changed point {point} value {value} has no witnessed latest-state replacement or broker ACK"))?);
        }
        Ok(omitted)
    }
}

fn timestamp(value: &Value) -> AnyhowResult<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .context("Invalid measurement timestamp")
}

pub(in crate::verify) fn measure(facts: &Value) -> AnyhowResult<Value> {
    let output = Path::new(
        facts["output"]
            .as_str()
            .context("No change trace directory")?,
    );
    let relay = Path::new(facts["broker"].as_str().context("Missing broker output")?);
    let channels = facts["channels"].as_array().context("Missing channels")?;
    let configured = facts["shape"]["points"]
        .as_u64()
        .context("No configured size")?;
    let changed = facts["shape"]["changed"]
        .as_u64()
        .context("No change count")?;
    ensure!(
        matches!(changed, 1 | 100) && matches!(configured, 1000 | 10000 | 100000),
        "Invalid dirty topology"
    );
    let window: Window = serde_json::from_value(facts["window"].clone())?;
    let typed = facts["typed"]
        .as_bool()
        .context("Unknown submission format")?;
    let device_name = "Modbus reference 1/1";
    let mut devices = BTreeSet::new();
    let mut original = None;
    for (i, channel) in channels.iter().enumerate() {
        for device in channel["roster"].as_array().context("Missing devices")? {
            let id = device["id"].as_u64().context("Invalid device")?;
            ensure!(devices.insert(id), "Repeated device");
            if i == 0 && device["name"] == device_name {
                ensure!(original.replace(id).is_none(), "Ambiguous dirty device");
            }
        }
    }
    let device = original.context("Missing original dirty device")?;
    let mut keys = BTreeMap::new();
    let mut ids = BTreeSet::new();
    let points: Vec<Value> = read_json(&output.join("dirty-points.json"))?;
    for row in points {
        let id = row["id"].as_u64().context("Missing point ID")?;
        let key = row["key"].as_str().context("Missing point key")?;
        ensure!(
            row["device_id"] == device
                && ids.insert(id)
                && keys.insert(key.to_owned(), id).is_none(),
            "Wrong dirty point owner"
        );
    }
    ensure!(
        keys.len() == 1000 && devices.len() as u64 == configured / 1000,
        "Wrong SQLite dirty inventory"
    );
    let keys_by_register = (0..1000)
        .map(|i| {
            keys.get(&format!("p1-0-{i}"))
                .copied()
                .context("Missing SQLite point")
        })
        .collect::<AnyhowResult<Vec<_>>>()?;
    let target = channels[0]["id"].as_u64().context("Missing channel")?;
    let hold: Value = read_json(&output.join("peer-hold.json"))?;
    let resources: Value = read_json(&output.join("process-resources.json"))?;
    ensure!(
        timestamp(&resources["end"]["monotonic_ns"])? <= timestamp(&hold["requested_ns"])?,
        "Early input hold"
    );
    let generations = physical(&output.join("channel-1-peer.jsonl"), changed, &hold, window)?;
    let trace = Trace::read(&output.join("dirty-delivery.tsv"), typed)?;
    let first = trace
        .commits
        .iter()
        .filter(|r| r.accepted > 0 && r.unavailable == 0)
        .map(|r| r.time)
        .min()
        .context("Missing measured dirty commit")?;
    let range = window.bounds(first)?;
    ensure!(
        trace.commits.iter().any(|c| c.time >= range.end),
        "Incomplete dirty window"
    );
    let mut all = BTreeSet::new();
    let mut committed = Vec::new();
    let mut dirty = Published::new();
    let mut published = Published::new();
    let mut accepted = 0;
    for row in &trace.commits {
        all.insert(row.id);
        if row.id[0] == target {
            for (&point, sample) in &row.points {
                if let Some(value) = sample.value {
                    published.insert((point, value), row.time);
                }
            }
        }
        if !range.contains(&row.time) {
            continue;
        }
        ensure!(row.unavailable == 0, "Unavailable batch in change window");
        total(&mut accepted, row.accepted)?;
        committed.push(row.id);
        if row.changed == 0 {
            continue;
        }
        let value = row
            .points
            .get(&keys_by_register[0])
            .and_then(|s| s.value)
            .context("No changed base register")?;
        ensure!(
            row.id[0] == target && row.changed == changed && generations.contains(&value),
            "Unmatched physical dirty coordinates"
        );
        for (i, &point) in keys_by_register.iter().take(changed as usize).enumerate() {
            let current = value
                .checked_sub(i as u64)
                .context("Invalid dirty registers")?;
            ensure!(
                row.points.get(&point).and_then(|s| s.value) == Some(current)
                    && dirty.insert((point, current), row.time).is_none(),
                "Wrong or repeated physical point value"
            );
        }
    }
    let offered = trace
        .offers
        .iter()
        .filter(|(_, at)| range.contains(at))
        .map(|(id, _)| id)
        .collect::<Vec<_>>();
    let ingress = &facts["ingress"];
    ensure!(
        !dirty.is_empty()
            && ingress["committed_batch_ids"]
                .as_array()
                .is_some_and(|ids| ids.len() == committed.len())
            && ingress["accepted"] == accepted
            && offered.iter().all(|id| all.contains(*id)),
        "Ingress and dirty publication identities differ"
    );
    let drained = facts["drained_bytes"].as_u64();
    ensure!(
        drained.is_some() || facts.get("drained_bytes") == Some(&Value::Null),
        "Invalid ACK drain cutoff"
    );
    let mut broker = Broker::read(
        relay,
        device_name,
        &keys,
        drained.unwrap_or(fs::metadata(relay)?.len()),
        typed,
    )?;
    let proof = trace.confirmed(&dirty, &mut broker)?;
    let omitted = trace.superseded(&dirty, &published, &proof)?;
    ensure!(
        !proof.delivered.is_empty(),
        "No physical changes were confirmed by MQTT"
    );
    let mut made = BTreeSet::new();
    let (mut envelopes, mut built, mut visited, mut selected) = (0, 0, 0, 0);
    for &[at, id, points, amount] in &trace.builds {
        if range.contains(&at) && points != 0 {
            made.insert(id);
            total(&mut envelopes, amount)?;
            total(&mut built, points)?;
        }
    }
    for &[at, count, waiting, picked] in &trace.scans {
        if range.contains(&at) {
            ensure!(waiting == 0, "Dirty selection is waiting");
            total(&mut visited, count)?;
            total(&mut selected, picked)?;
        }
    }
    ensure!(
        made == devices && visited > 0 && !trace.retries.iter().any(|at| range.contains(at)),
        "Incomplete snapshot builds, ready scans or retry disposition"
    );
    let acks = trace
        .attempts
        .iter()
        .filter(|a| matches!(a.completion, Some((_, true))))
        .count();
    Ok(
        json!({"accepted_points":accepted,"window_ns":range.end-range.start,"configured_points":configured,"confirmed_dirty_points":proof.delivered.len(),
        "offered_batch_ids":offered,"committed_batch_ids":committed,"changed_points":dirty.len(),"delivered_ids":proof.delivered,
        "superseded_ids":omitted,"actual_snapshot_builds":envelopes,"actual_snapshot_points":built,"actual_ready_visits":visited,
        "actual_selected_points":selected,"retry_due_count":0,"broker_acks":broker.prefix,"broker_acks_after_drain":broker.tail,
        "acknowledged_deliveries":if drained.is_none(){acks}else{proof.proved.len()},"host_acknowledged_deliveries_through_shutdown":acks,
        "fragmented_deliveries":proof.fragmented}),
    )
}

#[cfg(test)]
mod tests {
    use super::{samples, Broker, Published, Trace};
    use anyhow::{Context, Result as AnyhowResult};
    use serde_json::json;
    use std::{collections::BTreeMap, fs};
    use uuid::Uuid;

    const FIRST: &str = "cccccccc-0000-0000-0000-000000000001";
    const SECOND: &str = "cccccccc-0000-0000-0000-000000000002";

    fn ack(packet: u64, points: &[(&str, u64, bool)]) -> String {
        let mut values = json!({});
        for &(key, n, current) in points {
            values[key] = if current {
                json!({"updateKind":"observation","freshness":"current","value":n})
            } else {
                json!({"updateKind":"freshness","freshness":"recovering","value":n})
            };
        }
        let payload = json!({"meter":[{"ts":1234,"values":values}]});
        format!(
            "{}\n",
            json!({"connection":1,"lane":0,"packet":packet,"sent_ns":packet*3,"broker_ack_ns":packet*3+1,"ack_ns":packet*3+2,"payload":payload.to_string()})
        )
    }

    fn packets(lines: &str, cut: usize, typed: bool) -> AnyhowResult<Broker> {
        let work = tempfile::tempdir()?;
        let path = work.path().join("broker.jsonl");
        fs::write(&path, lines)?;
        let points = BTreeMap::from([("value".to_owned(), 8), ("state".to_owned(), 9)]);
        Broker::read(&path, "meter", &points, cut as u64, typed)
    }

    fn trace(text: &str, typed: bool) -> AnyhowResult<Trace> {
        let work = tempfile::tempdir()?;
        let path = work.path().join("trace.tsv");
        fs::write(&path, text)?;
        Trace::read(&path, typed)
    }

    #[test]
    fn offers_bound_the_commit_and_ready_scan() -> AnyhowResult<()> {
        let offer = "offer\t10\t1\t1\t1\t1\n";
        let commit = "commit\t11\t1\t1\t1\t1\t1000\t0\t1\t8=65534\n";
        let build = "build\t12\t3\t1000\t1\n";
        let events = format!(
            "{offer}{commit}{build}scan\t13\t1\t0\t1\nreplace\t14\tready\t8\t65534\t65533\n"
        );
        let actual = trace(&events, false)?;
        assert_eq!(actual.commits[0].points[&8].value, Some(65534));
        assert_eq!(actual.offers[&actual.commits[0].id], 10);
        assert_eq!(actual.scans, [[13, 1, 0, 1]]);
        assert_eq!(actual.replacements[&(8, 65534)], [(14, None, 65533)]);
        assert!(trace(&events[offer.len()..], false).is_err());
        assert!(trace(&events.replace("13\t1\t0\t1", "13\t1\t0\t2"), false).is_err());
        Ok(())
    }

    #[test]
    fn a_partial_match_never_spends_a_broker_packet() -> AnyhowResult<()> {
        let mut broker = Broker::default();
        broker
            .groups
            .insert(samples(&["1=25", "3=36"], false)?, (1, 1));
        broker.groups.insert(samples(&["2=30"], false)?, (2, 1));
        assert_eq!(
            broker.consume(&samples(&["1=25", "2=30", "3=99"], false)?),
            0
        );
        let set = samples(&["1=25", "2=30", "3=36"], false)?;
        assert_eq!(broker.consume(&set), 2);
        assert_eq!(broker.consume(&set), 0);
        Ok(())
    }

    #[test]
    fn only_the_matching_ack_before_drain_counts() -> AnyhowResult<()> {
        let events=format!("submit\t5\t{FIRST}\t1\t8=65534:observation:current\ncomplete\t6\t{FIRST}\t1\nsubmit\t25\t{SECOND}\t1\t8=65534:freshness:recovering\ncomplete\t26\t{SECOND}\t1\n");
        let trace = trace(&events, true)?;
        let delivered = ack(1, &[("value", 65534, true)]);
        let shutdown = ack(2, &[("value", 65534, false)]);
        let other = ack(3, &[("state", 65530, true)]);
        let mut broker = packets(&format!("{delivered}{shutdown}"), delivered.len(), true)?;
        let dirty = Published::from([((8, 65534), 4)]);
        let evidence = trace.confirmed(&dirty, &mut broker)?;
        assert_eq!(evidence.delivered, [(8, 65534, Uuid::parse_str(FIRST)?)]);
        assert_eq!(evidence.proved, [Uuid::parse_str(FIRST)?]);
        assert_eq!((broker.prefix, broker.tail), (1, 1));
        for (prefix, suffix) in [
            (&other, String::new()),
            (&format!("{other}{shutdown}"), String::new()),
            (&other, delivered),
        ] {
            let mut broker = packets(&format!("{prefix}{suffix}"), prefix.len(), true)?;
            assert!(trace.confirmed(&dirty, &mut broker).is_err());
        }
        Ok(())
    }

    #[test]
    fn mixed_samples_score_only_current_observations() -> AnyhowResult<()> {
        let events=format!("submit\t5\t{FIRST}\t2\t8=65534:observation:current\t9=65530:freshness:recovering\ncomplete\t6\t{FIRST}\t1\n");
        let trace_data = trace(&events, true)?;
        let frame = ack(1, &[("value", 65534, true), ("state", 65530, false)]);
        let dirty = Published::from([((8, 65534), 4), ((9, 65530), 3)]);
        let proof = trace_data.confirmed(&dirty, &mut packets(&frame, frame.len(), true)?)?;
        assert_eq!(proof.delivered, [(8, 65534, Uuid::parse_str(FIRST)?)]);
        let wrong = ack(1, &[("value", 65534, true), ("state", 65530, true)]);
        assert!(trace_data
            .confirmed(&dirty, &mut packets(&wrong, wrong.len(), true)?)
            .is_err());
        assert!(trace(&format!("submit\t5\t{FIRST}\t2\t8=65534\t9=65530\n"), true).is_err());
        Ok(())
    }

    #[test]
    fn mixed_submission_requires_each_pure_fragment_once() -> AnyhowResult<()> {
        let events=format!("submit\t8\t{FIRST}\t2\t8=65000:observation:current\t9=300:freshness:recovering\ncomplete\t9\t{FIRST}\t1\n");
        let source = ack(1, &[("value", 65000, true)]);
        let state = ack(2, &[("state", 300, false)]);
        let dirty = Published::from([((8, 65000), 4)]);
        let all = format!("{source}{state}");
        let mut broker = packets(&all, all.len(), true)?;
        let mixed = trace(&events, true)?;
        let proof = mixed.confirmed(&dirty, &mut broker)?;
        assert_eq!(proof.delivered, [(8, 65000, Uuid::parse_str(FIRST)?)]);
        assert_eq!(proof.fragmented, 1);
        assert!(broker.groups.values().all(|v| v.1 == 0));
        for input in [&source, &all] {
            assert!(mixed
                .confirmed(&dirty, &mut packets(input, source.len(), true)?)
                .is_err());
        }
        let both=trace(&format!("submit\t5\t{SECOND}\t1\t9=300:freshness:recovering\ncomplete\t6\t{SECOND}\t1\n{events}"),true)?;
        let reordered = format!("{state}{source}");
        assert!(both
            .confirmed(&dirty, &mut packets(&reordered, reordered.len(), true)?)
            .is_err());
        Ok(())
    }

    #[test]
    fn source_gap_preserves_the_stale_value_without_becoming_an_observation() -> AnyhowResult<()> {
        let supplied = samples(&["9=300:sourceGap:stale"], true)?;
        let sample = supplied.get(&9).context("missing source gap")?;
        assert!(!sample.observed());
        assert_eq!(sample.value, Some(300));
        assert!(samples(&["9=300:sourceGap:current"], true).is_err());
        Ok(())
    }

    #[test]
    fn scalar_reference_ignores_freshness_without_a_value() -> AnyhowResult<()> {
        let source = ack(1, &[("value", 65000, true)]);
        let state = ack(2, &[("state", 300, false)]).replace(",\\\"value\\\":300", "");
        assert!(!state.contains("300"));
        let all = format!("{source}{state}");
        let broker = packets(&all, source.len(), false)?;
        assert_eq!((broker.prefix, broker.tail), (1, 1));
        assert_eq!(broker.groups.len(), 1);
        assert!(broker.groups.contains_key(&samples(&["8=65000"], false)?));
        Ok(())
    }
}
