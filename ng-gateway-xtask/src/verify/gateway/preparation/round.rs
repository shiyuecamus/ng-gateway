//! Check the four management cutoffs against physical session retirement and steady counters.
use super::{measure, positive, STAGES};
use crate::verify::{
    abi::digest,
    evidence::{decode, read_json, records},
    gateway::{samples, trials::count, Role},
    peers::modbus::VERSION,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const READS: &str = "ng_gateway_southward_point_read_total{";

/// Parse an integral Prometheus decimal without rounding a large counter through f64.
fn amount(raw: &str) -> AnyhowResult<u64> {
    ensure!(
        !raw.is_empty() && raw.len() <= 64,
        "Invalid point counter length"
    );
    let (digits, power) = match raw.split_once(['e', 'E']) {
        Some((base, exponent)) => (base, exponent.parse::<i32>()?),
        None => (raw, 0),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let digits = format!("{whole}{fraction}");
    ensure!(
        !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()),
        "Invalid point count"
    );
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Ok(0);
    }
    let displacement = power
        .checked_sub(i32::try_from(fraction.len())?)
        .context("Invalid exponent")?;
    if displacement < 0 {
        let zeroes = usize::try_from(displacement.unsigned_abs())?;
        let index = digits
            .len()
            .checked_sub(zeroes)
            .context("Nonintegral point count")?;
        ensure!(
            index > 0 && digits[index..].bytes().all(|c| c == b'0'),
            "Fractional accepted input"
        );
        return Ok(digits[..index].parse()?);
    }
    let multiplier = 10u64
        .checked_pow(displacement.unsigned_abs())
        .context("Counter overflow")?;
    digits
        .parse::<u64>()?
        .checked_mul(multiplier)
        .context("Point counter overflow")
}

fn accepted(path: &Path, channel: u64) -> AnyhowResult<u64> {
    let id = format!("channel_id=\"{channel}\"");
    let mut seen = BTreeSet::new();
    let mut total = 0u64;
    records(path, |_, line| {
        let Some(body) = line.strip_prefix(READS) else {
            return Ok(());
        };
        let (labels, sample) = body.split_once('}').context("Missing counter labels")?;
        let mut keys = BTreeMap::new();
        for pair in labels.split(',') {
            let (key, value) = pair
                .split_once('=')
                .context("Malformed point counter label")?;
            ensure!(keys.insert(key, value).is_none(), "Repeated counter label");
        }
        if labels.split(',').any(|v| v == id) && keys.get("result") == Some(&"\"success\"") {
            ensure!(
                seen.insert(
                    keys.iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect::<Vec<_>>()
                ),
                "Repeated point counter"
            );
            total = total
                .checked_add(amount(sample.trim())?)
                .context("Counter overflow")?;
        }
        Ok(())
    })?;
    ensure!(!seen.is_empty(), "Missing active input counter");
    Ok(total)
}

#[derive(Deserialize)]
struct Boundary {
    phase: String,
    configuration: Value,
    first_peer_read: u64,
    last_peer_read: u64,
    retired_peer_read: Option<u64>,
}

