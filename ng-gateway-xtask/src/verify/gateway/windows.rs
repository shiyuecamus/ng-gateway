//! Bind measured windows to raw observations before any worker directory can be retired.
use crate::verify::{
    abi::digest,
    evidence::{read_json, valid_hash},
    gateway::{acquisition::Workload as Host, mapping::round, matrix::Coordinate, monitor, Role},
    terminal::{self, TerminalState},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const MAPPING: &[&str] = &[
    "mapping-codec.tsv",
    "mapping-allocations.tsv",
    "mapping-revisions.json",
    "mapping-drain.json",
    "mapping-fences.json",
    "broker-a.jsonl",
    "broker-b.jsonl",
];
const MONITOR: &[&str] = &[
    "ingress.tsv",
    "monitor-transport.tsv",
    "monitor-clients.json",
];
const COMMON: &[&str] = &[
    "channel-1-peer.jsonl",
    "gateway.toml",
    "process-resources.json",
    "process-retirement.json",
    "report.json",
    "sqlite-readback.json",
    "resident-owners.json",
];

fn size(key: Coordinate) -> AnyhowResult<u64> {
    Ok(match key {
        Coordinate::Mapping(points) => u64::from(points),
        Coordinate::Host(Host::Monitor(clients)) => u64::try_from(clients)?,
        _ => anyhow::bail!("Not a mapping or WebSocket window"),
    })
}

pub(super) fn files(key: Coordinate, role: Role) -> AnyhowResult<Vec<&'static str>> {
    let mut paths = COMMON.to_vec();
    match key {
        Coordinate::Mapping(_) => {
            paths.extend_from_slice(MAPPING);
            if role == Role::Candidate {
                paths.push("mapping-delivery.tsv");
            }
        }
        Coordinate::Host(Host::Monitor(_)) => paths.extend_from_slice(MONITOR),
        _ => anyhow::bail!("No raw window for {}", key.label()),
    }
    Ok(paths)
}

fn sha(value: &(impl Serialize + ?Sized)) -> AnyhowResult<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}

fn edge(sample: &Value, key: &str) -> AnyhowResult<u64> {
    let row = &sample["resources"][key];
    for name in ["rss_bytes", "threads", "open_file_descriptors"] {
        ensure!(
            row[name].as_u64().is_some_and(|n| n > 0),
            "Invalid {key} resource measurement {name}"
        );
    }
    let t = &row["monotonic_ns"];
    t.as_u64()
        .or_else(|| t.as_str()?.parse().ok())
        .context("Missing process monotonic time")
}

/// Hash the business facts that survive reduction. The raw trace identities are also
/// compared independently of the job label, ordinal, product image and reported rates.
pub(in crate::verify) fn binding(window: &Value, sample: &Value) -> AnyhowResult<String> {
    let mut values = BTreeMap::new();
    for key in [
        "source_sha256",
        "observations_sha256",
        "resources",
        "window_ns",
        "accepted_points",
        "published_points",
        "clients",
        "broker_image",
        "compile_latency_ns",
        "encode_latency_ns",
        "allocation_count",
        "allocated_bytes",
        "copied_payload_bytes",
        "physical_coverage",
        "physical_records",
        "newer_retained_observations",
        "compilation_source",
        "broker",
        "offsets",
        "pause",
        "delivery_coverage",
        "revisions",
        "input_fences",
    ] {
        if let Some(value) = sample.get(key) {
            values.insert(key, value);
        }
    }
    let revisions = sample
        .get("observed_revisions")
        .map(sha)
        .transpose()?
        .map(Value::String);
    ensure!(
        revisions.is_none() || sample.get("observed_revisions_sha256").is_none(),
        "Duplicate revision representation"
    );
    if let Some(identity) = revisions
        .as_ref()
        .or_else(|| sample.get("observed_revisions_sha256"))
    {
        values.insert("observed_revisions_sha256", identity);
    }
    sha(&(window, values))
}

