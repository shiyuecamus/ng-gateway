//! Check the required topology and recompute matched windows before retiring the worker.
use super::{admission, pairs, windows::Windows};
use crate::verify::evidence::read_json;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::path::Path;

fn series<'a>(value: &'a Value, label: &str) -> AnyhowResult<&'a [Value]> {
    value[label]
        .as_array()
        .map(Vec::as_slice)
        .with_context(|| format!("Missing measured {label}"))
}

fn matched(root: &Path, row: &Value, metric: &str, policy: &Value) -> AnyhowResult<()> {
    let trials = series(row, "pairs")?;
    ensure!(trials.len() >= 5, "Missing paired {metric} observations");
    let mut request = json!({"metric":metric,"policy":policy,"pairs":trials});
    let zero = metric == "ingress";
    let confirmed = metric == "dirty" && row["scope"] == "fixed_dirty";
    if metric == "dirty" {
        request["shape"] =
            json!({"scope":row["scope"],"points":row["points"],"changed":row["changed"]});
        request["manifest"] = json!(root.join("ng-gateway-sdk/Cargo.toml"));
        request["require_confirmed"] = json!(confirmed);
    }
    let result = if metric == "preparation" {
        pairs::preparation(request)?
    } else {
        pairs::compare(root, request)?
    };
    ensure!(
        result["thermally_matched_pairs"]
            .as_u64()
            .is_some_and(|n| n >= 5)
            && result["thermally_matched_pairs"] == row["thermally_matched_pairs"],
        "Invalid {metric} thermal cohort"
    );
    if zero {
        let measured = &result["comparison"];
        ensure!(
            measured["meets_minimum_throughput"] == true
                && row["comparison"] == *measured
                && row["pair_medians"] == result["pair_medians"],
            "Zero-rule p99 or throughput changed"
        );
        ensure!(
            trials.iter().all(|p| ["candidate", "baseline"]
                .iter()
                .all(|&side| p["measured"][side]["state"] == "OBSERVED")),
            "Failed ingress window"
        );
    } else {
        ensure!(
            row["complete"] == true
                && result["complete"] == true
                && row["throughput_ratio"] == result["throughput_ratio"],
            "Throughput floor or candidate evidence failed for {metric}"
        );
        if metric != "preparation" {
            ensure!(
                trials.iter().all(|p| ["candidate", "baseline"]
                    .iter()
                    .all(|&side| p["results"][side]["state"] == "PASSED")),
                "Failed {metric} window"
            );
        }
        for key in [
            "slow_throughput_ratio",
            "confirmed_throughput_ratio",
            "mqtt_confirmation_policy",
        ] {
            ensure!(row.get(key) == result.get(key), "Wrong {metric} {key}");
        }
        if confirmed {
            ensure!(
                result["meets_minimum_confirmed_throughput"] == true,
                "Insufficient broker confirmations"
            );
        }
    }
    Ok(())
}

