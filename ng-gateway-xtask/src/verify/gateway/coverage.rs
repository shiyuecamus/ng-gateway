//! Recompute measured rates over the actual coordinate selection. Only the
//! authenticated lifecycle recovery owner may withhold an original failed row.
use super::{
    acquisition::Workload as Host,
    admission,
    attempts::PAIRS,
    matrix::{Coordinate, Group, Matrix},
    method::InputMode,
    mqtt::Workload as Broker,
    pairs::{self, Decision},
    reference::{self, Shape},
    resume::{self, Rejected},
    shutdown,
    windows::Windows,
};
use crate::verify::Comparison;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path, ptr};

fn matched(
    root: &Path,
    matrix: &Matrix,
    key: Coordinate,
    row: &Value,
    rejected: bool,
) -> AnyhowResult<()> {
    let trials = row["pairs"]
        .as_array()
        .context("Missing comparison pairs")?;
    let decision = Decision::selected(root, matrix, key, trials)?;
    decision.review(row)?;
    if rejected {
        ensure!(
            !decision.complete,
            "Recovered row was not a rejected comparison"
        );
        return Ok(());
    }
    ensure!(
        trials.len() == PAIRS && decision.complete && row.get("error").is_none(),
        "Incomplete or failed paired observation for {}",
        key.label()
    );
    Ok(())
}

pub(super) fn verify(root: &Path, matrix: &Matrix, results: &Value) -> AnyhowResult<Value> {
    validate(root, matrix, results, None)
}

pub(super) fn unaffected<'a>(
    root: &Path,
    matrix: &Matrix,
    results: &'a Value,
) -> AnyhowResult<Rejected<'a>> {
    ensure!(
        matrix.suite == Comparison::Lifecycle,
        "Foreign recovery suite"
    );
    let rejected = resume::failed_coordinate(&results["dirty"])?;
    validate(root, matrix, results, Some(rejected.row))?;
    Ok(rejected)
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
    for &group in suite.groups() {
        let data = &results[group.key()];
        let expected = group != Group::Changes || rejected.is_none();
        ensure!(
            bool::deserialize(&data["complete"])? == expected
                && Comparison::deserialize(&data["suite"])? == suite,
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
                Coordinate::Host(Host::Zero(_)) => {
                    matrix.zero.selection(row)?;
                    if let Some(old) = row.get("rejected_reference_shutdown") {
                        shutdown::review(suite, old, row)?;
                    }
                }
                Coordinate::Broker(Broker::Dirty(shape))
                    if !changes(root, matrix, data, shape, row)? =>
                {
                    continue
                }
                _ => {}
            }
            matched(
                root,
                matrix,
                key,
                row,
                rejected.is_some_and(|old| ptr::eq(old, row)),
            )?;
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
    use super::{
        reference::{DirtyBaseline, Shape},
        Comparison,
    };
    use anyhow::{Context, Result as AnyhowResult};
    use serde::Deserialize;
    use serde_json::{json, Value};
    use std::path::Path;

    /// A legacy terminal or the 100,000-point repair cannot select this coordinate.
    #[test]
    fn progress_then_stall_requires_its_own_comparison_method() -> AnyhowResult<()> {
        for suite in [
            Comparison::Foundation,
            Comparison::Lifecycle,
            Comparison::Collection,
        ] {
            for variant in [Value::Null, json!("baseline"), json!("baseline-repaired")] {
                let row = json!({"scope":"fixed_dirty","points":10000,"changed":100,"baseline_variant":variant});
                assert!(
                    DirtyBaseline::for_shape(suite, Shape::deserialize(&row)?)?
                        .context("Missing correction")?
                        .verify(Path::new("."), &json!({}), &row)
                        .is_err(),
                    "{suite:?} {variant}"
                );
            }
        }
        Ok(())
    }
}
