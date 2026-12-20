//! Exercise the separate historical cohorts, not a pooled or maximum observed sample.
use super::{original, Comparison, InputMode, Method, ZeroRole};
use crate::{
    verify::gateway::{
        acquisition::Workload,
        matrix::{Coordinate, Matrix},
        pairs::Decision,
        Role,
    },
    workspace_root,
};
use anyhow::Result as AnyhowResult;
use serde_json::{json, Value};
use std::fs;

fn method(suite: Comparison) -> AnyhowResult<Method> {
    Method::load(&workspace_root()?, suite)
}

/// R080 / R085 / R086. Execution and readback must name the same roles and exactly one additional method.
#[test]
fn only_lifecycle_borrows_the_zero_rule_repair_at_ten_thousand() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let ordinary = method(Comparison::Foundation)?;
    let guarded = method(Comparison::Lifecycle)?;
    let before = ordinary.inputs();
    let after = guarded.inputs();
    assert!(before.is_subset(&after));
    assert_eq!(
        after.difference(&before).copied().collect::<Vec<_>>(),
        [super::METHOD]
    );
    assert_eq!(method(Comparison::Delivery)?.inputs(), before);
    for suite in [
        Comparison::Foundation,
        Comparison::Lifecycle,
        Comparison::Collection,
        Comparison::Delivery,
    ] {
        let current = Method::load(&root, suite)?;
        let index = current.header()?;
        let replay = Method::load(&root, suite)?;
        replay.check(&index, InputMode::Current)?;
        for points in [1000, 10000, 100000] {
            let expected =
                if points == 100000 || (suite == Comparison::Lifecycle && points == 10000) {
                    ZeroRole::Repaired
                } else {
                    ZeroRole::Original
                };
            let selected = current.select(points)?;
            assert_eq!(selected, expected);
            assert_eq!(selected, replay.select(points)?);
            let mut observed = json!({"points":points,"baseline_role":selected.name(),"baseline_observed_source_sha256":selected.overlay().hash()});
            assert_eq!(
                replay.guard(points).is_some(),
                suite == Comparison::Lifecycle && points == 10000
            );
            if replay.guard(points).is_some() {
                observed["original_rate_guard"] = json!({});
            }
            replay.selection(&observed)?;
            observed["baseline_role"] = json!(if expected == ZeroRole::Repaired {
                "baseline"
            } else {
                "baseline-repaired"
            });
            assert!(replay.selection(&observed).is_err());
        }
        assert!(current.select(9999).is_err());
    }
    Ok(())
}

/// R081. All seven historical wrong-suite, wrong-version and substituted receipt cases.
#[test]
fn release_and_replay_schemas_are_owned_by_the_caller() -> AnyhowResult<()> {
    let guarded = method(Comparison::Lifecycle)?;
    let foundation = method(Comparison::Foundation)?;
    let current = guarded.header()?;
    guarded.check(&current, InputMode::Current)?;
    foundation.check(&json!({"schema_version":2}), InputMode::Historical)?;
    foundation.check(&json!({"schema_version":3}), InputMode::Current)?;
    let replace = |field: &str, value: Value| {
        let mut bad = current.clone();
        bad["baseline_method"][field] = value;
        bad
    };
    for (case, test, mode) in [
        (current.clone(), &foundation, InputMode::Current),
        (current.clone(), &guarded, InputMode::Historical),
        (json!({"schema_version":3}), &guarded, InputMode::Current),
        (json!({"schema_version":5}), &guarded, InputMode::Current),
        (
            json!({"schema_version":4,"baseline_method":current["baseline_method"]}),
            &guarded,
            InputMode::Current,
        ),
        (
            replace("patch_sha256", json!("0".repeat(64))),
            &guarded,
            InputMode::Current,
        ),
        (replace("points", json!(1000)), &guarded, InputMode::Current),
    ] {
        assert!(test.check(&case, mode).is_err(), "{case}");
    }
    assert!(foundation
        .check(
            &json!({"schema_version":3,"baseline_method":null}),
            InputMode::Current
        )
        .is_err());
    Ok(())
}

