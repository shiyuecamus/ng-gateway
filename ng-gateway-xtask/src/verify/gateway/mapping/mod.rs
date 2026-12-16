//! Bind mapping compilation, allocation and encoding to the independent Kafka readback.
use self::lineage::History;
use super::{distribution, number, total};
use crate::verify::{evidence::records, kafka::partitions::ROUTES};
use anyhow::{ensure, Context, Result as AnyhowResult};
use chrono::DateTime;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

mod broker;
mod lineage;
pub(in crate::verify) mod round;
pub(in crate::verify) mod scans;

fn field(value: &Value, key: &str) -> AnyhowResult<u64> {
    value[key]
        .as_u64()
        .with_context(|| format!("Missing {key}"))
}
fn positive(value: &Value, key: &str) -> AnyhowResult<u64> {
    let n = field(value, key)?;
    ensure!(n > 0, "Expected positive {key}");
    Ok(n)
}
fn stamp(field: &Value) -> AnyhowResult<u64> {
    let text = field.as_str().context("Missing wire timestamp")?;
    ensure!(
        text.as_bytes().get(10) == Some(&b'T')
            && text.split_once('.').is_none_or(|(_, s)| s
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count()
                <= 9),
        "Invalid wire timestamp"
    );
    let value = DateTime::parse_from_rfc3339(text)?
        .timestamp_nanos_opt()
        .context("Mapped timestamp out of range")?;
    ensure!(value > 0, "Nonpositive wire timestamp");
    Ok(value as u64)
}
fn wire_state(row: &Value) -> AnyhowResult<u8> {
    match (row["updateKind"].as_str(), row["freshness"].as_str()) {
        (Some("observation"), Some("current")) => Ok(0),
        (Some("freshness"), Some("stale")) => Ok(1),
        (Some("freshness"), Some("recovering")) => Ok(2),
        _ => anyhow::bail!("Invalid freshness or observation"),
    }
}

#[derive(Default)]
struct Codec {
    plans: BTreeMap<u64, Value>,
    encodings: BTreeMap<u64, Value>,
}

impl Codec {
    fn read(path: &Path, points: u64, pid: u64, app: u64, compiled: bool) -> AnyhowResult<Self> {
        let mut data = Self::default();
        records(path, |line, text| {
            ensure!(
                text.len() < 512 && line <= 131_072,
                "Oversized mapping record"
            );
            let mut parts = text.split('\t');
            let event = if compiled {
                parts.next().context("Missing mapping event")?
            } else {
                "legacy"
            };
            let values = parts.map(number).collect::<AnyhowResult<Vec<_>>>()?;
            match (event, values.as_slice()) {
                ("compile", &[process, key, start, elapsed, success, calls, bytes]) => {
                    ensure!(process==pid&&key>0&&elapsed>0&&success==1&&calls>0&&calls<=bytes&&data.plans.insert(key,json!({"started_ns":start,"compile_ns":elapsed,"allocations":calls,"allocated_bytes":bytes})).is_none(),"Invalid or repeated compilation");
                }
                (
                    "encode",
                    &[process, seq, owner, count, key, start, elapsed, written, timestamp, first],
                ) => {
                    let plan = data.plans.get(&key).context("Missing prior activation")?;
                    ensure!(
                        process == pid
                            && owner == app
                            && (1..=points).contains(&count)
                            && elapsed > 0
                            && (1..=1048576).contains(&written)
                            && first > 0
                            && timestamp > 0
                            && field(plan, "started_ns")?
                                .checked_add(field(plan, "compile_ns")?)
                                .is_some_and(|end| end <= start),
                        "Invalid compiled encoding"
                    );
                    ensure!(data.encodings.insert(seq,json!({"points":count,"plan":key,"codec_started_ns":start,"elapsed_ns":elapsed,"written":written,"codec_timestamp_ms":timestamp,"first_point":first})).is_none(),"Duplicate encoding");
                }
                (
                    "legacy",
                    &[process, seq, owner, count, compilations, compile, elapsed, written],
                ) => {
                    ensure!(
                        process == pid
                            && owner == app
                            && seq == data.encodings.len() as u64
                            && count == points
                            && compilations <= 1
                            && (compile > 0) == (compilations == 1)
                            && compile <= elapsed
                            && (1..=1048576).contains(&written),
                        "Invalid reference encoder"
                    );
                    data.encodings.insert(seq,json!({"points":count,"compilations":compilations,"compile_ns":compile,"elapsed_ns":elapsed,"written":written}));
                }
                _ => anyhow::bail!("Malformed mapping record"),
            }
            Ok(())
        })?;
        ensure!(
            !data.encodings.is_empty()
                && data
                    .encodings
                    .keys()
                    .copied()
                    .eq(0..data.encodings.len() as u64),
            "Discontinuous mapping trace"
        );
        Ok(data)
    }
}

