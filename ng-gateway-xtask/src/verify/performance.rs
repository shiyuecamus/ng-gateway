//! Evaluate actual profile windows. A missing or repeated trial is never a sample.
use super::{cargo, evidence::valid_hash};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    path::{Path, PathBuf},
};

pub(super) fn profilers(root: &Path, facts: &Value) -> AnyhowResult<Value> {
    let inputs: &[(&str, &str)] = match facts["domain"].as_str() {
        Some("collection") => &[("state", "ng-gateway-core")],
        Some("delivery") => &[
            ("northward", "ng-gateway-core"),
            ("codec", "ng-gateway-northward-codec"),
            ("ws", "ng-gateway-web"),
        ],
        _ => anyhow::bail!("Unknown component measurement domain"),
    };
    let target = env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| root.join("target"), PathBuf::from)
        .canonicalize()?;
    let metadata = Path::new(
        facts["metadata"]
            .as_str()
            .context("Missing profiler metadata")?,
    );
    let stream = Path::new(
        facts["events"]
            .as_str()
            .context("Missing profiler events")?,
    );
    let units = cargo::targets(
        root,
        metadata,
        inputs
            .iter()
            .map(|(_, package)| (package.to_string(), "lib".to_owned()))
            .collect(),
    )?;
    let events = cargo::events(stream)?;
    let mut programs = cargo::artifacts(&events, &units, &target.join("measurement/deps"), false)?;
    let mut images = json!({});
    for &(name, package) in inputs {
        images[name] = json!(programs
            .remove(&(package.to_owned(), "lib".to_owned()))
            .context("Missing profiler product")?);
    }
    Ok(images)
}

const TRIALS: usize = 5;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Domain {
    Collection,
    Delivery,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    domain: Domain,
    rows: Vec<Value>,
    processes: BTreeMap<String, Vec<Value>>,
}

fn number(value: &Value) -> AnyhowResult<f64> {
    value
        .as_f64()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .context("Missing, negative or nonfinite measurement")
}

fn median(samples: &[&Value], key: &str) -> AnyhowResult<Value> {
    let mut values = samples
        .iter()
        .map(|r| Ok((number(&r[key])?, &r[key])))
        .collect::<AnyhowResult<Vec<_>>>()?;
    ensure!(values.len() == TRIALS, "Missing trials for {key}");
    values.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(values[TRIALS / 2].1.clone())
}

fn maximum(samples: &[&Value], key: &str) -> AnyhowResult<Value> {
    let mut largest = None;
    for sample in samples {
        let value = number(&sample[key])?;
        if largest.is_none_or(|(max, _)| value > max) {
            largest = Some((value, &sample[key]));
        }
    }
    Ok(largest.context("Missing measurements")?.1.clone())
}

fn complete(samples: &[&Value]) -> AnyhowResult<()> {
    let trials = samples
        .iter()
        .map(|r| r["run"].as_u64().context("Invalid run ID"))
        .collect::<AnyhowResult<BTreeSet<_>>>()?;
    ensure!(
        samples.len() == TRIALS && trials.into_iter().eq(1..=TRIALS as u64),
        "Missing or repeated component trial"
    );
    Ok(())
}

fn count(row: &Value, key: &str) -> AnyhowResult<u64> {
    row[key]
        .as_u64()
        .with_context(|| format!("Missing count {key}"))
}

