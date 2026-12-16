//! Verify the independently consumed Kafka bytes in partition order.
use super::{field, lineage::History, positive, stamp, wire_state};
use crate::verify::evidence::{bounded_records, decode};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::Path,
};

pub(super) struct Payload {
    pub(super) timestamp: u64,
    pub(super) size: u64,
    pub(super) sha256: String,
    pub(super) physical: bool,
    pub(super) length: u64,
    pub(super) point: u64,
}
pub(super) struct Stream {
    pub(super) messages: VecDeque<Payload>,
    pub(super) retained: usize,
    pub(super) physical: usize,
}

pub(super) fn read(
    path: &Path,
    route: &str,
    points: usize,
    fragmented: bool,
    mut history: Option<&mut History>,
) -> AnyhowResult<Stream> {
    let mut messages = VecDeque::new();
    let mut identities = BTreeMap::new();
    let mut latest = BTreeMap::new();
    let mut retired = BTreeMap::new();
    let mut retained = BTreeSet::new();
    let mut groups = BTreeMap::<_, BTreeSet<u64>>::new();
    let mut full = 0;
    bounded_records(
        path,
        crate::verify::kafka::TOPIC_BYTES,
        1024 * 1024 + 1,
        |_, raw| {
            let body: Value = decode(raw.as_bytes())?;
            let mapped = &body["mapped"];
            let canonical = &body["samples"];
            let timestamp = positive(mapped, "batchTime")?;
            let values = canonical["values"]
                .as_array()
                .context("Missing canonical samples")?;
            let registers = mapped["registers"]
                .as_array()
                .context("Missing mapped registers")?;
            ensure!(
                mapped["points"] == values.len()
                    && !values.is_empty()
                    && values.len() <= points
                    && (fragmented || values.len() == points)
                    && registers.len() == values.len()
                    && mapped["revision"] == route
                    && canonical["kind"] == "telemetry"
                    && body["sampleContract"] == "boot",
                "Mapped revision, fragment size or observation identity mismatch"
            );
            let mut ids = BTreeSet::new();
            let mut keys = BTreeSet::new();
            let class = wire_state(&values[0])?;
            let physical = class == 0;
            for (sample, register) in values.iter().zip(registers) {
                let value = field(sample, "value")?;
                let point = positive(sample, "pointId")?;
                ensure!(
                    value < points as u64 && register == value && ids.insert(value),
                    "Mapped JSON changed the original Modbus register values"
                );
                ensure!(
                    sample["pointKey"] == format!("p1-0-{value}")
                        && keys.insert(point)
                        && identities
                            .insert(point, value)
                            .is_none_or(|prior| prior == value)
                        && identities.len() <= points,
                    "Mapped point identity changed"
                );
                ensure!(
                    wire_state(sample)? == class,
                    "Mixed physical and retirement notifications"
                );
                let original = (
                    sample
                        .get("receivedTime")
                        .context("Missing receivedTime")?
                        .clone(),
                    sample
                        .get("origin")
                        .context("Missing point origin")?
                        .clone(),
                );
                if physical {
                    ensure!(retired.is_empty(), "Mapped delivery after retirement");
                    latest.insert(point, original);
                } else {
                    let previous = latest.get(&point).context("No physical predecessor")?;
                    let data = &sample["dataTime"];
                    ensure!(
                        data["origin"] == "gatewayStateChanged",
                        "Wrong mapped retirement origin"
                    );
                    let current = (class, data["time"].clone(), original.clone());
                    if let Some((state, time, old)) = retired.insert(point, current) {
                        ensure!(
                            history.is_some()
                                && state != class
                                && stamp(&data["time"])? > stamp(&time)?
                                && old == original,
                            "Duplicated or regressing mapped freshness transition"
                        );
                    }
                    if previous != &original {
                        let changed = stamp(&data["time"])?;
                        let received = stamp(&original.0)?;
                        ensure!(stamp(&previous.0)?<=received&&received<=changed&&changed/1_000_000==timestamp,"A mapped lifecycle notification does not preserve its latest physical observation");
                        retained.insert(timestamp);
                    }
                }
            }
            if let Some(graph) = history.as_deref_mut() {
                graph.broker(route, timestamp, values)?;
            }
            if physical {
                if fragmented {
                    let seen = groups.entry(timestamp).or_default();
                    if history.is_none() {
                        ensure!(
                            seen.is_disjoint(&ids),
                            "Repeated point in mapped physical revision"
                        );
                        seen.append(&mut ids);
                    }
                } else {
                    full += 1;
                }
            }
            messages.push_back(Payload {
                timestamp,
                size: raw.len() as u64,
                sha256: hex::encode(Sha256::digest(raw.as_bytes())),
                physical,
                length: values.len() as u64,
                point: positive(&values[0], "pointId")?,
            });
            ensure!(messages.len() <= 131_072, "Excessive Kafka fragments");
            Ok(())
        },
    )?;
    let physical = if fragmented { groups.len() } else { full };
    ensure!(
        physical > 0
            && identities.len() == points
            && (history.is_some() || groups.values().all(|s| s.len() == points)),
        "Missing points or physical observations on route {route}"
    );
    Ok(Stream {
        messages,
        retained: retained.len(),
        physical,
    })
}
