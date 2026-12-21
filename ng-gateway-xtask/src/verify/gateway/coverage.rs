//! Recompute measured rates over the actual coordinate selection. Only the
//! authenticated lifecycle recovery owner may withhold an original failed row.
use super::{
    acquisition::Workload as Host,
    admission,
    assembly::Product,
    attempts::PAIRS,
    matrix::{Coordinate, Group, Matrix},
    method::InputMode,
    mqtt::Workload as Broker,
    observation::{ChangeWindow, Clock, Ingress, Span},
    pairs::Decision,
    reference,
    resume::{self, Rejected},
    review::Timeline,
    shutdown,
    windows::Windows,
    Role, MEASUREMENT_NS,
};
use crate::verify::{
    evidence::Fingerprint,
    terminal::{ExitPolicy, ProcessFacts, TerminalState},
    Comparison,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    ptr,
};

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

/// Foundation persists only the owned host measurements. The independent receiver
/// replays the same registered coordinates, with no fallback to an earlier projection.
pub(in crate::verify) fn foundation_limits(root: &Path, dirty: &Value) -> AnyhowResult<()> {
    let matrix = Matrix::read(root, Comparison::Foundation)?;
    ensure!(
        dirty["complete"] == true
            && dirty["scope"] == Group::Changes.key()
            && dirty["profile"] == matrix.policy["host_profile"],
        "Incomplete or foreign Foundation change measurements"
    );
    let records = matrix.rows(Group::Changes, dirty)?;
    changes(root, &matrix, dirty, &records, None)
}