fn delivery_trial(name: &str, r: &Value) -> AnyhowResult<()> {
    let metric = |key| count(r, key);
    let scale = || {
        name.rsplit('_')
            .next()
            .context("Missing scale")?
            .parse::<u64>()
            .context("Invalid scale")
    };
    if name.starts_with("sink_fanout_") {
        ensure!(
            metric("sinks")? == scale()?
                && metric("updates")? > 0
                && r["updates"] == r["batches_built"]
                && r["shared_arc_ptr_verified"] == true,
            "Unshared batch"
        );
    } else if name.starts_with("slow_sink_isolation_") {
        ensure!(
            metric("sinks")? == scale()?
                && metric("healthy_expected")? > 0
                && r["healthy_deliveries"] == r["healthy_expected"]
                && metric("healthy_blocked_events")? == 0
                && metric("degraded_retry_timers_max")? <= metric("degraded_retry_timers_bound")?,
            "Slow sink blocked healthy traffic"
        );
    } else if name.starts_with("ws_") {
        let subs = scale()?;
        let projections = if name == "ws_policy_churn_128" {
            2
        } else {
            u64::from(subs > 0)
        };
        let ticks = metric(if name == "ws_policy_churn_128" {
            "policy_rotations"
        } else {
            "ticks"
        })?;
        ensure!(
            metric("subscribers")? == subs
                && ticks > 0
                && Some(metric("serializations_total")?) == ticks.checked_mul(projections)
                && number(&r["serializations_per_tick"])? == projections as f64
                && r.get("distinct_projections")
                    .is_none_or(|n| *n == projections),
            "WebSocket serialization or projection drift"
        );
    } else if name.starts_with("compiled_") {
        ensure!(
            metric("samples")? == scale()?
                && metric("compile_count")? == u64::from(name.contains("mapped_json")),
            "Unexpected codec compilation"
        );
    } else if name == "d2_borrowed_vs_owned_1000" {
        let n = metric("iterations")?;
        ensure!(
            n > 0
                && metric("samples")? == scale()?
                && r["json_byte_identical"] == true
                && metric("borrowed_allocations")? == n
                && metric("owned_allocations")? > n
                && Some(metric("borrowed_allocated_bytes")?)
                    == n.checked_mul(metric("wire_bytes")?),
            "Borrowed frame allocation or wire mismatch"
        );
    } else if name == "group_fair_and_retry_index" {
        ensure!(
            metric("small_devices_before_large_finishes")? == 64
                && metric("retry_timers_active")? == 512,
            "Unfair scheduling or retry duplication"
        );
    } else if name == "observation_multi_version_delta" {
        ensure!(
            metric("delta_emitted_points")? == 2 && r["snapshot_fallback_triggered"] == true,
            "Missing snapshot fallback"
        );
    } else if name == "route_churn_and_fencing" {
        ensure!(
            metric("torn_reads")? == 0
                && metric("concurrent_reads")? > 0
                && metric("churn_ops")? > 0
                && r["obsolete_acks_rejected"] == r["churn_ops"],
            "Invalid obsolete ACK or torn read"
        );
    } else {
        anyhow::bail!("Unknown delivery workload {name}");
    }
    Ok(())
}

const STATE: &str =
    "p50_ns p95_ns p99_ns max_ns ops_per_sec retained_bytes_peak post_drop_leak_bytes";
const DIRTY: &str = "iterations cow_copied_bytes_max words_scanned_per_drain";
const MONITOR:&str="subscribers serializations_total serializations_per_tick tick_p50_ns tick_p95_ns tick_p99_ns ops_per_sec post_drop_leak_bytes";
type Axes = [Option<u64>; 4];