/// R082 / R084. Changes to type, scope, arithmetic, group cardinality and evidence reuse are independent.
#[test]
fn historical_windows_are_not_chosen_by_the_receipt() -> AnyhowResult<()> {
    let raw = fs::read(workspace_root()?.join(super::METHOD))?;
    let body: Value = serde_json::from_slice(&raw)?;
    original(&body)?;
    for (key, changed) in [
        ("points", json!(1000)),
        ("id", json!("different")),
        ("original_cohorts", json!({})),
        ("reference_statistic", json!("maximum")),
    ] {
        let mut bad = body.clone();
        bad[key] = changed;
        assert!(original(&bad).is_err(), "{key}");
    }
    let slug = "foundation-cancellation-evaluation";
    let first = &body["original_cohorts"][slug]["receipt_sha256"][0];
    for (field, value) in [
        (
            "original_points_per_second",
            json!([74650, 74650, 74650, 74650]),
        ),
        ("receipt_sha256", json!(vec![first; 5])),
    ] {
        let mut bad = body.clone();
        bad["original_cohorts"][slug][field] = value;
        assert!(original(&bad).is_err(), "{field}");
    }
    let mut bad = body;
    bad["original_cohorts"][slug]["original_points_per_second"][0] = json!(74500);
    assert!(original(&bad).is_err());
    Ok(())
}

/// R083 / R087. The floor is exactly half a point above 75857 and never waives the relative requirement.
#[test]
fn the_higher_cohort_median_is_an_additional_exact_guard() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let method = method(Comparison::Lifecycle)?.header()?["baseline_method"].clone();
    let matrix = Matrix::read(&root, Comparison::Lifecycle)?;
    let check = |amount: u64,
                 seconds: u64,
                 n: usize,
                 relative: Option<bool>,
                 thermal: bool|
     -> AnyhowResult<Value> {
        let side = |points, temp: &str| {
            json!({"state":"OBSERVED","process":{"start":{"thermal_state":temp},"end":{"thermal_state":temp}},
            "exit_code":0,"ingress":{"accepted":points,"duration_ns":seconds*1_000_000_000u64,"p99_ns":1}})
        };
        let base = if relative == Some(false) {
            amount * 2
        } else {
            amount
        };
        let observations=(1..=n).map(|pair|json!({"pair":pair,"order":Role::order(pair),"measured":{
            "baseline":side(base,"nominal"),"candidate":side(amount, if thermal {"nominal"} else {"hot"})}})).collect::<Vec<_>>();
        let decision = Decision::selected(
            &root,
            &matrix,
            Coordinate::Host(Workload::Zero(10000)),
            &observations,
        )?;
        let guard = &decision.summary["original_rate_guard"];
        Ok(
            json!({"original_rate_guard":guard,"combined":guard["meets_minimum"].as_bool().map(|_|decision.complete)}),
        )
    };
    let initial = check(0, 1, 0, None, false)?;
    assert_eq!(
        initial["original_rate_guard"],
        json!({"original_cohort_medians_points_per_second":{
        "foundation-cancellation-evaluation":74650.0,"lifecycle-registered-preflight":79850.0},
        "reference_points_per_second":79850.0,"minimum_candidate_points_per_second":75857.5,"meets_minimum":null})
    );
    for (points, seconds, rows, relative, thermal, combined, guard) in [
        (74750, 1, 5, Some(true), true, Some(false), Some(false)),
        (75857, 1, 5, Some(true), true, Some(false), Some(false)),
        (75858, 1, 5, Some(true), true, Some(true), Some(true)),
        (75858, 1, 5, Some(false), true, Some(false), Some(true)),
        (80000, 1, 4, None, true, None, None),
        (80000, 1, 5, None, false, None, None),
        (151715, 2, 5, Some(true), true, Some(true), Some(true)),
        (151714, 2, 5, Some(true), true, Some(false), Some(false)),
    ] {
        let outcome = check(points, seconds, rows, relative, thermal)?;
        assert_eq!(outcome["combined"], json!(combined));
        assert_eq!(
            outcome["original_rate_guard"]["meets_minimum"],
            json!(guard)
        );
    }
    let mut forged = method;
    forged["original_cohorts"]["lifecycle-registered-preflight"]["original_points_per_second"][1] =
        json!(1);
    assert!(
        super::verify_guard(&forged).is_err_and(|error| error.to_string().contains("lifecycle"))
    );
    Ok(())
}