pub(super) fn capture_sample(
    path: &Path,
    key: Coordinate,
    expected_role: Role,
    sample: &Value,
) -> AnyhowResult<Value> {
    ensure!(
        path.is_dir() && path.canonicalize()? == path,
        "Redirected measurement folder"
    );
    let output = path.join("output");
    let input = path.join("schedule.json");
    let terminal_file = path.join("terminal.json");
    let schedule: Value = read_json(&input)?;
    let outcome: Value = read_json(&terminal_file)?;
    let report: Value = read_json(&output.join("report.json"))?;
    let role = Role::deserialize(&schedule["role"])?;
    let metric = key.workload();
    let expected_coordinate = size(key)?;
    let monitor = matches!(key, Coordinate::Host(Host::Monitor(_)));
    ensure!(
        Role::deserialize(&report["role"])? == role
            && expected_role == role
            && TerminalState::read_command(&outcome)? == TerminalState::Passed
            && TerminalState::deserialize(&report["state"])? == TerminalState::Passed
            && schedule["source_sha256"] == report["source_sha256"]
            && valid_hash(&schedule["source_sha256"])
            && report["points"] == schedule["points"]
            && outcome["argv"][2] == json!(input)
            && outcome["argv"][3] == json!(output),
        "Source, schedule or process identity mismatch for {metric}/{role:?}"
    );
    terminal::MeasurementEnd::read(&outcome, None)?;
    let coordinate = if monitor {
        &schedule["monitor"]["subscribers"]
    } else {
        &schedule["points"]
    };
    ensure!(
        coordinate.as_u64() == Some(expected_coordinate),
        "Wrong {metric} workload size"
    );
    let mut products =
        json!({"host":schedule["host"]["sha256"],"image":schedule["image"]["sha256"]});
    if !monitor {
        products["kafka"] = schedule["mapping"]["image"]["sha256"].clone();
    }
    let mut traces = BTreeMap::new();
    for name in files(key, role)? {
        let file = output.join(name);
        ensure!(
            file.is_file() && file.canonicalize()? == file,
            "Missing or redirected {name}"
        );
        traces.insert(name, digest(&file)?);
    }
    ensure!(
        TerminalState::deserialize(&sample["state"])? == TerminalState::Passed
            && sample["exit_code"] == outcome["exit_code"]
            && sample["resources"] == read_json::<Value>(&output.join("process-resources.json"))?,
        "Mismatched process sample"
    );
    if monitor {
        monitor::verify_summary(sample, usize::try_from(expected_coordinate)?)?;
        ensure!(
            report["monitor_sha256"] == traces["monitor-transport.tsv"]
                && report["ingress_sha256"] == traces["ingress.tsv"],
            "Monitor records changed"
        );
    } else {
        ensure!(
            sample["observations_sha256"] == json!(traces)
                && sample["source_sha256"] == schedule["source_sha256"],
            "Mapping records changed"
        );
    }
    let proof = json!({"workload":metric,"coordinate":coordinate,"role":role,"source_sha256":schedule["source_sha256"],
        "products":products,"terminal_sha256":digest(&terminal_file)?,"schedule_sha256":digest(&input)?,
        "start_ns":outcome["monotonic_ns"]["start"],"end_ns":outcome["monotonic_ns"]["end"],
        "elapsed_seconds":outcome["elapsed_seconds"],"exit_code":outcome["exit_code"]});
    let hash = if !monitor {
        binding(&proof, sample)?
    } else {
        let mut bound = sample.clone();
        bound["source_sha256"] = schedule["source_sha256"].clone();
        bound["observations_sha256"] = json!(traces);
        binding(&proof, &bound)?
    };
    Ok(
        json!({"window_proof":proof,"window_sha256":hash,"observations_sha256":traces,"source_sha256":schedule["source_sha256"]}),
    )
}