fn fields(suite: &str, name: &str, axes: Axes) -> AnyhowResult<&'static [&'static str]> {
    Ok(match (suite,name,axes) {
        ("state","fixed_1_dirty_scale_devices",[Some(100|1000|10000|50000|100000),Some(64),Some(1),None]) |
        ("state","fixed_1_dirty_scale_points",[Some(1),Some(64|1024|16384|100000),Some(1),None]) => &[STATE,DIRTY,"retained_bytes_steady"],
        ("state","sparse_update",[Some(1),Some(1000),Some(1),None]) |
        ("state","full_page_update",[Some(1),Some(1000),Some(64),None]) |
        ("state","full_channel_update",[Some(1),Some(1000),Some(1000),None]) => &[STATE,DIRTY],
        ("state","long_payload_and_old_reader",[None,None,None,Some(32768)])=>&[STATE,"iterations"],
        ("state","config_churn_concurrent_readers",[None,None,None,None])=>&[STATE,"reloads concurrent_reads torn_reads"],
        ("northward","sink_fanout_1"|"sink_fanout_4"|"sink_fanout_16",_)=>&["sinks updates batches_built total_deliveries shared_arc_ptr_verified route_lookup_p50_ns route_lookup_p99_ns batch_build_p50_ns batch_build_p99_ns fanout_p50_ns fanout_p95_ns fanout_p99_ns ops_per_sec peak_retained_bytes post_drop_leak_bytes"],
        ("northward","slow_sink_isolation_4"|"slow_sink_isolation_16",_)=>&["sinks healthy_sinks healthy_deliveries healthy_expected healthy_blocked_events healthy_p50_ns healthy_p99_ns ops_per_sec degraded_retry_timers_max degraded_retry_timers_bound"],
        ("northward","group_fair_and_retry_index",_)=>&["small_devices_before_large_finishes retry_timers_active retry_due_probe_p50_ns retry_due_probe_p99_ns ops_per_sec"],
        ("northward","route_churn_and_fencing",_)=>&["churn_ops concurrent_reads torn_reads obsolete_acks_rejected ops_per_sec post_drop_leak_bytes"],
        ("northward","observation_multi_version_delta",_)=>&["unchanged_p50_ns unchanged_p99_ns delta_2pt_p50_ns delta_2pt_p99_ns delta_emitted_points snapshot_fallback_triggered post_drop_leak_bytes"],
        ("codec","d2_borrowed_vs_owned_1000",_)=>&["samples wire_bytes owned_p50_ns owned_p99_ns borrowed_p50_ns borrowed_p99_ns speedup json_byte_identical iterations owned_allocations owned_allocated_bytes borrowed_allocations borrowed_allocated_bytes"],
        ("codec","compiled_envelope_json_64"|"compiled_kv_64"|"compiled_timeseries_rows_64"|"compiled_mapped_json_64"|"compiled_mapped_json_256",_)=>&["samples compile_count template_p99_ns encode_p50_ns encode_p95_ns encode_p99_ns ops_per_sec output_bytes throughput_mb_per_sec peak_retained_bytes post_drop_leak_bytes"],
        ("ws","ws_sparse_delta_0"|"ws_sparse_delta_1"|"ws_sparse_delta_32"|"ws_sparse_delta_128"|"ws_full_snapshot_0"|"ws_full_snapshot_1"|"ws_full_snapshot_32"|"ws_full_snapshot_128",_)=>&[MONITOR,"points ticks cache_hits_total body_bytes peak_retained_bytes"],
        ("ws","ws_policy_churn_128",_)=>&[MONITOR,"distinct_projections policy_rotations"],
        _=>anyhow::bail!("Unregistered performance coordinate: {suite}/{name} {axes:?}"),
    })
}

fn sample_fields(suite: &str, name: &str, axes: Axes, row: &Value) -> AnyhowResult<()> {
    for field in fields(suite, name, axes)?
        .iter()
        .flat_map(|names| names.split_ascii_whitespace())
    {
        let valid = match field {
            "shared_arc_ptr_verified" | "json_byte_identical" | "snapshot_fallback_triggered" => {
                row[field].is_boolean()
            }
            "ops_per_sec" | "throughput_mb_per_sec" | "speedup" | "serializations_per_tick" => {
                number(&row[field]).is_ok()
            }
            _ => row[field].is_u64(),
        };
        ensure!(
            valid,
            "{suite}/{name} {axes:?} trial {}: invalid measurement {field}",
            row["run"]
        );
    }
    Ok(())
}

