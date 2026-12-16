//! Check durable admission, independent read coverage and the process that owned a window.
use super::{
    admission::{self, Counters},
    ingress::{Trace, TraceSet},
    trials::count,
    workbook::{Input, Originals},
    Window, MEASUREMENT_NS,
};
use crate::verify::{
    abi::digest,
    evidence::{bounded_records, decode, read_json},
    peers::modbus::VERSION,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    channel_id: u64,
    devices: u64,
    points: u64,
}

const BANK: u64 = 1000;
const MAX_READ: u64 = super::HOLDING_REGISTERS_PER_READ as u64;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Station {
    unit: u64,
    registers: u64,
    reads: u64,
    register_values: u64,
    complete_scans: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PhysicalChannel {
    channel: u32,
    channel_id: u64,
    workbook_sha256: String,
    pub(super) reads: u64,
    pub(super) complete_scans: u64,
    pub(super) trace_sha256: String,
    stations: Vec<Station>,
}

impl PhysicalChannel {
    /// The smallest complete scan is bounded by the least-covered register in each slave.
    /// Overlapping reads contribute to traffic but cannot compensate for a missing bank.
    fn check(&self, points: u64) -> AnyhowResult<()> {
        let mut reads = 0u64;
        let slaves = points.div_ceil(BANK);
        ensure!(
            self.stations.len() as u64 == slaves && self.complete_scans > 0,
            "Missing physical station or complete scan"
        );
        for (i, station) in self.stations.iter().enumerate() {
            let registers = (points - i as u64 * BANK).min(BANK);
            let minimum = station
                .complete_scans
                .checked_mul(registers)
                .context("Scan count overflow")?;
            let capacity = station
                .reads
                .checked_mul(registers.min(MAX_READ))
                .context("Read count overflow")?;
            ensure!(
                station.unit == i as u64 + 1
                    && station.registers == registers
                    && station.complete_scans >= self.complete_scans
                    && (minimum.max(station.reads)..=capacity).contains(&station.register_values),
                "Impossible physical station coverage or read volume"
            );
            reads = reads
                .checked_add(station.reads)
                .context("Physical read count overflow")?;
        }
        ensure!(
            self.reads == reads
                && self
                    .stations
                    .iter()
                    .any(|s| s.complete_scans == self.complete_scans),
            "Physical channel does not summarize its station measurements"
        );
        Ok(())
    }

    pub(super) fn review(
        samples: &Value,
        input: Input,
        books: &Originals,
    ) -> AnyhowResult<Vec<Self>> {
        let rows = Vec::<Self>::deserialize(samples)?;
        let (channels, points) = input.layout()?;
        ensure!(
            rows.len() == channels as usize,
            "Missing or extra physical channel"
        );
        let mut selected = BTreeSet::new();
        for (index, row) in rows.iter().enumerate() {
            ensure!(
                row.channel as usize == index + 1
                    && row.channel_id > 0
                    && selected.insert(row.channel_id)
                    && row.workbook_sha256 == books.identity(input, row.channel)?,
                "Unbound or repeated physical channel"
            );
            row.check(points.into())?;
        }
        Ok(rows)
    }
}

pub(super) struct Inventory {
    channels: BTreeSet<u64>,
    pub(super) reads: Vec<PhysicalChannel>,
}

/// The ten devices of the dense input own different slave addresses. A response must
/// be contained entirely in a single selected slave's register bank.
pub(super) fn range(row: &Value, slaves: u64, registers: u64, ordinal: u64) -> AnyhowResult<()> {
    ensure!(
        row["function"] == 3
            && row["writes"] == 0
            && row["reads"] == ordinal
            && row["unit"]
                .as_u64()
                .is_some_and(|n| (1..=slaves).contains(&n))
            && row["address"]
                .as_u64()
                .zip(row["quantityOrValue"].as_u64())
                .is_some_and(|(start, len)| (1..=MAX_READ).contains(&len)
                    && start.checked_add(len).is_some_and(|end| end <= registers)),
        "Original reference field data differs from its read-only sequence"
    );
    Ok(())
}

fn replies(
    path: &Path,
    port: Option<u64>,
    input: &Value,
    channel_id: u64,
) -> AnyhowResult<PhysicalChannel> {
    let points = count(&input["point_rows"])?;
    ensure!(
        (1..=10_000).contains(&points),
        "Unexpected physical bank size"
    );
    let registers = points.min(BANK);
    let slaves = points.div_ceil(BANK);
    let mut stations = (1..=slaves)
        .map(|unit| Station {
            unit,
            registers: (points - (unit - 1) * BANK).min(BANK),
            reads: 0,
            register_values: 0,
            complete_scans: 0,
        })
        .collect::<Vec<_>>();
    let mut reads = 0u64;
    let mut last = None;
    let mut retired = false;
    let mut coverage = vec![0i64; usize::try_from(points)? + 1];
    bounded_records(path, 64 * 1024 * 1024, 512, |index, line| {
        let row: Value = decode(line.as_bytes())?;
        if index == 1 {
            ensure!(
                row["library"] == VERSION
                    && row["mode"] == "tcp"
                    && row["port"]
                        .as_u64()
                        .is_some_and(|n| (1..=65535).contains(&n) && port.is_none_or(|p| p == n)),
                "Wrong independent Modbus source"
            );
        } else if row.get("function").is_some() {
            reads += 1;
            range(&row, slaves, registers, reads)?;
            let at = count(&row["atNs"])?;
            ensure!(
                at > 0 && last.is_none_or(|prior| at > prior),
                "Unordered physical responses"
            );
            last = Some(at);
            retired = false;
            let index = count(&row["unit"])? - 1;
            let station = &mut stations[usize::try_from(index)?];
            let len = count(&row["quantityOrValue"])?;
            station.reads += 1;
            station.register_values += len;
            let offset = index * registers + count(&row["address"])?;
            let end = offset + len;
            ensure!(end <= points, "Unselected Modbus physical address");
            coverage[usize::try_from(offset)?] += 1;
            coverage[usize::try_from(end)?] -= 1;
        } else {
            ensure!(
                row["reads"] == reads && row["writes"] == 0 && row["active"].is_u64(),
                "Missing real Modbus socket counts"
            );
            retired = row["active"] == 0;
        }
        Ok(())
    })?;
    let mut current = 0i64;
    for (station, changes) in stations
        .iter_mut()
        .zip(coverage[..coverage.len() - 1].chunks(BANK as usize))
    {
        let minimum = changes
            .iter()
            .map(|n| {
                current += n;
                current
            })
            .min()
            .context("Empty physical station")?;
        station.complete_scans = u64::try_from(minimum)?;
    }
    let complete_scans = stations
        .iter()
        .map(|s| s.complete_scans)
        .min()
        .context("Missing physical trace")?;
    ensure!(
        retired && reads > 0 && complete_scans > 0,
        "Incomplete physical address coverage or retirement"
    );
    let channel = PhysicalChannel {
        channel: u32::deserialize(&input["channel"])?,
        channel_id,
        workbook_sha256: String::deserialize(&input["sha256"])?,
        reads,
        complete_scans,
        trace_sha256: digest(path)?,
        stations,
    };
    channel.check(points)?;
    Ok(channel)
}

impl Inventory {
    pub(super) fn read(out: &Path, plan: &Value, report: &Value) -> AnyhowResult<Self> {
        let inputs = plan["channels"].as_array().context("No input channels")?;
        let actual = report["channels"]
            .as_array()
            .context("No admitted channels")?;
        let stored: Vec<Stored> = read_json(&out.join("sqlite-readback.json"))?;
        let mut remaining = BTreeMap::new();
        for row in stored {
            ensure!(
                remaining.insert(row.channel_id, row).is_none(),
                "Repeated persisted channel"
            );
        }
        ensure!(
            !inputs.is_empty() && actual.len() == inputs.len() && remaining.len() == inputs.len(),
            "Changed persisted channel roster"
        );
        let mut ports = BTreeSet::new();
        let release = if plan.get("preparation").is_none() {
            let confirmation: Value = read_json(&out.join("peer-release.json"))?;
            ensure!(
                count(&confirmation["monotonic_ns"])? > 0
                    && ["before", "released"].iter().all(|&k| confirmation[k]
                        .as_array()
                        .is_some_and(|v| v.len() == inputs.len())),
                "Incomplete simultaneous physical release"
            );
            Some(confirmation)
        } else {
            None
        };
        let mut channels = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut total = 0u64;
        let mut reads = Vec::new();
        for (index, (input, applied)) in inputs.iter().zip(actual).enumerate() {
            let sequence = index + 1;
            let peer = format!("channel-{sequence}-peer");
            let channel = count(&applied["id"])?;
            let row = remaining
                .remove(&channel)
                .context("Missing persisted channel")?;
            let devices = Vec::<u64>::deserialize(&applied["actual_devices"])?;
            let revision = &applied["current"];
            let requested = count(&input["point_rows"])?;
            let expected = if plan.get("snapshot").is_some() {
                2
            } else {
                requested.div_ceil(1000)
            };
            ensure!(
                requested > 0
                    && requested <= 10000
                    && input["channel"] == sequence
                    && channel > 0
                    && channels.insert(channel)
                    && applied["peer"] == peer
                    && applied["workbook_sha256"] == input["sha256"]
                    && devices.len() as u64 == expected
                    && devices.iter().all(|id| *id > 0 && ids.insert(*id))
                    && revision["state"] == "active"
                    && count(&revision["appliedRevision"])? > 0
                    && revision["appliedRevision"] == revision["desiredRevision"]
                    && row.points == requested
                    && row.devices == expected
                    && read_json::<Value>(&out.join(format!("channel-{sequence}-applied.json")))?
                        == *applied,
                "Workbook, active, and persisted device sets differ"
            );
            if plan.get("dirty").is_some() || plan.get("snapshot").is_some() {
                let roster = applied["roster"]
                    .as_array()
                    .context("Missing device roster")?;
                let selected = roster
                    .iter()
                    .map(|device| count(&device["id"]))
                    .collect::<AnyhowResult<BTreeSet<_>>>()?;
                ensure!(
                    roster.len() == devices.len() && selected == devices.into_iter().collect(),
                    "Substituted active device"
                );
            }
            let port = if let Some(cut) = &release {
                let binding = &cut["released"][index];
                let physical = count(&binding["physical_peer_port"])?;
                let listener = count(&binding["port"])?;
                ensure!(
                    cut["before"][index] == json!({"peer":peer,"requests_before_release":0})
                        && binding["name"] == peer
                        && [listener, physical]
                            .iter()
                            .all(|&n| (1..=65535).contains(&n) && ports.insert(n)),
                    "Wrong peer or premature physical input"
                );
                Some(physical)
            } else {
                None
            };
            reads.push(replies(
                &out.join(format!("{peer}.jsonl")),
                port,
                input,
                channel,
            )?);
            total = total
                .checked_add(row.points)
                .context("Point count overflow")?;
        }
        ensure!(
            remaining.is_empty() && plan["points"] == total,
            "Missing durable inputs"
        );
        Ok(Self { channels, reads })
    }

    pub(super) fn counters(&self, out: &Path, mode: Counters) -> AnyhowResult<Value> {
        admission::collect(out, &self.channels, mode)
    }
}

pub(super) fn ingress(
    out: &Path,
    report: &Value,
    window: Window,
    unique: &mut TraceSet,
) -> AnyhowResult<Trace> {
    let sample = unique.original(out, Some("ingress.tsv"), window)?;
    let metrics = &sample.data;
    ensure!(
        sample.sha256 == report["ingress_sha256"]
            && metrics["committed_batch_ids"]
                .as_array()
                .is_some_and(|ids| !ids.is_empty())
            && [
                "allocation_requests",
                "allocated_bytes",
                "coverage_checks",
                "coverage_dispositions",
                "point_key_copy_bytes"
            ]
            .iter()
            .all(|&k| metrics[k].is_u64()),
        "Changed or incomplete original ingress counters"
    );
    Ok(sample)
}

pub(super) struct Resources {
    pub(super) process: Value,
    pub(super) resident: Value,
}

impl Resources {
    pub(super) fn read(out: &Path, plan: &Value) -> AnyhowResult<Self> {
        let process: Value = read_json(&out.join("process-resources.json"))?;
        let resident: Value = read_json(&out.join("resident-owners.json"))?;
        let p = &process["start"];
        let q = &process["end"];
        ensure!(
            count(&q["monotonic_ns"])?
                .checked_sub(count(&p["monotonic_ns"])?)
                .is_some_and(|n| n >= MEASUREMENT_NS)
                && p["cpu_time_ns"]
                    .as_u64()
                    .zip(q["cpu_time_ns"].as_u64())
                    .is_some_and(|(a, b)| b >= a),
            "Missing actual Gateway process samples"
        );
        for key in ["native", "retained"] {
            let initial = &resident["start"][key];
            let last = &resident["end"][key];
            ensure!(
                Uuid::deserialize(&initial["ownerId"]).is_ok_and(|id| !id.is_nil())
                    && initial["ownerId"] == last["ownerId"]
                    && initial["policyRevision"] == last["policyRevision"]
                    && initial["accepting"] == true
                    && last["accepting"] == true,
                "Missing or replaced resource owner"
            );
            count(&initial["policyRevision"])?;
        }
        let images = if ["fanout", "mapping", "dirty"]
            .iter()
            .any(|k| plan.get(*k).is_some())
        {
            2
        } else {
            1
        };
        for side in ["start", "end"] {
            let row = &process[side];
            ensure!(
                ["rss_bytes", "threads", "open_file_descriptors"]
                    .iter()
                    .all(|&k| row[k].as_u64().is_some_and(|n| n > 0))
                    && row["thermal_state"]
                        .as_str()
                        .is_some_and(|v| !v.trim().is_empty()),
                "Missing process, descriptor or thermal observations"
            );
            let owners = &resident[side];
            let loaded = count(&owners["native"]["images"]["used"])?;
            ensure!(
                loaded >= images
                    && (images > 1 || loaded == 1)
                    && count(&owners["native"]["bytes"]["used"])? > 0,
                "Missing installed native image"
            );
            count(&owners["native"]["loads"]["used"])?;
            count(&owners["retained"]["stagingUsedBytes"])?;
            let used = count(&owners["retained"]["retained"]["used"])?;
            if side == "end" && plan.get("observation").is_some() {
                ensure!(used > 0, "No installed retained samples");
            }
        }
        Ok(Self { process, resident })
    }
}

pub(super) fn verify_host(out: &Path, report: &Value) -> AnyhowResult<()> {
    let marker = out.join("host-observation.status");
    if report["role"] == "candidate" {
        ensure!(
            marker.canonicalize()? == marker
                && marker.metadata()?.len() == 9
                && fs::read(&marker)? == b"complete\n"
                && report["host_observation_sha256"] == digest(&marker)?,
            "The measured host did not finish its observation"
        );
    } else {
        ensure!(
            !marker.try_exists()? && report.get("host_observation_sha256").is_none(),
            "Original host received a candidate measurement marker"
        );
    }
    Ok(())
}
