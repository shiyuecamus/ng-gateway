//! Recompute measured rates over the actual coordinate selection. Only the
//! authenticated lifecycle recovery owner may withhold an original failed row.
use super::{
    acquisition::Workload as Host,
    admission,
    attempts::PAIRS,
    matrix::{Coordinate, Group, Matrix},
    method::InputMode,
    mqtt::Workload as Broker,
    pairs::{self, Metric},
    reference::{self, Shape},
    windows::Windows,
    Role,
};
use crate::verify::Comparison;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};

fn matched(root: &Path, key: Coordinate, row: &Value, policy: &Value) -> AnyhowResult<()> {
    let trials = row["pairs"]
        .as_array()
        .context("Missing comparison pairs")?;
    let metric = Metric::from(key);
    ensure!(
        trials.len() == PAIRS && row["complete"] == true && row["error"].is_null(),
        "Incomplete or failed paired observation for {}",
        key.label()
    );
    let result = pairs::compare(root, metric, policy, trials)?;
    result.review(row)?;
    let measured = &result.summary;
    ensure!(
        measured["thermally_matched_pairs"] == PAIRS,
        "Unmatched thermal cohort for {}",
        key.label()
    );
    if metric == Metric::Ingress {
        let mut verified = json!({});
        for role in [Role::Candidate, Role::Baseline] {
            verified[role.name()] = json!(trials
                .iter()
                .map(|p| &p["measured"][role.name()]["ingress"])
                .collect::<Vec<_>>());
        }
        pairs::decision(&verified, policy, &row["zero_rules"])?;
        let comparison = &measured["comparison"];
        ensure!(
            comparison["meets_minimum_throughput"] == true,
            "Zero-rule throughput below threshold"
        );
        if comparison["meets_ingress_p99_target"] == false {
            ensure!(
                row["latency_deviation"]
                    == json!({"target_percent":110,"observed_ratio":comparison["ingress_p99_ratio"],
                "delta_ns":comparison["ingress_p99_delta_ns"],"status":"target_exceeded"}),
                "Wrong recorded ingress latency deviation"
            );
        } else {
            ensure!(
                row.get("latency_deviation").is_none(),
                "Spurious ingress deviation"
            );
        }
    } else {
        ensure!(
            measured["complete"] == true,
            "Insufficient throughput for {}",
            key.label()
        );
        for field in [
            "slow_throughput_ratio",
            "confirmed_throughput_ratio",
            "mqtt_confirmation_policy",
            "meets_minimum_confirmed_throughput",
        ] {
            ensure!(
                row.get(field) == measured.get(field),
                "Unexpected {:?} metric {field}",
                metric
            );
        }
        if metric.confirmations().is_some() {
            ensure!(
                measured["meets_minimum_confirmed_throughput"] == true,
                "Missing independent MQTT confirmations"
            );
        }
    }
    Ok(())
}

pub(super) fn verify(root: &Path, matrix: &Matrix, results: &Value) -> AnyhowResult<Value> {
    validate(root, matrix, results, None)
}

pub(super) fn unaffected(
    root: &Path,
    matrix: &Matrix,
    results: &Value,
    rejected: &Value,
) -> AnyhowResult<()> {
    ensure!(
        matrix.suite == Comparison::Lifecycle
            && std::ptr::eq(
                rejected,
                super::resume::failed_coordinate(&results["dirty"])?
            ),
        "Foreign rejected lifecycle row"
    );
    validate(root, matrix, results, Some(rejected))?;
    Ok(())
}