/// Raw files have already been checked and hashed. Do not persist unbounded per-batch vectors.
pub(super) fn reduce(sample: &mut Value) -> AnyhowResult<()> {
    let row = sample
        .as_object_mut()
        .context("No observed measurement window")?;
    for (key, limit) in [("clients", 128), ("readers", 128), ("destinations", 16)] {
        if let Some(entries) = row.get(key) {
            ensure!(
                entries.as_array().is_some_and(|items| items.len() <= limit),
                "Unexpected performance reader or destination count"
            );
        }
    }
    if let Some(ingress) = row.get_mut("ingress") {
        ingress
            .as_object_mut()
            .context("Invalid measured ingress")?
            .remove("committed_batch_ids");
    }
    if let Some(ids) = row.remove("superseded_ids") {
        let count = ids
            .as_array()
            .context("No original replacement identities")?
            .len();
        ensure!(
            row.insert("replacement_count".into(), json!(count))
                .is_none(),
            "Duplicate replacement projection"
        );
    }
    for key in [
        "batch_and_lease_ids",
        "observed_revisions",
        "offered_batch_ids",
        "committed_batch_ids",
        "delivered_ids",
        "undelivered_input_values",
    ] {
        if let Some(values) = row.remove(key) {
            let label = format!("{key}_sha256");
            ensure!(
                row.insert(label, json!(sha(&values)?)).is_none(),
                "Repeated original identity digest"
            );
        }
    }
    if let Some(lanes) = row.get_mut("destinations").and_then(Value::as_array_mut) {
        for lane in lanes {
            let entry = lane.as_object_mut().context("Invalid destination")?;
            for key in ["omitted_input_values", "witnessed_replacements"] {
                if let Some(value) = entry.remove(key) {
                    let count = value
                        .as_array()
                        .context("Missing original replacement trace")?
                        .len();
                    let digest = sha(&value)?;
                    ensure!(
                        entry
                            .insert(
                                format!("{key}_proof"),
                                json!({"count":count,"sha256":digest})
                            )
                            .is_none(),
                        "Repeated delivery projection"
                    );
                }
            }
        }
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Windows {
    traces: BTreeSet<String>,
    times: BTreeSet<(u64, u64)>,
    terminals: BTreeSet<String>,
    primary: BTreeSet<String>,
    topics: BTreeSet<String>,
}

impl Windows {
    pub(super) fn workload(
        &mut self,
        data: &Value,
        rows: &[(Coordinate, &Value)],
    ) -> AnyhowResult<()> {
        let mut previous = 0;
        let mut prior_terminal = 0;
        for &(key, row) in rows {
            let coordinate = match key {
                Coordinate::Mapping(n) => format!("mapped_json points={n}"),
                Coordinate::Host(Host::Monitor(n)) => format!("websocket subscribers={n}"),
                _ => anyhow::bail!("Unexpected measured window"),
            };
            let pairs = row["pairs"].as_array().context("No pairs")?;
            for (i, pair) in pairs.iter().enumerate() {
                let order = Role::order(i + 1);
                ensure!(
                    pair["pair"] == i + 1 && <[Role; 2]>::deserialize(&pair["order"])? == order,
                    "{} pair {} reordered windows",
                    coordinate,
                    i + 1
                );
                for role in order {
                    let sample = &pair["results"][role.name()];
                    ensure!(
                        sample.get("pause").is_none(),
                        "{coordinate} pair {} injected a recovery pause",
                        i + 1
                    );
                    let (start, end) = self
                        .sample(key, role, sample)
                        .with_context(|| format!("{coordinate} pair {} {}", i + 1, role.name()))?;
                    ensure!(
                        start >= previous,
                        "Reordered or overlapping process observations"
                    );
                    previous = end;
                    let proof = &sample["window_proof"];
                    let source = match role {
                        Role::Candidate => &data["source_sha256"],
                        Role::Baseline => &data["baseline_source_sha256"],
                    };
                    ensure!(
                        proof["source_sha256"] == *source
                            && proof["products"] == data["products"][role.name()],
                        "Window belongs to different sources or products"
                    );
                    let begin = proof["start_ns"].as_u64().context("Missing worker start")?;
                    let finish = proof["end_ns"].as_u64().context("Missing worker end")?;
                    ensure!(begin >= prior_terminal, "Reordered process terminal");
                    prior_terminal = finish;
                }
            }
        }
        Ok(())
    }

    pub(super) fn sample(
        &mut self,
        key: Coordinate,
        role: Role,
        sample: &Value,
    ) -> AnyhowResult<(u64, u64)> {
        let size = size(key)?;
        let metric = key.workload();
        ensure!(
            TerminalState::deserialize(&sample["state"])? == TerminalState::Passed
                && sample["exit_code"] == 0
                && sample["window_ns"] == super::MEASUREMENT_NS,
            "Missing successful 20-second measurement"
        );
        let (primary, products) = match key {
            Coordinate::Host(Host::Monitor(clients)) => {
                monitor::verify_summary(sample, clients)?;
                (
                    if clients == 0 {
                        "ingress.tsv"
                    } else {
                        "monitor-transport.tsv"
                    },
                    2,
                )
            }
            Coordinate::Mapping(points) => {
                round::verify_window(sample, points, role)?;
                let topic = sample["broker"]["topic"]
                    .as_str()
                    .context("Missing mapping topic")?;
                ensure!(
                    self.topics.insert(topic.to_owned()),
                    "Reused physical Kafka topic"
                );
                ("mapping-codec.tsv", 3)
            }
            _ => anyhow::bail!("Wrong trace family"),
        };
        let traces = &sample["observations_sha256"];
        let required = files(key, role)?;
        ensure!(
            traces
                .as_object()
                .is_some_and(|entries| entries.len() == required.len())
                && required.iter().all(|&name| valid_hash(&traces[name])),
            "Missing or substituted observation hashes"
        );
        ensure!(
            self.traces.insert(sha(traces)?),
            "Repeated raw observation set"
        );
        ensure!(
            self.primary.insert(
                traces[primary]
                    .as_str()
                    .context("Missing primary trace")?
                    .to_owned()
            ),
            "Repeated primary trace {primary}"
        );
        let proof = &sample["window_proof"];
        ensure!(
            proof["start_ns"]
                .as_u64()
                .zip(proof["end_ns"].as_u64())
                .is_some_and(|(a, b)| a > 0
                    && b.checked_sub(a).is_some_and(|n| n >= super::MEASUREMENT_NS
                        && proof["elapsed_seconds"].as_f64()
                            == Some(n as f64 / super::SECOND as f64))),
            "Invalid worker observation interval"
        );
        ensure!(
            proof["workload"] == metric
                && proof["coordinate"] == size
                && Role::deserialize(&proof["role"])? == role
                && proof["exit_code"] == 0
                && valid_hash(&proof["source_sha256"])
                && proof["source_sha256"] == sample["source_sha256"]
                && valid_hash(&proof["schedule_sha256"])
                && valid_hash(&proof["terminal_sha256"])
                && proof["products"]
                    .as_object()
                    .is_some_and(|p| p.len() == products && p.values().all(valid_hash)),
            "Misbound observation or missing terminal identity"
        );
        ensure!(
            self.terminals
                .insert(String::deserialize(&proof["terminal_sha256"])?),
            "Reused worker terminal"
        );
        ensure!(
            sample["window_sha256"] == binding(proof, sample)?,
            "Compact window facts differ from their raw readback"
        );
        let start = edge(sample, "start")?;
        let end = edge(sample, "end")?;
        ensure!(
            end.checked_sub(start)
                .is_some_and(|n| n >= super::MEASUREMENT_NS)
                && self.times.insert((start, end)),
            "Repeated or incomplete process interval"
        );
        Ok((start, end))
    }
}