pub(in crate::verify) fn verify(
    root: &Path,
    suite: &str,
    results: &Value,
    strict: bool,
) -> AnyhowResult<Value> {
    let all = matches!(suite, "foundation" | "lifecycle");
    ensure!(
        all || matches!(suite, "collection" | "delivery"),
        "Unknown gateway comparison"
    );
    let policy: Value =
        read_json(&root.join("ng-gateway-xtask/verification/performance/workloads.json"))?;
    let comparison = &policy["comparison"];
    let mut checked = Vec::new();
    let mut windows = Windows::default();
    for (key, field, values) in [
        ("zero_rules", "points", &[1000, 10000, 100000][..]),
        ("mapped_json", "points", &[1, 100, 1000][..]),
        ("websocket", "subscribers", &[0, 1, 32, 128][..]),
    ] {
        if suite == "collection" && key != "zero_rules" {
            continue;
        }
        let data = &results[key];
        let rows = series(data, "scales")?;
        if matches!(key, "mapped_json" | "websocket") {
            windows.workload(key, data, strict)?;
        }
        ensure!(
            data["complete"] == true && rows.len() == values.len(),
            "Incomplete {key} scales"
        );
        for (row, &expected) in rows.iter().zip(values) {
            ensure!(
                row[field] == expected,
                "Missing, repeated or replaced {key}/{expected}"
            );
            matched(
                root,
                row,
                if key == "zero_rules" {
                    "ingress"
                } else {
                    "accepted"
                },
                comparison,
            )?;
            if key == "zero_rules" && expected == 10000 && suite == "lifecycle" {
                let guard = pairs::lifecycle(
                    &json!({"scale":row,"method":data["baseline_method"],"policy":comparison}),
                )?;
                ensure!(
                    guard["combined"] == true
                        && guard["original_rate_guard"] == row["original_rate_guard"],
                    "Lifecycle original rate guard failed"
                );
            }
        }
        checked.push(key);
    }
    if suite != "collection" {
        let deliveries = series(&results["delivery"], "observations")?;
        ensure!(
            deliveries.len() == 4 && results["delivery"]["complete"] == true,
            "Missing destination cases"
        );
        for (row, (count, delay)) in deliveries.iter().zip([(1, 0), (4, 0), (16, 0), (2, 500)]) {
            let (scope, metric) = if delay == 0 {
                ("fan_out", "accepted")
            } else {
                ("slow_sink", "slow")
            };
            ensure!(
                row["scope"] == scope
                    && row["destinations"] == count
                    && row["slow_ack_delay_ms"] == delay,
                "Wrong {scope} destinations"
            );
            matched(root, row, metric, comparison)?;
        }
        checked.extend(["fan_out", "slow_sink"]);
    }
    if suite != "delivery" {
        for name in ["native_abi", "snapshot", "collection_prepare"] {
            matched(
                root,
                &results[name],
                if name == "collection_prepare" {
                    "preparation"
                } else {
                    "accepted"
                },
                comparison,
            )?;
            checked.push(name);
        }
        let dirty = &results["dirty"];
        let rows = series(dirty, "observations")?;
        if strict {
            admission::discarded(rows, suite)?;
        }
        let coordinates = [
            (1000, 1),
            (1000, 1),
            (1000, 100),
            (10000, 1),
            (10000, 100),
            (100000, 1),
            (100000, 100),
        ];
        ensure!(
            dirty["suite"] == suite && dirty["complete"] == true && rows.len() == coordinates.len(),
            "Incomplete dirty roster"
        );
        for (i, (row, (points, changed))) in rows.iter().zip(coordinates).enumerate() {
            let scope = if i == 0 {
                "sparse_dirty"
            } else {
                "fixed_dirty"
            };
            ensure!(
                row["scope"] == scope && row["points"] == points && row["changed"] == changed,
                "Incorrect dirty coordinate {scope}/{points}/{changed}"
            );
            let limit = series(&policy["fixed_dirty_baseline_limits"], "coordinates")?
                .iter()
                .find(|r| r["points"] == points && r["changed"] == changed && all);
            if let Some(limit) = limit {
                let proof = pairs::limited(
                    &json!({"suite":suite,"minimum":5,"shape":{"scope":scope,"points":points,"changed":changed},"rounds":row["candidate_rounds"],"limit":limit}),
                )?;
                ensure!(
                    proof["complete"] == true
                        && proof
                            .as_object()
                            .context("Missing approved scope")?
                            .iter()
                            .all(|(k, v)| row.get(k) == Some(v)),
                    "Invalid historical limitation for {points}/{changed}"
                );
            } else {
                ensure!(
                    row.get("baseline_status").is_none(),
                    "Misapplied baseline limitation"
                );
                if !all {
                    ensure!(
                        row["baseline_variant"]
                            == if points == 100000 {
                                "baseline-repaired"
                            } else {
                                "baseline"
                            },
                        "Misapplied collection cancellation fix"
                    );
                }
                matched(root, row, "dirty", comparison)?;
            }
        }
        checked.extend(["sparse_dirty", "fixed_dirty"]);
    }
    let workload = policy["workloads"]
        .as_object()
        .context("Missing workload policy")?;
    ensure!(
        workload.len() == 10 && checked.iter().all(|name| workload.contains_key(*name)),
        "Unknown performance workloads"
    );
    checked.sort_unstable();
    Ok(json!(checked))
}