fn verify_phases(out: &Path, channel: u64, persistent: bool) -> AnyhowResult<()> {
    let phases: [Boundary; 4] = read_json(&out.join("preparation-phases.json"))?;
    let mut end = 0;
    let mut revisions = Vec::new();
    for (row, stage) in phases.iter().zip(STAGES) {
        let current = &row.configuration;
        let revision = count(&current["desiredRevision"])?;
        ensure!(
            row.phase == stage
                && current["state"] == "active"
                && current["channelId"] == channel
                && current["appliedRevision"] == current["desiredRevision"]
                && revision > 0
                && end < row.first_peer_read
                && row.first_peer_read <= row.last_peer_read
                && row.retired_peer_read.is_some() == (stage == "reconnect"),
            "Missing or overlapping preparation phase"
        );
        revisions.push(revision);
        end = row.last_peer_read;
    }
    let [initial, steady, reconnect, changed] = &phases;
    ensure!(
        revisions[0] == revisions[1] && revisions[1] == revisions[2] && revisions[3] > revisions[2],
        "Physical reconnect or durable revision changed the wrong generation"
    );
    let retired = reconnect.retired_peer_read.context("No reconnect cut")?;
    ensure!(
        (steady.last_peer_read..reconnect.first_peer_read).contains(&retired),
        "The old physical session crossed reconnect"
    );
    let mut reads = 0;
    let mut active = None;
    let mut edges = Vec::new();
    records(&out.join("channel-1-peer.jsonl"), |n, line| {
        let row: Value = decode(line.as_bytes())?;
        if n == 1 {
            ensure!(
                row["mode"] == "tcp" && row["library"] == VERSION,
                "Wrong independent peer"
            );
        } else if row.get("function").is_some() {
            reads += 1;
            samples::range(&row, 1, 1000, reads)?;
            ensure!(active == Some(1), "Read outside the live Modbus session");
        } else {
            let opened = count(&row["active"])?;
            ensure!(
                row["reads"] == reads && row["writes"] == 0 && opened <= 1,
                "Wrong Modbus connection state"
            );
            if persistent && (initial.first_peer_read..steady.last_peer_read).contains(&reads) {
                ensure!(
                    opened > 0,
                    "Steady state lost the original physical session"
                );
            }
            if (steady.last_peer_read..reconnect.first_peer_read).contains(&reads) {
                edges.push((reads, opened));
            }
            active = Some(opened);
        }
        Ok(())
    })?;
    ensure!(
        active == Some(0)
            && reads >= changed.last_peer_read
            && edges == [(retired, 0), (retired, 1)],
        "Independent Modbus peer did not reconnect exactly once at the registered cut"
    );
    Ok(())
}

pub(in crate::verify::gateway) fn read(
    out: &Path,
    report: &Value,
    role: Role,
    process: &Value,
    full: bool,
) -> AnyhowResult<Value> {
    let channel = count(&report["channels"][0]["id"])?;
    let candidate = role == Role::Candidate;
    let trace = out.join("preparation.tsv");
    let image = out.join("preparation-image.tsv");
    let available = candidate && (full || image.try_exists()?);
    ensure!(
        report["scope"] == "collection_prepare_observation"
            && report["preparation_sha256"] == digest(&trace)?
            && if available {
                report["preparation_image_sha256"] == digest(&image)?
            } else {
                report.get("preparation_image_sha256").is_none() && !image.try_exists()?
            },
        "Changed preparation source or allocator trace"
    );
    let mut facts = measure(
        &json!({"role":role,"persistent":candidate,"full":full,"path":trace,
        "image":available.then_some(image)}),
    )?;
    verify_phases(out, channel, candidate)?;
    let throughput: Value = read_json(&out.join("preparation-throughput.json"))?;
    let start = positive(
        throughput["started_ns"]
            .as_str()
            .context("Missing steady clock")?,
    )?;
    let end = positive(
        throughput["finished_ns"]
            .as_str()
            .context("Missing steady clock")?,
    )?;
    let first = out.join("steady-start.prom");
    let last = out.join("steady-end.prom");
    let count_delta = accepted(&last, channel)?
        .checked_sub(accepted(&first, channel)?)
        .context("Counter reset")?;
    ensure!(
        count_delta > 0
            && throughput["accepted_samples"] == count_delta
            && start < end
            && count(&process["start"]["monotonic_ns"])? <= start
            && end <= count(&process["end"]["monotonic_ns"])?,
        "Preparation throughput lies outside its process interval or differs from raw counters"
    );
    facts["throughput"] = json!({"accepted_samples":count_delta,"window_ns":end-start});
    facts["thermal_observations"] = json!([
        process["start"]["thermal_state"],
        process["end"]["thermal_state"]
    ]);
    facts["process_resources"] = process.clone();
    facts["preparation_sha256"] = report["preparation_sha256"].clone();
    facts["counters_sha256"] = json!([digest(&first)?, digest(&last)?]);
    if available {
        facts["preparation_image_sha256"] = report["preparation_image_sha256"].clone();
    }
    Ok(facts)
}
