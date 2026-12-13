//! Evaluate actual profile windows. A missing or repeated trial is never a sample.
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read},
};

const TRIALS: usize = 5;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Domain {
    Collection,
    Delivery,
}

#[derive(Deserialize)]
struct Input {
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

fn summarize(input: Input) -> AnyhowResult<Value> {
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
            [
                "devices",
                "points_per_device",
                "dirty_points",
                "payload_bytes",
            ]
            .map(|k| row[k].as_u64())
        } else {
            [None; 4]
        };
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

pub(super) fn evaluate() -> AnyhowResult<()> {
    let input = serde_json::from_reader(io::stdin().lock().take(16 * 1024 * 1024))?;
    println!("{}", summarize(input)?);
    Ok(())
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