fn changes(
    root: &Path,
    matrix: &Matrix,
    dirty: &Value,
    records: &[(Coordinate, &Value)],
    rejected: Option<&Value>,
) -> AnyhowResult<()> {
    reference::active(dirty)?;
    let method = matrix.changes()?;
    method.check(dirty)?;
    admission::discarded(
        dirty["observations"]
            .as_array()
            .context("Missing dirty measurements")?,
        matrix.suite,
    )?;
    let candidate = &dirty["products"]["candidate"];
    let products = BTreeMap::<Product, Fingerprint<'_>>::deserialize(candidate)?;
    ensure!(
        products
            .keys()
            .copied()
            .eq([Product::Host, Product::Modbus, Product::Thingsboard])
            && products.values().collect::<BTreeSet<_>>().len() == products.len(),
        "Incomplete candidate products"
    );
    let events = Fingerprint::try_from(&dirty["cargo_events_sha256"]["candidate"])?;
    let source = Fingerprint::try_from(&dirty["source_sha256"])?;
    let mut timeline = Timeline::default();
    // Baseline program identities are authorized independently by DirtyBaseline::verify.
    let mut scored = |role: Role, sample: &Value| -> AnyhowResult<()> {
        timeline.clock(
            Clock::deserialize(&sample["execution"])?,
            Span::Measured(MEASUREMENT_NS),
        )?;
        let ingress = Ingress::deserialize(&sample["ingress"])?;
        ingress.verify()?;
        ensure!(
            sample["accepted_points"] == ingress.accepted
                && ProcessFacts::projection(&sample["actor"])?.verdict(ExitPolicy::Command)?
                    == TerminalState::Passed,
            "Substituted or interrupted {role:?} window"
        );
        if role == Role::Candidate {
            ensure!(
                Fingerprint::try_from(&sample["source_sha256"])? == source
                    && Fingerprint::try_from(&sample["cargo_events_sha256"])? == events
                    && sample["products"] == *candidate,
                "Substituted active change program"
            );
        }
        Ok(())
    };
    for &(key, row) in records {
        let Coordinate::Broker(Broker::Dirty(shape)) = key else {
            anyhow::bail!("Foreign fixed-change workload")
        };
        if let Some(reference) = method.role(&shape)? {
            ensure!(
                row.get("baseline_status").is_none() && row.get("candidate_rounds").is_none(),
                "Misapplied baseline limitation"
            );
            reference.verify(root, dirty, row)?;
            matched(
                root,
                matrix,
                key,
                row,
                rejected.is_some_and(|old| ptr::eq(old, row)),
            )?;
            if rejected.is_none() {
                for (i, pair) in row["pairs"]
                    .as_array()
                    .context("Missing scored pairs")?
                    .iter()
                    .enumerate()
                {
                    for role in Role::order(i + 1) {
                        let sample = &pair["results"][role.name()];
                        ChangeWindow::read(sample, shape.points, shape.changed)?;
                        scored(role, sample)?;
                    }
                }
            }
        } else {
            method.limited(shape)?.review(row)?;
            for round in row["candidate_rounds"]
                .as_array()
                .context("No candidate windows")?
            {
                scored(Role::Candidate, &round["results"]["candidate"])?;
            }
        }
    }
    Ok(())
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
                changes(root, matrix, data, &records, rejected)?;
                checked.extend(records.iter().map(|(key, _)| key.workload()));
                continue;
            }
            Group::Mapping | Group::Monitor => windows.workload(data, &records)?,
            Group::Delivery | Group::Native | Group::Preparation | Group::Snapshot => {}
        }
        for (key, row) in records {
            checked.insert(key.workload());
            if let Coordinate::Host(Host::Zero(_)) = key {
                matrix.zero.selection(row)?;
                if let Some(old) = row.get("rejected_reference_shutdown") {
                    shutdown::review(suite, old, row)?;
                }
            }
            matched(root, matrix, key, row, false)?;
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
pub(in crate::verify) mod tests {
    use crate::verify::{
        gateway::{
            matrix::Matrix,
            reference::{
                DirtyBaseline, Shape, NATIVE_FILES, NATIVE_WAIT_SHA, NATIVE_WAIT_SOURCE, OBSERVED,
                ORIGINAL, REVISION,
            },
        },
        Comparison,
    };
    use anyhow::{Context, Result as AnyhowResult};
    use serde::Deserialize;
    use serde_json::{json, Value};
    use std::path::Path;

    /// Hand-calculated fixture for the Foundation gate. Each coordinate has a separate trace inventory.
    pub(in crate::verify) fn fixed_observations(root: &Path) -> AnyhowResult<Value> {
        let matrix = Matrix::read(root, Comparison::Foundation)?;
        let source = "a".repeat(64);
        let products =
            json!({"host":"b".repeat(64),"image":"c".repeat(64),"thingsboard":"d".repeat(64)});
        let events = "e".repeat(64);
        let mut dirty = json!({"schema_version":2,"suite":"foundation","scope":"dirty","complete":true,
        "source_sha256":source,"profile":matrix.policy["host_profile"],
        "products":{"candidate":products},"cargo_events_sha256":{"candidate":events},
        "baseline_commit":REVISION,"baseline_source_sha256":ORIGINAL,"baseline_overlay_sha256":OBSERVED});
        for (variant, input, patch) in [
            ("baseline", OBSERVED, None),
            (
                "baseline-native-wait",
                NATIVE_WAIT_SOURCE,
                Some(NATIVE_WAIT_SHA),
            ),
        ] {
            let images =
                json!({"host":"1".repeat(64),"image":"2".repeat(64),"thingsboard":"3".repeat(64)});
            let build = "4".repeat(64);
            dirty["products"][variant] = images.clone();
            dirty["cargo_events_sha256"][variant] = json!(build);
            dirty["baseline_variants"][variant] = json!({"cargo_events_sha256":build,"artifacts":images,
            "effective_source_sha256":input,"cancellation_patch_sha256":patch,"changed_files":NATIVE_FILES});
        }
        let actor = json!({"exit_code":0,"termination_signal":null,"external_signal":null,"runner_error":null,
        "environment_stop":null,"cleanup_error":null,"term_sent":false,"kill_sent":false,
        "unretired_group_members_after_leader_exit":[]});
        let mut traces = 0u32;
        let mut trace = || {
            traces += 1;
            format!("{traces:064x}")
        };
        let mut observations = Vec::new();
        for (scope, points, changed, baseline) in [
            ("sparse_dirty", 1000, 1, Some("baseline")),
            ("fixed_dirty", 1000, 1, Some("baseline")),
            ("fixed_dirty", 1000, 100, Some("baseline")),
            ("fixed_dirty", 10000, 1, None),
            ("fixed_dirty", 10000, 100, Some("baseline-native-wait")),
            ("fixed_dirty", 100000, 1, None),
            ("fixed_dirty", 100000, 100, None),
        ] {
            let mut samples = Vec::new();
            for n in 1u64..=5 {
                let first = (observations.len() as u64 * 5 + n) * 80_000_000_000;
                let second = first + 40_000_000_000;
                let start = if baseline.is_some() && n % 2 == 1 {
                    second
                } else {
                    first
                };
                let end = start + 30_000_000_000;
                // Host process samples have their own time origin.
                let local = n * 1_000_000;
                let point = |at: u64| {
                    json!({"thermal_state":"steady","monotonic_ns":at.to_string(),
                "cpu_time_ns":n,"rss_bytes":1000*n,"threads":n+1,"open_file_descriptors":n+10})
                };
                let candidate = json!({"state":"PASSED","exit_code":0,"products":products,
                "source_sha256":source,"cargo_events_sha256":events,"actor":actor,
                "execution":{"start_ns":start,"end_ns":end,"terminal_sha256":trace()},
                "dirty_sha256":trace(),"ingress_sha256":trace(),"broker_sha256":trace(),
                "resources":{"start":point(local),"end":point(local + 21_000_000_000)},
                "window_ns":20_000_000_000_u64,"accepted_points":1000*n,"configured_points":points,
                "ingress":{"accepted":1000*n,"duration_ns":20_000_000_000_u64,"failed":0,
                    "allocation_requests":0,"allocated_bytes":0,"p99_ns":71,"point_key_copy_bytes":0,
                    "coverage_checks":1000*n,"coverage_dispositions":1000*n},
                "changed_points":1000,"confirmed_dirty_points":100*n,"replacement_count":1000-100*n});
                if let Some(variant) = baseline {
                    let mut previous = candidate.clone();
                    previous["source_sha256"] =
                        dirty["baseline_variants"][variant]["effective_source_sha256"].clone();
                    previous["products"] = dirty["products"][variant].clone();
                    previous["cargo_events_sha256"] = dirty["cargo_events_sha256"][variant].clone();
                    for field in ["dirty_sha256", "ingress_sha256", "broker_sha256"] {
                        previous[field] = json!(trace());
                    }
                    let previous_start = if n % 2 == 1 { first } else { second };
                    previous["execution"] = json!({"start_ns":previous_start,"end_ns":previous_start+30_000_000_000,"terminal_sha256":trace()});
                    let order = if n % 2 == 1 {
                        ["baseline", "candidate"]
                    } else {
                        ["candidate", "baseline"]
                    };
                    samples.push(
                        json!({"pair":n,"order":order,"attempt":1,"thermal_match":true,
                    "results":{"baseline":previous,"candidate":candidate}}),
                    );
                } else {
                    samples.push(
                        json!({"round":n,"order":["candidate"],"results":{"candidate":candidate}}),
                    );
                }
            }
            let mut row = if let Some(variant) = baseline {
                let mut paired = json!({"baseline_variant":variant,"pairs":samples,
                "thermally_matched_pairs":5,"throughput_ratio":1.0,"confirmed_throughput_ratio":1.0,
                "meets_minimum_throughput":true,"complete":true});
                if scope == "fixed_dirty" {
                    paired["meets_minimum_confirmed_throughput"] = json!(true);
                    paired["mqtt_confirmation_policy"] = json!({"target_percent":95,"minimum_percent":95,
                    "matched_pairs":5,"pairs_at_minimum":5,"verdict":"target_met"});
                }
                paired
            } else {
                let original = matrix.policy["fixed_dirty_baseline_limits"]["coordinates"]
                    .as_array()
                    .context("Missing approvals")?
                    .iter()
                    .find(|v| v["points"] == points && v["changed"] == changed)
                    .context("Missing reference")?;
                let pairs = match (points, changed) {
                    (10000, 1) => 3,
                    (100000, 1) => 1,
                    (100000, 100) => 0,
                    _ => anyhow::bail!("Wrong fixture shape"),
                };
                let mut old = original["original_pair_subset"].clone();
                old["valid_pairs"] = json!(pairs);
                let expected = json!({"baseline_status":"limited","original_valid_pairs":pairs,
                "thermally_matched_pairs":pairs,"original_failure":original["original_failure"],
                "original_pair_subset":old,"throughput_ratio":null,"confirmed_throughput_ratio":null,
                "successful_candidate_rounds":5,"complete":true,
                "candidate_medians":{"committed_points_per_second":150.0,"mqtt_confirmed_points_per_second":15.0,
                    "subsequent_value_replacements":700,"ending_rss_bytes":3000,"ending_threads":4,"ending_file_descriptors":13}});
                let shape =
                    Shape::deserialize(&json!({"scope":scope,"points":points,"changed":changed}))?;
                let measured = matrix.changes()?.limited(shape)?.measure(&samples)?;
                let mut verdict = serde_json::to_value(measured)?;
                assert_eq!(verdict, expected);
                verdict["candidate_rounds"] = Value::Array(samples);
                verdict
            };
            row["points"] = json!(points);
            row["changed"] = json!(changed);
            row["scope"] = json!(scope);
            observations.push(row);
        }
        dirty["observations"] = Value::Array(observations);
        Ok(dirty)
    }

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
