//! Bind measured windows to raw observations before any worker directory can be retired.
use crate::verify::{
    abi::digest,
    evidence::{read_json, valid_hash},
    gateway::monitor,
    terminal,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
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

pub(in crate::verify) fn files(metric: &str, role: &str) -> AnyhowResult<Vec<&'static str>> {
    let mut paths = COMMON.to_vec();
    match metric {
        "mapped_json" => {
            paths.extend_from_slice(MAPPING);
            if role == "candidate" {
                paths.push("mapping-delivery.tsv");
            }
        }
        "websocket" => paths.extend_from_slice(MONITOR),
        _ => anyhow::bail!("Unknown observed workload {metric}"),
    }
    Ok(paths)
}

fn sha(value: &Value) -> AnyhowResult<String> {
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
        "compilation_source",
    ] {
        if let Some(value) = sample.get(key) {
            values.insert(key, value);
        }
    }
    sha(&json!([window, values]))
}

pub(in crate::verify) fn capture(facts: &Value) -> AnyhowResult<Value> {
    let path = Path::new(
        facts["directory"]
            .as_str()
            .context("No measurement folder")?,
    );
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
    let metric = facts["workload"].as_str().context("Missing workload")?;
    let role = schedule["role"].as_str().context("Missing measured role")?;
    ensure!(
        matches!(role, "baseline" | "candidate")
            && report["role"] == role
            && facts["role"] == role
            && outcome["state"] == "PASSED"
            && terminal::outcome(&outcome)? == "PASSED"
            && report["state"] == "PASSED"
            && schedule["source_sha256"] == report["source_sha256"]
            && valid_hash(&schedule["source_sha256"])
            && report["points"] == schedule["points"]
            && outcome["argv"][2] == json!(input)
            && outcome["argv"][3] == json!(output),
        "Source, schedule or process identity mismatch for {metric}/{role}"
    );
    terminal::measurement_end(&json!({"terminal":outcome}))?;
    let coordinate = if metric == "websocket" {
        &schedule["monitor"]["subscribers"]
    } else {
        &schedule["points"]
    };
    ensure!(
        coordinate == &facts["coordinate"] && coordinate.is_u64(),
        "Wrong {metric} workload size"
    );
    let mut products =
        json!({"host":schedule["host"]["sha256"],"image":schedule["image"]["sha256"]});
    if metric == "mapped_json" {
        products["kafka"] = schedule["mapping"]["image"]["sha256"].clone();
    }
    let mut traces = BTreeMap::new();
    for name in files(metric, role)? {
        let file = output.join(name);
        ensure!(
            file.is_file() && file.canonicalize()? == file,
            "Missing or redirected {name}"
        );
        traces.insert(name, digest(&file)?);
    }
    let sample = &facts["sample"];
    ensure!(
        sample["state"] == "PASSED"
            && sample["exit_code"] == outcome["exit_code"]
            && sample["resources"] == read_json::<Value>(&output.join("process-resources.json"))?,
        "Mismatched process sample"
    );
    if metric == "websocket" {
        monitor::verify_summary(
            sample,
            coordinate.as_u64().context("No subscriber count")? as usize,
            true,
        )?;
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
    let mut bound = sample.clone();
    bound["source_sha256"] = schedule["source_sha256"].clone();
    bound["observations_sha256"] = json!(traces);
    Ok(
        json!({"window_proof":proof,"window_sha256":binding(&proof,&bound)?,"observations_sha256":traces,"source_sha256":schedule["source_sha256"]}),
    )
}

#[derive(Default)]
pub(super) struct Windows {
    traces: BTreeSet<String>,
    times: BTreeSet<(u64, u64)>,
    terminals: BTreeSet<String>,
    primary: BTreeSet<String>,
}

impl Windows {
    pub(super) fn workload(
        &mut self,
        metric: &str,
        data: &Value,
        strict: bool,
    ) -> AnyhowResult<()> {
        let mut previous = 0;
        let mut prior_terminal = 0;
        let field = if metric == "websocket" {
            "subscribers"
        } else {
            "points"
        };
        let required = strict || data.get("suite").is_some();
        for row in data["scales"].as_array().context("Missing scales")? {
            let size = row[field].as_u64().context("Invalid measurement size")?;
            let pairs = row["pairs"].as_array().context("No pairs")?;
            for (i, pair) in pairs.iter().enumerate() {
                let order = if i % 2 == 0 {
                    ["baseline", "candidate"]
                } else {
                    ["candidate", "baseline"]
                };
                ensure!(
                    pair["pair"] == i + 1 && pair["order"] == json!(order),
                    "{metric} {field}={size} pair {}: reordered windows",
                    i + 1
                );
                for role in order {
                    let sample = &pair["results"][role];
                    let full = required || sample.get("window_proof").is_some();
                    let context = || format!("{metric} {field}={size} pair {} {role}", i + 1);
                    self.sample(metric, size, role, sample, full)
                        .and_then(|(start, end)| {
                            ensure!(
                                start >= previous,
                                "Reordered or overlapping process observations"
                            );
                            previous = end;
                            if full {
                                let proof = &sample["window_proof"];
                                let source = &data[if role == "candidate" {
                                    "source_sha256"
                                } else {
                                    "baseline_source_sha256"
                                }];
                                ensure!(
                                    proof["source_sha256"] == *source
                                        && proof["products"] == data["products"][role],
                                    "Window belongs to different sources or products"
                                );
                                let begin =
                                    proof["start_ns"].as_u64().context("Missing worker start")?;
                                let finish =
                                    proof["end_ns"].as_u64().context("Missing worker end")?;
                                ensure!(
                                    begin >= prior_terminal
                                        && finish > begin
                                        && proof["elapsed_seconds"].as_f64()
                                            == Some((finish - begin) as f64 / 1e9),
                                    "Overlapping, invalid or reordered process terminals"
                                );
                                prior_terminal = finish;
                            } else if metric == "mapped_json" {
                                ensure!(
                                    sample["source_sha256"]
                                        == data[if role == "candidate" {
                                            "source_sha256"
                                        } else {
                                            "baseline_source_sha256"
                                        }],
                                    "Wrong mapping role"
                                );
                            }
                            Ok(())
                        })
                        .with_context(context)?;
                }
            }
        }
        Ok(())
    }

    fn sample(
        &mut self,
        metric: &str,
        size: u64,
        role: &str,
        sample: &Value,
        full: bool,
    ) -> AnyhowResult<(u64, u64)> {
        ensure!(
            sample["state"] == "PASSED"
                && sample["exit_code"] == 0
                && sample["window_ns"] == 20_000_000_000u64,
            "Missing successful 20-second measurement"
        );
        if metric == "websocket" {
            monitor::verify_summary(sample, size.try_into()?, full)?;
        } else {
            ensure!(
                sample["compilation_source"]
                    == if role == "candidate" {
                        "activation"
                    } else {
                        "encoder"
                    },
                "Wrong mapping compilation owner"
            );
            if role == "candidate" {
                for route in ["a", "b"] {
                    ensure!(
                        sample["delivery_coverage"]["routes"][route]["final_points"] == size,
                        "Mapped {route} readback has another point count"
                    );
                }
            }
        }
        if full || metric == "mapped_json" {
            let traces = &sample["observations_sha256"];
            let required = files(metric, role)?;
            ensure!(
                traces
                    .as_object()
                    .is_some_and(|o| o.len() == required.len())
                    && required.iter().all(|&name| valid_hash(&traces[name])),
                "Missing or substituted observation hashes"
            );
            ensure!(
                self.traces.insert(sha(traces)?),
                "Repeated raw observation set"
            );
            let primary = match metric {
                "mapped_json" => "mapping-codec.tsv",
                _ if size == 0 => "ingress.tsv",
                _ => "monitor-transport.tsv",
            };
            ensure!(
                self.primary.insert(
                    traces[primary]
                        .as_str()
                        .context("Missing raw trace")?
                        .to_owned()
                ),
                "Repeated primary trace {primary}"
            );
        }
        if full {
            let proof = &sample["window_proof"];
            ensure!(
                proof["workload"] == metric
                    && proof["coordinate"] == size
                    && proof["role"] == role
                    && proof["exit_code"] == 0
                    && valid_hash(&proof["source_sha256"])
                    && proof["source_sha256"] == sample["source_sha256"]
                    && valid_hash(&proof["schedule_sha256"])
                    && valid_hash(&proof["terminal_sha256"])
                    && proof["products"]
                        .as_object()
                        .is_some_and(|p| p.len() == if metric == "websocket" { 2 } else { 3 }
                            && p.values().all(valid_hash)),
                "Misbound observation or missing terminal identity"
            );
            ensure!(
                self.terminals.insert(
                    proof["terminal_sha256"]
                        .as_str()
                        .context("Invalid terminal")?
                        .to_owned()
                ),
                "Reused worker terminal"
            );
            ensure!(
                sample["window_sha256"] == binding(proof, sample)?,
                "Compact window facts differ from their raw readback"
            );
        }
        let start = edge(sample, "start")?;
        let end = edge(sample, "end")?;
        ensure!(
            end.checked_sub(start).is_some_and(|n| n >= 20_000_000_000)
                && self.times.insert((start, end)),
            "Repeated or incomplete process interval"
        );
        Ok((start, end))
    }
}
