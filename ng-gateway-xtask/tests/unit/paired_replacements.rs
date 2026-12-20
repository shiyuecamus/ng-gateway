//! The rejected pair and its replacement both retain their original two process positions.
use super::{collect, Admission, Attempt, Budget, Comparison, Role, Scope, Shape};
use crate::verify::gateway::{
    admission,
    pairs::{self, Metric},
};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn shape(points: u32) -> Shape {
    Shape {
        scope: Scope::FixedDirty,
        points,
        changed: 100,
    }
}

fn failed(cause: Admission) -> Value {
    let mut hashes = json!({});
    for (i, key) in cause.required().iter().enumerate() {
        hashes[*key] = json!(format!("{i:064x}"));
    }
    match cause {
        Admission::Silence => json!({"state":"FAILED","exit_code":1,"detail":admission::SILENCE,
            "successful_collector_cycles_at_start":2,"successful_collector_cycles_at_end":2,"real_modbus_reads":8,"raw_sha256":hashes}),
        Admission::Collector => {
            json!({"state":"FAILED","exit_code":0,"detail":"Original frozen reference had a measured collector failure","collectors":{"success":8,"failed":1,"timeout":0,
            "scrapes_sha256":{"start":"1".repeat(64),"end":"2".repeat(64)}},"real_modbus_reads":[{"reads":8,"trace_sha256":"4".repeat(64)}],"raw_sha256":hashes})
        }
    }
}

fn passed(i: usize) -> Value {
    let hash = |offset: usize| format!("{:064x}", (i + 1) * 32 + offset);
    json!({"state":"PASSED","exit_code":0,"accepted_points":200,"confirmed_dirty_points":20,"window_ns":1_000_000_000,
        "dirty_sha256":hash(1),"broker_sha256":hash(2),"ingress_sha256":hash(3),
        "resources":{"start":{"thermal_state":"nominal"},"end":{"thermal_state":"nominal"}}})
}