pub(super) fn inspect(record: &Value, domain: &str) -> AnyhowResult<()> {
    let observed = &record["trials"];
    ensure!(
        observed["domain"] == domain
            && record["profile"] == "measurement"
            && record["runs_per_coordinate"] == TRIALS,
        "Wrong performance profile or trial domain"
    );
    let result = summarize(serde_json::from_value(observed.clone())?)?;
    ensure!(
        result["failures"] == json!([])
            && record["measurements"] == result["summary"]
            && record["process_cpu_and_rss"] == result["usage"],
        "Recomputed {domain} samples differ from the current trial record"
    );
    if domain == "collection" {
        let proof = &record["allocator_witness"];
        ensure!(
            valid_hash(&record["profiler_sha256"])
                && ["image_sha256", "output_sha256", "trace_sha256"]
                    .iter()
                    .all(|&name| valid_hash(&proof[name])),
            "Missing allocator witness"
        );
    } else {
        for key in ["northward", "codec", "ws"] {
            ensure!(
                valid_hash(&record["profilers"][key]["sha256"]),
                "Missing {key} profiling image"
            );
        }
    }
    Ok(())
}

pub(super) fn summarize(input: Input) -> AnyhowResult<Value> {
    let collection = matches!(input.domain, Domain::Collection);
    let mut groups = BTreeMap::new();
    for row in &input.rows {
        let workload = row["workload"].as_str().context("Missing workload")?;
        let suite = if collection {
            "state"
        } else {
            row["_suite"].as_str().context("Missing suite")?
        };
        let axes = if collection {
            serde_json::from_value::<Axes>(json!([
                row["devices"],
                row["points_per_device"],
                row["dirty_points"],
                row["payload_bytes"]
            ]))?
        } else {
            [None; 4]
        };
        ensure!(
            collection == (suite == "state"),
            "Incorrect profiler domain"
        );
        sample_fields(suite, workload, axes, row)?;
        groups
            .entry((suite, workload, axes))
            .or_insert_with(Vec::new)
            .push(row);
    }
    ensure!(
        groups.len() == if collection { 14 } else { 23 },
        "Incomplete component coordinates"
    );
    let mut summaries = Vec::new();
    let mut failures = Vec::new();
    let mut copies = BTreeMap::new();
    for ((suite, name, axes), samples) in groups {
        complete(&samples)?;
        let mut entry = json!({"suite":suite,"workload":name,"runs":TRIALS});
        if collection {
            for (key, value) in [
                "devices",
                "points_per_device",
                "dirty_points",
                "payload_bytes",
            ]
            .iter()
            .zip(axes)
            {
                entry[*key] = json!(value);
            }
            for key in ["p50_ns", "p95_ns", "p99_ns", "max_ns", "ops_per_sec"] {
                entry[format!("median_{key}")] = median(&samples, key)?;
            }
            entry["max_retained_bytes_peak"] = maximum(&samples, "retained_bytes_peak")?;
            if samples[0].get("words_scanned_per_drain").is_some() {
                entry["max_words_scanned_per_drain"] =
                    maximum(&samples, "words_scanned_per_drain")?;
                if name.starts_with("fixed_1_dirty_")
                    && count(&entry, "max_words_scanned_per_drain")? > 3
                {
                    failures.push(format!("{name}: sparse drain exceeded three words"));
                }
            }
            if samples[0].get("cow_copied_bytes_max").is_some() {
                let copied = median(&samples, "cow_copied_bytes_max")?;
                copies.insert((name, axes[0]), copied.as_u64().context("Bad CoW counter")?);
                entry["median_cow_copied_bytes"] = copied;
            }
            if name == "config_churn_concurrent_readers" {
                let torn = samples.iter().try_fold(0u64, |acc, r| {
                    acc.checked_add(count(r, "torn_reads")?)
                        .context("Read count overflow")
                })?;
                entry["total_torn_reads"] = json!(torn);
                entry["median_concurrent_reads"] = median(&samples, "concurrent_reads")?;
                if torn != 0 {
                    failures.push("Torn configuration read".to_owned());
                }
            }
        } else {
            for sample in &samples {
                delivery_trial(name, sample)
                    .with_context(|| format!("Invalid trial for {name}"))?;
            }
            for (key, value) in samples[0].as_object().context("Invalid sample")? {
                if matches!(
                    key.as_str(),
                    "run" | "_suite" | "workload" | "post_drop_leak_bytes"
                ) {
                    continue;
                }
                if value.is_boolean() {
                    entry[key] = json!(samples.iter().all(|s| s[key] == true));
                } else if value.is_number() {
                    if key.ends_with("_ns")
                        || matches!(
                            key.as_str(),
                            "ops_per_sec" | "throughput_mb_per_sec" | "speedup"
                        )
                    {
                        entry[format!("median_{key}")] = median(&samples, key)?;
                    } else {
                        entry[key] = maximum(&samples, key)?;
                    }
                }
            }
            if name == "d2_borrowed_vs_owned_1000" && number(&entry["median_speedup"])? < 1.2 {
                failures.push(format!("{name}: speedup below 1.2x"));
            }
        }
        if samples[0].get("post_drop_leak_bytes").is_some() {
            entry["max_post_drop_leak_bytes"] = maximum(&samples, "post_drop_leak_bytes")?;
            if entry["max_post_drop_leak_bytes"] != 0 {
                failures.push(format!("{name}: retained memory after drop"));
            }
        }
        summaries.push(entry);
    }
    if collection {
        let base = |name, size| {
            copies
                .get(&(name, Some(size)))
                .copied()
                .context("Missing CoW coordinate")
        };
        let fixed = "fixed_1_dirty_scale_devices";
        if base(fixed, 50000)?.saturating_sub(base(fixed, 100)?) > 8192 {
            failures.push("Device count increased CoW by more than 8192 bytes".to_owned());
        }
        if base("full_page_update", 1)? != base("sparse_update", 1)? {
            failures.push("Unequal same-page CoW bytes".to_owned());
        }
    }
    let required: &[&str] = if collection {
        &["state"]
    } else {
        &["codec", "northward", "ws"]
    };
    ensure!(
        input
            .processes
            .keys()
            .map(String::as_str)
            .eq(required.iter().copied()),
        "Missing or additional component process measurements"
    );
    let mut usage = BTreeMap::new();
    for (suite, runs) in input.processes {
        let samples: Vec<_> = runs.iter().collect();
        complete(&samples)?;
        ensure!(
            samples
                .iter()
                .all(|s| s["peak_rss_bytes"].as_u64().is_some_and(|n| n > 0)),
            "Invalid RSS"
        );
        let mut data =
            json!({"runs":TRIALS,"max_peak_rss_bytes":maximum(&samples,"peak_rss_bytes")?});
        for key in ["real_s", "user_cpu_s", "sys_cpu_s", "peak_rss_bytes"] {
            data[format!("median_{key}")] = median(&samples, key)?;
        }
        usage.insert(suite, data);
    }
    Ok(json!({"summary":summaries,"failures":failures,"usage":usage}))
}

#[cfg(test)]
mod tests {
    use super::{complete, delivery_trial, median};
    use anyhow::Result as AnyhowResult;
    use serde_json::json;

    #[test]
    fn median_rejects_repeated_or_incomplete_windows() -> AnyhowResult<()> {
        let samples = [9, 2, 5, 1, 8]
            .into_iter()
            .enumerate()
            .map(|(i, n)| json!({"run":i+1,"latency":n}))
            .collect::<Vec<_>>();
        let mut rows = samples.iter().collect::<Vec<_>>();
        complete(&rows)?;
        assert_eq!(median(&rows, "latency")?, 5);
        rows[4] = rows[1];
        assert!(complete(&rows).is_err());
        assert!(median(&rows[..4], "latency").is_err());
        Ok(())
    }

    #[test]
    fn stale_ack_or_incorrect_projection_refuses_delivery() {
        assert!(delivery_trial(
            "route_churn_and_fencing",
            &json!({"torn_reads":0,"concurrent_reads":2,"obsolete_acks_rejected":2,"churn_ops":3})
        )
        .is_err());
        assert!(delivery_trial("ws_full_snapshot_32",&json!({"ticks":1,"subscribers":32,"serializations_total":32,"serializations_per_tick":32})).is_err());
    }
}
