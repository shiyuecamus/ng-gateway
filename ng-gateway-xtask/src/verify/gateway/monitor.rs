//! Observe the original per-reader generation, body, acknowledgement and retirement.
use super::{distribution, ingress, number, records, total, ReferenceProtocol, Role, Window};
use crate::verify::evidence::read_json;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
use uuid::Uuid;

#[derive(Deserialize)]
struct Readback {
    number: usize,
    id: String,
    sequence: String,
    subscribed: bool,
    unsubscribed: bool,
    close: u16,
    error: Value,
    batches: Vec<Batch>,
}

#[derive(Deserialize)]
struct Batch {
    sequence: String,
    bytes: u64,
    value: Option<u64>,
    received_ns: String,
    evidence: Option<Fragment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fragment {
    activation_generation: String,
    subscription_id: Uuid,
    transfer_id: Uuid,
    part: u32,
    total: u32,
    offset: u32,
    entries: u32,
    state: String,
    base_version: Option<String>,
    version: String,
}

struct Applied {
    subscription: Uuid,
    transfer: Uuid,
    part: u32,
    state: String,
    generation: u64,
    version: u64,
}

#[derive(PartialEq)]
struct Position {
    transfer: Uuid,
    base: Option<u64>,
    target: u64,
    total: u32,
    part: u32,
    offset: u32,
}
#[derive(Default)]
struct Coverage {
    selection: Option<(Uuid, u64)>,
    transfers: BTreeSet<Uuid>,
    pending: Option<Position>,
    applied: Option<u64>,
}
impl Coverage {
    fn check(&mut self, source: &Fragment, ack: &Applied, has_value: bool) -> AnyhowResult<()> {
        let generation = number(&source.activation_generation)?;
        let target = number(&source.version)?;
        let base = source.base_version.as_deref().map(number).transpose()?;
        ensure!(
            generation.to_string() == source.activation_generation
                && target.to_string() == source.version
                && base.map(|v| v.to_string()) == source.base_version,
            "Noncanonical monitor version"
        );
        let position = Position {
            transfer: source.transfer_id,
            base,
            target,
            total: source.total,
            part: source.part,
            offset: source.offset,
        };
        let subscription = (source.subscription_id, generation);
        ensure!(
            generation > 0
                && self.selection.get_or_insert(subscription) == &subscription
                && base.is_none_or(|base| Some(base) == self.applied)
                && self.applied.is_none_or(|old| target > old)
                && source.total <= 100_000
                && source.part < 4096
                && (source.entries != 0 || source.total == 0 && source.part == 0 && base.is_none()),
            "Monitor range, generation or applied version changed"
        );
        if self.pending.is_none() {
            ensure!(
                self.transfers.insert(source.transfer_id) && source.offset == 0 && source.part == 0,
                "Reused or incomplete monitor transfer"
            );
        } else {
            ensure!(
                self.pending.as_ref() == Some(&position),
                "Monitor continuation does not cover its predecessor"
            );
        }
        let end = source
            .offset
            .checked_add(source.entries)
            .context("Monitor coverage overflow")?;
        ensure!(end <= source.total, "Excessive monitor coverage");
        if end == source.total {
            ensure!(
                source.state == "applied",
                "Complete transfer lacks application receipt"
            );
            self.applied = Some(target);
            self.pending = None;
        } else {
            ensure!(
                source.state == "staged" && !has_value,
                "Partial transfer published a value"
            );
            self.pending = Some(Position {
                part: source.part + 1,
                offset: end,
                ..position
            });
        }
        ensure!(
            ack.subscription == source.subscription_id
                && ack.transfer == source.transfer_id
                && ack.part == source.part
                && ack.state == source.state
                && (ack.generation, ack.version)
                    == self.applied.map_or((0, 0), |v| (generation, v)),
            "Independent browser and Host applied cursors disagree"
        );
        Ok(())
    }
}

#[derive(Default)]
struct Transport {
    generation: Option<(u64, u64)>,
    bodies: Vec<Body>,
    closed: bool,
    last: u64,
}

pub(super) struct Reader {
    pub(super) generation: u64,
    pub(super) bodies: Vec<Body>,
    received: usize,
    acknowledged: usize,
    close: u16,
    unsubscribed: bool,
    subscribed: bool,
    closed: bool,
}

pub(super) struct Body {
    at: u64,
    size: u64,
    capacity: u64,
    ack: Option<u64>,
    receipt: Option<Applied>,
    pub(super) value: Option<u64>,
}

pub(super) fn clients(directory: &Path, role: Role, count: usize) -> AnyhowResult<Vec<Reader>> {
    ensure!(count <= 128, "Unexpected monitor subscriber scale");
    let mut sessions: Vec<_> = (0..count).map(|_| Transport::default()).collect();
    let mut instances = BTreeSet::new();
    records(&directory.join("monitor-transport.tsv"), |_, row| {
        let mut columns = row.split('\t');
        let event = columns.next().context("Missing monitor event")?;
        let fields = columns.take(12).collect::<Vec<_>>();
        ensure!(fields.len() >= 4, "Incomplete monitor observation row");
        let at = number(fields[0])?;
        let id: usize = number(fields[1])?.try_into()?;
        let arm = (number(fields[2])?, number(fields[3])?);
        let session = sessions.get_mut(id).context("Unknown monitor reader")?;
        ensure!(
            at >= session.last && arm.0 > 0 && !session.closed,
            "Reordered or retired monitor client"
        );
        session.last = at;
        if event == "subscribed" {
            ensure!(
                fields.len() == 4
                    && session.generation.replace(arm).is_none()
                    && instances.insert(arm.0),
                "Repeated monitor subscription"
            );
            return Ok(());
        }
        ensure!(
            session.generation == Some(arm) && fields.len() > 4,
            "Transport result belongs to another subscription generation"
        );
        let seq: usize = number(fields[4])?.try_into()?;
        match event {
            "encoded" => {
                ensure!(
                    fields.len() == 8
                        && seq == session.bodies.len() + 1
                        && seq <= 192
                        && number(fields[5])? == 1,
                    "Missing or repeated monitor body"
                );
                let size = number(fields[6])?;
                let capacity = number(fields[7])?;
                ensure!(size > 0 && size <= capacity, "Oversized encoded body");
                session.bodies.push(Body {
                    at,
                    size,
                    capacity,
                    ack: None,
                    receipt: None,
                    value: None,
                });
            }
            "acked" => {
                let body = session
                    .bodies
                    .get_mut(seq.checked_sub(1).context("Zero ACK")?)
                    .context("Unknown monitor ACK")?;
                ensure!(
                    fields.len() == if role == Role::Baseline { 5 } else { 11 }
                        && body.ack.replace(at).is_none()
                        && body.at <= at,
                    "Duplicate or invalid ACK"
                );
                if role == Role::Candidate {
                    body.receipt = Some(Applied {
                        subscription: fields[5].parse()?,
                        transfer: fields[6].parse()?,
                        part: number(fields[7])?.try_into()?,
                        state: fields[8].into(),
                        generation: number(fields[9])?,
                        version: number(fields[10])?,
                    });
                }
            }
            "closed" => {
                ensure!(
                    fields[5..] == ["false", "true"] && seq == session.bodies.len(),
                    "Monitor transport did not retire normally"
                );
                session.closed = true;
            }
            _ => anyhow::bail!("Unknown transport event {event}"),
        }
        Ok(())
    })?;
    let readers: Vec<Readback> = read_json(&directory.join("monitor-clients.json"))?;
    ensure!(readers.len() == count, "Missing registered monitor clients");
    let mut result = Vec::with_capacity(count);
    let prefix = match role {
        Role::Baseline => ReferenceProtocol::read()?.monitor_prefix,
        Role::Candidate => "foundation-".to_owned(),
    };
    for (ordinal, (mut session, reader)) in sessions.into_iter().zip(readers).enumerate() {
        ensure!(session.closed && !session.bodies.is_empty(),"The real monitor trace omitted a publication, authorized client, or transport retirement");
        ensure!(
            reader.number == ordinal
                && reader.id == format!("{prefix}{ordinal}")
                && reader.subscribed
                && reader.unsubscribed
                && reader.error.is_null()
                && reader.close == 1000
                && reader.sequence == session.bodies.len().to_string()
                && reader.batches.len() == session.bodies.len(),
            "Invalid identity or incomplete retirement for monitor reader {ordinal}"
        );
        let mut previous = 0;
        let received = reader.batches.len();
        let mut coverage = Coverage::default();
        for (n, (batch, body)) in reader
            .batches
            .into_iter()
            .zip(session.bodies.iter_mut())
            .enumerate()
        {
            let now = number(&batch.received_ns)?;
            ensure!(
                batch.sequence == (n + 1).to_string()
                    && batch.bytes == body.size
                    && now >= previous
                    && body.ack.is_some(),
                "Independent client bytes or ACK do not match their original encoded sequence"
            );
            match (role, batch.evidence, body.receipt.as_ref()) {
                (Role::Candidate, Some(fragment), Some(ack)) => {
                    ensure!(body.size <= 1048576, "Monitor application limit exceeded");
                    coverage.check(&fragment, ack, batch.value.is_some())?;
                }
                (Role::Baseline, None, None) => {}
                _ => anyhow::bail!("Incomplete independent application evidence"),
            }
            previous = now;
            body.value = batch.value;
        }
        ensure!(
            coverage.pending.is_none(),
            "Reader retired with an outstanding transfer"
        );
        result.push(Reader {
            generation: session.generation.context("Missing subscription")?.0,
            received,
            acknowledged: session
                .bodies
                .iter()
                .filter(|body| body.ack.is_some())
                .count(),
            close: reader.close,
            subscribed: reader.subscribed,
            unsubscribed: reader.unsubscribed,
            closed: session.closed,
            bodies: session.bodies,
        });
    }
    Ok(result)
}

pub(super) fn physical(path: &Path, registers: u64) -> AnyhowResult<BTreeMap<u64, u64>> {
    let mut stimuli = BTreeMap::new();
    let mut last = None;
    let mut previous = None;
    records(path, |n, line| {
        let entry: Value = serde_json::from_str(line)?;
        if n == 1 {
            ensure!(
                entry["library"] == "3.2.0",
                "Unexpected original Modbus peer"
            );
            return Ok(());
        }
        if entry.get("function").is_some() {
            let reads = stimuli.len() as u64 + 1;
            let value = 65535u64
                .checked_sub(reads)
                .context("Invalid original generation")?;
            let instant = entry["atNs"]
                .as_u64()
                .context("Missing physical response time")?;
            ensure!(
                entry["function"] == 3
                    && entry["unit"] == 1
                    && entry["address"] == 0
                    && entry["quantityOrValue"] == registers
                    && entry["reads"] == reads
                    && entry["generation"] == reads
                    && entry["changedRegisters"] == registers
                    && entry["firstValue"] == value
                    && previous.is_none_or(|v| instant > v),
                "Independent Modbus response did not contain the registered original generation"
            );
            previous = Some(instant);
            stimuli.insert(value, instant);
        }
        last = Some(entry);
        Ok(())
    })?;
    ensure!(
        !stimuli.is_empty()
            && last.is_some_and(|v| v["active"] == 0
                && v["writes"] == 0
                && v["reads"] == stimuli.len()),
        "The original Modbus peer did not drain or retain its complete trace"
    );
    Ok(stimuli)
}

pub(super) fn measure(
    directory: &Path,
    role: Role,
    count: usize,
    window: Window,
) -> AnyhowResult<Value> {
    let ingress = ingress::measure(&directory.join("ingress.tsv"), window)?;
    ensure!(
        ingress["failed"] == 0 && ingress["committed_batch_ids"].is_array(),
        "Incomplete committed ingress evidence"
    );
    let samples = physical(&directory.join("channel-1-peer.jsonl"), 1)?;
    let sessions = clients(directory, role, count)?;
    let mut first = None;
    for session in &sessions {
        let at = session
            .bodies
            .iter()
            .find(|body| body.value.is_some())
            .context("Every monitor must receive an actual published value")?
            .at;
        first = Some(first.map_or(at, |old: u64| old.min(at)));
    }
    let bounds = window.bounds(first.unwrap_or_default())?;
    let mut observations = Vec::with_capacity(count);
    let mut received = 0;
    for (id, reader) in sessions.into_iter().enumerate() {
        ensure!(
            reader.bodies.last().is_some_and(|b| b.at >= bounds.end),
            "The monitor reader did not cover the full window"
        );
        let mut delays = Vec::new();
        let mut values = BTreeSet::new();
        let (mut bytes, mut capacity) = (0, 0);
        let sequences = reader.bodies.len();
        let mut measured_received = 0;
        for body in reader.bodies {
            ensure!(
                body.value.is_none_or(|v| samples.contains_key(&v)),
                "An authorized payload has no independent physical input"
            );
            if bounds.contains(&body.at) {
                values.insert(
                    body.value
                        .context("A measured body lost the point sample")?,
                );
                measured_received += 1;
                total(&mut bytes, body.size)?;
                total(&mut capacity, body.capacity)?;
                delays.push(body.ack.context("Missing original ACK")? - body.at);
            }
        }
        let accepted = delays.len();
        received += accepted;
        observations.push(json!({"client":id,"generation":reader.generation,"accepted":accepted,
            "distinct_values":values.len(),"encoded_body_bytes":bytes,"encoded_body_capacity":capacity,
            "ack_ns":distribution(delays)?,"disconnects":0,
            "measured_received":measured_received,"measured_acks":accepted,
            "final_sequence":sequences,"received_batches":reader.received,"acked_batches":reader.acknowledged,
            "subscribed":reader.subscribed,"unsubscribed":reader.unsubscribed,
            "close_code":reader.close,"transport_retired":reader.closed}));
    }
    let accepted = if count == 0 {
        ingress["accepted"].clone()
    } else {
        json!(received)
    };
    let proof = json!({"ingress":ingress,"accepted_points":accepted,"window_ns":bounds.end-bounds.start,"published_points":ingress["accepted"],"clients":observations});
    verify_summary(&proof, count)?;
    Ok(proof)
}

/// The actor opens one authorized connection at a time and the observer starts
/// its instance sequence at one. A disconnected reader is never substituted.
pub(super) fn verify_summary(observed: &Value, count: usize) -> AnyhowResult<()> {
    ensure!(
        matches!(count, 0 | 1 | 32 | 128),
        "Unknown monitor topology"
    );
    let clients = observed["clients"]
        .as_array()
        .context("Missing client inventory")?;
    ensure!(
        clients.len() == count,
        "Expected {count} clients, found {}",
        clients.len()
    );
    let ingress = &observed["ingress"];
    let published = observed["published_points"]
        .as_u64()
        .context("Missing publication count")?;
    ensure!(
        published > 0
            && ingress["accepted"] == published
            && ingress["failed"] == 0
            && ingress["duration_ns"] == observed["window_ns"]
            && observed["window_ns"] == super::MEASUREMENT_NS,
        "Monitor and committed ingress disagree"
    );
    let mut accepted = if count == 0 { published } else { 0 };
    for (index, client) in clients.iter().enumerate() {
        ensure!(
            client["client"] == index && client["generation"] == index + 1,
            "Missing, duplicate or wrong-generation client {index}"
        );
        let bodies = client["accepted"]
            .as_u64()
            .with_context(|| format!("Client {index} has no acknowledged samples"))?;
        let bytes = client["encoded_body_bytes"]
            .as_u64()
            .context("Missing encoded bytes")?;
        ensure!(
            (1..=192).contains(&bodies)
                && bodies <= published
                && client["distinct_values"]
                    .as_u64()
                    .is_some_and(|n| (1..=bodies).contains(&n))
                && bytes >= bodies
                && client["encoded_body_capacity"]
                    .as_u64()
                    .is_some_and(|n| n >= bytes)
                && client["disconnects"] == 0,
            "Invalid accepted count, size or disconnect for client {index}"
        );
        let mut previous = 0;
        for key in ["p50_ns", "p95_ns", "p99_ns", "p100_ns"] {
            let delay = client["ack_ns"][key]
                .as_u64()
                .with_context(|| format!("Client {index} missing ACK latency {key}"))?;
            ensure!(
                delay > 0 && delay >= previous,
                "Invalid ACK latency for client {index}"
            );
            previous = delay;
        }
        let last = client["final_sequence"]
            .as_u64()
            .context("Missing terminal sequence")?;
        ensure!(
            last > bodies
                && last <= 192
                && client["received_batches"] == last
                && client["acked_batches"] == last
                && client["measured_received"] == bodies
                && client["measured_acks"] == bodies
                && client["subscribed"] == true
                && client["unsubscribed"] == true
                && client["close_code"] == 1000
                && client["transport_retired"] == true,
            "Client {index} lacks matching receive, ACK or transport retirement"
        );
        total(&mut accepted, bodies)?;
    }
    ensure!(
        observed["accepted_points"] == accepted,
        "WebSocket client contributions do not match the accepted total"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn original_transport_and_application_must_match_at_each_continuation() -> AnyhowResult<()> {
        let dir = tempfile::tempdir()?;
        let subscription = Uuid::from_u128(700);
        let transfer = Uuid::from_u128(902);
        let records=format!("subscribed\t1\t0\t7\t9\nencoded\t2\t0\t7\t9\t1\t1\t500\t512\nacked\t4\t0\t7\t9\t1\t{subscription}\t{transfer}\t0\tstaged\t0\t0\nencoded\t5\t0\t7\t9\t2\t1\t400\t512\nacked\t7\t0\t7\t9\t2\t{subscription}\t{transfer}\t1\tapplied\t1\t10\nclosed\t8\t0\t7\t9\t2\tfalse\ttrue\n");
        let evidence = |part: u32, state: &str| json!({"subscription_id":subscription,"transfer_id":transfer,"part":part,"offset":part,"entries":1,"total":2,"state":state,"version":"10","base_version":null,"activation_generation":"1"});
        let observations = json!([{"number":0,"id":"foundation-0","sequence":"2","subscribed":true,"unsubscribed":true,"error":null,"close":1000,"batches":[
            {"sequence":"1","bytes":500,"value":null,"received_ns":"3","evidence":evidence(0,"staged")},
            {"sequence":"2","bytes":400,"value":17,"received_ns":"6","evidence":evidence(1,"applied")}
        ]}]);
        let transport = dir.path().join("monitor-transport.tsv");
        let readback = dir.path().join("monitor-clients.json");
        fs::write(&readback, serde_json::to_vec(&observations)?)?;
        for corrupt in [
            records.replace("staged\t0\t0", "staged\t1\t10"),
            records.replace("applied\t1\t10", "applied\t1\t9"),
            records.replace("\t1\tapplied", "\t0\tapplied"),
            records.replace(&transfer.to_string(), &Uuid::from_u128(903).to_string()),
        ] {
            fs::write(&transport, corrupt)?;
            assert!(clients(dir.path(), Role::Candidate, 1).is_err());
        }
        fs::write(transport, records)?;
        assert_eq!(clients(dir.path(), Role::Candidate, 1)?[0].acknowledged, 2);
        for (field, value) in [
            ("version", json!("010")),
            ("offset", json!(2)),
            ("total", json!(3)),
            ("part", json!(0)),
            ("state", json!("staged")),
        ] {
            let mut actual = observations.clone();
            actual[0]["batches"][1]["evidence"][field] = value;
            fs::write(&readback, serde_json::to_vec(&actual)?)?;
            assert!(clients(dir.path(), Role::Candidate, 1).is_err());
        }
        Ok(())
    }
}