/// R001. Re-read every attempt and reject missing or substituted earlier records.
#[test]
fn a_silent_baseline_replaces_the_pair_in_order_and_never_erases_the_original() -> AnyhowResult<()>
{
    let shape = shape(10_000);
    let lost = failed(Admission::Silence);
    let mut paths = BTreeMap::new();
    let mut visits = vec![];
    let mut budget = Budget::default();
    let result = collect(Comparison::Lifecycle, shape, &mut budget, None, |attempt| {
        let outcome = if visits.is_empty() {
            lost.clone()
        } else {
            passed(visits.len())
        };
        visits.push(attempt.role);
        assert!(paths.insert(attempt, outcome.clone()).is_none());
        Ok(outcome)
    })?;
    assert_eq!(visits.len(), 12);
    assert_eq!(
        visits[..6],
        [
            Role::Baseline,
            Role::Candidate,
            Role::Baseline,
            Role::Candidate,
            Role::Candidate,
            Role::Baseline
        ]
    );
    assert_eq!(budget.used, 1);
    assert_eq!(result["pairs"][0]["attempt"], 2);
    assert_eq!(result["discarded_baseline_input_loss"][0]["baseline"], lost);
    assert_eq!(
        result["discarded_baseline_input_loss"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    let verdict = pairs::compare(
        &crate::workspace_root()?,
        Metric::Changes(shape),
        &json!({"minimum_pairs":5,"throughput_retained_percent_minimum":95}),
        result["pairs"].as_array().context("No pairs")?,
    )?
    .summary;
    assert_eq!(verdict["thermally_matched_pairs"], 5);
    assert_eq!(verdict["complete"], true);
    let replay = |expected: &Value| {
        collect(
            Comparison::Lifecycle,
            shape,
            &mut Budget::default(),
            Some(expected),
            |attempt| {
                paths
                    .get(&attempt)
                    .cloned()
                    .context("Missing stored physical side")
            },
        )
    };
    assert_eq!(replay(&result)?, result);
    let mut omitted = result.clone();
    omitted
        .as_object_mut()
        .context("No attempts")?
        .remove("discarded_baseline_input_loss");
    assert!(replay(&omitted).is_err_and(|e| e.to_string().contains("replay omitted")));
    let mut one_side = result.clone();
    one_side["pairs"][0]["results"]["candidate"] =
        result["discarded_baseline_input_loss"][0]["candidate"].clone();
    assert!(replay(&one_side).is_err());
    for (key, bad) in [
        ("raw_sha256", json!({"terminal.json":"d".repeat(64)})),
        ("successful_collector_cycles_at_end", json!(3)),
        ("detail", json!("unrelated failure")),
        ("real_modbus_reads", json!(0)),
    ] {
        let mut wrong = lost.clone();
        wrong[key] = bad;
        assert!(!Admission::Silence.admitted(&wrong));
    }
    Ok(())
}

/// R002. Stop after the original two observations on any unrelated baseline or candidate failure.
#[test]
fn failed_candidate_and_unrelated_failure_never_trigger_a_retry() -> AnyhowResult<()> {
    for candidate_failure in [true, false] {
        let mut calls = 0;
        let mut budget = Budget::default();
        let report = collect(
            Comparison::Lifecycle,
            shape(10_000),
            &mut budget,
            None,
            |attempt| {
                calls += 1;
                Ok(match (attempt.role, candidate_failure) {
                    (Role::Baseline, true) => failed(Admission::Silence),
                    (Role::Candidate, false) => passed(calls),
                    _ => json!({"state":"FAILED","detail":"unrelated failure"}),
                })
            },
        )?;
        assert_eq!(calls, 2);
        assert_eq!(budget.used, 0);
        assert!(report.get("discarded_baseline_input_loss").is_none());
        assert!(report["pairs"][0]["results"]["baseline"]["state"] == "FAILED");
    }
    let mut budget = Budget::default();
    let mut calls = 0;
    let report = collect(
        Comparison::Collection,
        shape(10000),
        &mut budget,
        None,
        |ticket| {
            calls += 1;
            let mut sample = failed(Admission::Silence);
            sample["raw_sha256"]["terminal.json"] = json!(format!("{:064x}", calls + 10000));
            Ok(if ticket.role == Role::Baseline {
                sample
            } else {
                passed(calls)
            })
        },
    )?;
    assert_eq!(calls, 12);
    assert_eq!(budget.used, 5);
    assert_eq!(report["pairs"][0]["results"]["baseline"]["state"], "FAILED");
    assert_eq!(
        report["discarded_baseline_input_loss"]
            .as_array()
            .map(Vec::len),
        Some(5)
    );
    Ok(())
}

#[test]
fn a_candidate_with_a_contradictory_exit_may_not_consume_a_replacement() {
    let mut budget = Budget::default();
    let mut calls = 0;
    let rejected = collect(
        Comparison::Lifecycle,
        shape(10_000),
        &mut budget,
        None,
        |trial| {
            calls += 1;
            if trial.role == Role::Baseline {
                return Ok(failed(Admission::Silence));
            }
            let mut row = passed(calls);
            row["exit_code"] = json!(7);
            Ok(row)
        },
    );
    assert_eq!(calls, 2, "An unsuccessful candidate was retried");
    assert_eq!(budget.used, 0);
    assert!(rejected.is_err());
}

/// R061. The collector exception is a different fixed input and is never valid for lifecycle.
#[test]
fn collector_fault_replacement_belongs_to_its_exact_attempt_and_suite() -> AnyhowResult<()> {
    let rejected = failed(Admission::Collector);
    let mut wrong_reason = rejected.clone();
    wrong_reason["detail"] = json!("Lost subscriber");
    assert!(
        !Admission::Collector.admitted(&wrong_reason),
        "Foreign failure released an extra pair"
    );
    let mut order = Vec::new();
    let mut outcomes = BTreeMap::<Attempt, Value>::new();
    let report = collect(
        Comparison::Foundation,
        shape(1000),
        &mut Budget::default(),
        None,
        |ticket| {
            let value = if order.is_empty() {
                rejected.clone()
            } else {
                passed(order.len())
            };
            order.push(ticket.name());
            outcomes.insert(ticket, value.clone());
            Ok(value)
        },
    )?;
    assert_eq!(
        order[..4],
        [
            "fixed_dirty-1000-100-1-baseline",
            "fixed_dirty-1000-100-1-candidate",
            "fixed_dirty-1000-100-1-attempt-2-baseline",
            "fixed_dirty-1000-100-1-attempt-2-candidate"
        ]
    );
    assert_eq!(report["pairs"].as_array().map(Vec::len), Some(5));
    assert_eq!(
        report["discarded_original_collector_failure"][0]["baseline"],
        rejected
    );
    let replay = |suite| {
        collect(
            suite,
            shape(1000),
            &mut Budget::default(),
            Some(&report),
            |ticket| outcomes.get(&ticket).cloned().context("Missing attempt"),
        )
    };
    assert_eq!(replay(Comparison::Foundation)?, report);
    assert!(
        replay(Comparison::Lifecycle).is_err_and(|e| e.to_string().contains("replacement roster"))
    );
    let mut forged = report;
    forged["discarded_original_collector_failure"][0]["order"] = json!(["candidate", "baseline"]);
    assert!(admission::discarded(&[forged], Comparison::Foundation).is_err());
    Ok(())
}