fn changes(
    root: &Path,
    matrix: &Matrix,
    dirty: &Value,
    shape: Shape,
    row: &Value,
) -> AnyhowResult<bool> {
    if let Some(reference) = matrix.changes()?.role(&shape)? {
        ensure!(
            row.get("baseline_status").is_none() && row.get("candidate_rounds").is_none(),
            "Misapplied baseline limitation"
        );
        reference.verify(root, dirty, row)?;
        return Ok(true);
    }
    let rounds = row["candidate_rounds"]
        .as_array()
        .context("Missing limited observations")?;
    let proof = pairs::limited(matrix.suite, shape, rounds, matrix.limited(shape)?)?;
    ensure!(
        proof["complete"] == true
            && row.get("pairs").is_none()
            && row.get("baseline_variant").is_none()
            && proof
                .as_object()
                .context("Missing approved scope")?
                .iter()
                .all(|(k, v)| row.get(k) == Some(v)),
        "Invalid historical limitation for {}",
        shape.label()
    );
    Ok(false)
}

fn validate(
    root: &Path,
    matrix: &Matrix,
    results: &Value,
    rejected: Option<&Value>,
) -> AnyhowResult<Value> {
    let suite = matrix.suite;
    ensure!(
        results["zero_rules"].is_object() && results["zero_rules"]["scales"].is_array(),
        "zero_rules is missing its dedicated original receipt"
    );
    ensure!(
        results
            .as_object()
            .is_some_and(|groups| groups.len() == suite.groups().len()),
        "Foreign or missing workload group"
    );
    let mut checked = BTreeSet::new();
    let mut windows = Windows::default();
    let comparison = &matrix.policy["comparison"];
    for &group in suite.groups() {
        let data = &results[group.key()];
        let expected = group != Group::Changes || rejected.is_none();
        ensure!(
            data["complete"] == expected && data["suite"] == suite.name(),
            "Wrong group status or suite for {}",
            group.key()
        );
        let records = matrix.rows(group, data)?;
        match group {
            Group::Zero => {
                matrix.zero.check(data, InputMode::Current)?;
                reference::active(data)?;
            }
            Group::Changes => {
                reference::active(data)?;
                matrix.changes()?.check(data)?;
                admission::discarded(
                    data["observations"]
                        .as_array()
                        .context("No dirty observations")?,
                    suite,
                )?;
            }
            Group::Mapping | Group::Monitor => windows.workload(data, &records)?,
            Group::Delivery | Group::Native | Group::Preparation | Group::Snapshot => {}
        }
        for (key, row) in records {
            checked.insert(key.workload());
            match key {
                Coordinate::Host(Host::Zero(points)) => {
                    matrix.zero.selection(row)?;
                    if let Some(old) = row.get("rejected_reference_shutdown") {
                        super::shutdown::review(suite, old, row)?;
                    }
                    if matrix.zero.guarded(points.into()) {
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
                Coordinate::Broker(Broker::Dirty(shape))
                    if !changes(root, matrix, data, shape, row)?
                        || rejected.is_some_and(|old| std::ptr::eq(old, row)) =>
                {
                    continue
                }
                _ => {}
            }
            matched(root, key, row, comparison)?;
        }
    }
    let workloads = matrix.policy["workloads"]
        .as_object()
        .context("Missing workload policy")?;
    ensure!(
        workloads.len() == 10 && checked.iter().all(|key| workloads.contains_key(*key)),
        "Unknown performance workloads"
    );
    Ok(json!(checked))
}

#[cfg(test)]
mod tests {
    use super::reference::DirtyBaseline;
    use serde_json::{json, Value};
    use std::path::Path;

    /// A legacy terminal or the 100,000-point repair cannot select this coordinate.
    #[test]
    fn progress_then_stall_requires_its_own_comparison_method() {
        for suite in ["foundation", "lifecycle", "collection"] {
            for variant in [Value::Null, json!("baseline"), json!("baseline-repaired")] {
                let row = json!({"scope":"fixed_dirty","points":10000,"changed":100,"baseline_variant":variant});
                assert!(
                    DirtyBaseline::select(suite, &row)
                        .and_then(|method| method.verify(Path::new("."), &json!({}), &row))
                        .is_err(),
                    "{suite} {variant}"
                );
            }
        }
    }
}