fn path<'a>(facts: &'a Value, name: &str) -> AnyhowResult<&'a Path> {
    Ok(Path::new(
        facts[name]
            .as_str()
            .with_context(|| format!("Missing {name} file"))?,
    ))
}

pub(in crate::verify) fn inspect(facts: &Value) -> AnyhowResult<Value> {
    let points = positive(facts, "points")?;
    ensure!(points <= 1000, "Unknown mapping size");
    let mut history = facts["lineage"]
        .as_str()
        .map(|p| History::read(Path::new(p), points as usize))
        .transpose()?;
    let compiled = history.is_some();
    match facts["kind"].as_str() {
        Some("selections") => {
            let mut graph = history.context("Missing mapped delivery trace")?;
            for row in facts["fragments"].as_array().context("Missing fragments")? {
                graph.broker(
                    row["route"].as_str().context("No route")?,
                    positive(row, "time")?,
                    row["values"].as_array().context("No samples")?,
                )?;
            }
            return if facts["finish"] == true {
                graph.finish()
            } else {
                Ok(graph.observer)
            };
        }
        Some("broker") => {
            let mut counts = json!({});
            for route in ROUTES {
                if facts["broker"][route].is_null() {
                    continue;
                }
                let data = broker::read(
                    path(&facts["broker"], route)?,
                    route,
                    points as usize,
                    true,
                    history.as_mut(),
                )?;
                counts[route] = json!([data.messages.len(), data.retained, data.physical]);
            }
            return if let Some(graph) = history {
                graph.finish()
            } else {
                Ok(counts)
            };
        }
        Some("codec") => {
            let data = Codec::read(
                path(facts, "timing")?,
                points,
                positive(facts, "pid")?,
                positive(facts, "app")?,
                true,
            )?;
            return Ok(json!({"records":data.encodings,"plans":data.plans}));
        }
        Some("measure") => {}
        _ => anyhow::bail!("Unknown mapping operation"),
    }
    let pid = positive(facts, "pid")?;
    let app = positive(facts, "app")?;
    let mut data = Codec::read(path(facts, "timing")?, points, pid, app, compiled)?;
    let mut streams = BTreeMap::new();
    let mut retained = 0;
    let mut physical = BTreeMap::new();
    let mut indexed = BTreeMap::new();
    for route in ROUTES {
        let mut stream = broker::read(
            path(&facts["broker"], route)?,
            route,
            points as usize,
            compiled,
            history.as_mut(),
        )?;
        physical.insert(route, stream.physical);
        retained += stream.retained;
        if compiled {
            for message in stream.messages.drain(..) {
                ensure!(
                    indexed
                        .insert((route, message.timestamp, message.point), message)
                        .is_none(),
                    "Repeated broker fragment identity"
                );
            }
        }
        streams.insert(route, stream.messages);
    }
    let mut plan_for = BTreeMap::new();
    let mut encodings = BTreeMap::new();
    if compiled {
        ensure!(
            data.plans.len() == 2,
            "Missing or repeated mapping activation"
        );
        let mut plans = data
            .plans
            .iter()
            .map(|(&id, row)| Ok((field(row, "started_ns")?, id)))
            .collect::<AnyhowResult<Vec<_>>>()?;
        plans.sort_unstable();
        ensure!(plans[0].0 < plans[1].0, "Ambiguous activation");
        for (route, (_, id)) in ROUTES.into_iter().zip(plans) {
            plan_for.insert(route, id);
        }
        for (&seq, row) in &data.encodings {
            let key = (
                field(row, "plan")?,
                field(row, "codec_timestamp_ms")?,
                field(row, "first_point")?,
            );
            ensure!(
                encodings.insert(key, seq).is_none(),
                "Ambiguous compiled mapping fragment identity"
            );
        }
    }
    let mut sequence = BTreeSet::new();
    let mut observed = BTreeMap::<_, Vec<Value>>::from([("a", vec![]), ("b", vec![])]);
    records(path(facts, "allocations")?, |index, text| {
        let columns: Vec<_> = text.split('\t').collect();
        ensure!(
            text.len() < 512 && index <= 131_072 && columns.len() == if compiled { 11 } else { 10 },
            "Invalid mapped allocation"
        );
        let numbers = columns[..8]
            .iter()
            .map(|s| number(s))
            .collect::<AnyhowResult<Vec<_>>>()?;
        let &[process, seq, owner, start, elapsed, count, bytes, status] = numbers.as_slice()
        else {
            anyhow::bail!("Malformed allocation")
        };
        let route = ROUTES
            .into_iter()
            .find(|&key| key == columns[8])
            .context("Unknown mapping route")?;
        let timestamp = number(columns[9])?;
        ensure!(
            pid == process
                && app == owner
                && ROUTES.contains(&route)
                && sequence.insert(seq)
                && status == 1
                && elapsed > 0
                && count > 0
                && count <= bytes,
            "Missing allocation identity"
        );
        let (message, encoding) = if compiled {
            let first = number(columns[10])?;
            (
                indexed
                    .remove(&(route, timestamp, first))
                    .context("Missing broker fragment")?,
                encodings
                    .remove(&(plan_for[route], timestamp, first))
                    .context("Missing encoding")?,
            )
        } else {
            (
                streams
                    .get_mut(route)
                    .and_then(|s| s.pop_front())
                    .context("A mapped delivery lost its encoder identity")?,
                seq,
            )
        };
        let mut item = data
            .encodings
            .remove(&encoding)
            .context("A mapped delivery lost its encoder identity")?;
        ensure!(
            timestamp == message.timestamp,
            "A mapped delivery lost its encoder identity"
        );
        ensure!(
            item["points"] == message.length
                && item["written"] == message.size
                && field(&item, "elapsed_ns")? <= elapsed,
            "Committed broker bytes differ from the original bounded encoding"
        );
        item["timestamp_ms"] = json!(timestamp);
        item["started_ns"] = json!(start);
        item["end_ns"] = json!(start.checked_add(elapsed).context("Clock overflow")?);
        item["allocations"] = json!(count);
        item["allocated_bytes"] = json!(bytes);
        item["payload_sha256"] = json!(message.sha256);
        item["physical_observation"] = json!(message.physical);
        observed.get_mut(route).context("Unknown route")?.push(item);
        Ok(())
    })?;
    ensure!(
        data.encodings.is_empty()
            && encodings.is_empty()
            && indexed.is_empty()
            && sequence.iter().copied().eq(0..sequence.len() as u64)
            && streams.values().all(|q| q.is_empty()),
        "Omitted broker or encoder result"
    );
    for rows in observed.values_mut() {
        rows.sort_by_key(|r| r["started_ns"].as_u64());
        ensure!(
            rows.first().is_some_and(
                |r| r["physical_observation"] == true && (compiled || r["compilations"] == 1)
            ),
            "Missing first physical cold encoding"
        );
    }
    let base = &observed["a"];
    let last = field(base.last().context("No initial route")?, "end_ns")?;
    ensure!(
        last <= field(&observed["b"][0], "started_ns")?,
        "Overlapping mapping revisions"
    );
    let start = field(&base[0], "end_ns")?
        .checked_add(5_000_000_000)
        .context("Warmup overflow")?;
    let end = start
        .checked_add(super::MEASUREMENT_NS)
        .context("Window overflow")?;
    let mut batches = BTreeMap::<u64, u64>::new();
    for row in base.iter().filter(|r| r["physical_observation"] == true) {
        let entry = batches.entry(field(row, "timestamp_ms")?).or_default();
        *entry = (*entry).max(field(row, "end_ns")?);
    }
    let mut compile = Vec::new();
    if compiled {
        for plan in data.plans.values() {
            compile.push(field(plan, "compile_ns")?);
        }
    }
    let mut elapsed = Vec::new();
    let mut totals = [0; 4];
    for item in base {
        if item["physical_observation"] != true
            || !(start..end).contains(&batches[&field(item, "timestamp_ms")?])
        {
            continue;
        }
        for (sum, key) in
            totals
                .iter_mut()
                .zip(["points", "allocations", "allocated_bytes", "written"])
        {
            total(sum, field(item, key)?)?;
        }
        elapsed.push(field(item, "elapsed_ns")?);
        if !compiled {
            compile.push(field(item, "compile_ns")?);
        }
    }
    ensure!(
        last >= end && totals[0] > 0,
        "Missing complete steady window"
    );
    let mut result = json!({"accepted_points":totals[0],"window_ns":super::MEASUREMENT_NS,"compile_latency_ns":distribution(compile)?,
        "compilation_source":if compiled{"activation"}else{"encoder"},"encode_latency_ns":distribution(elapsed)?,
        "allocation_count":totals[1],"allocated_bytes":totals[2],"copied_payload_bytes":totals[3],
        "observed_revisions":observed,"physical_records":physical,"newer_retained_observations":retained});
    if let Some(graph) = history {
        result["activations"] = json!(data.plans);
        result["delivery_coverage"] = graph.finish()?;
    } else {
        ensure!(retained==0||facts["complete_peer_scans"].as_u64().is_some_and(|v|v>=physical.values().sum::<usize>() as u64+retained as u64),"A mapped lifecycle notification does not preserve its latest physical observation without an independent read");
    }
    Ok(result)
}

#[cfg(test)]
#[path = "../../../../tests/unit/mapped_delivery.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../../tests/unit/mapping_history.rs"]
mod history_tests;
