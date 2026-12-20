//! Evidence of a latency deviation is kept separately from the hard throughput condition.
use super::{
    ingress::{self, TraceSet},
    matrix::Matrix,
    pairs,
    staging::catalog,
    Role, Window,
};
use crate::{
    verify::{gateway::coverage, Comparison},
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{fs, path::Path};

const HEADER: &str = "publication_offset_ns\tingress_latency_ns\taccepted\tfailed\n";
const BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const LIVE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn observations(dir: &Path, accepted: u64, latency: u64) -> AnyhowResult<Value> {
    let mut pairs = Vec::new();
    for i in 0..5 {
        let mut pair = json!({"pair":i});
        for (role, points, p99, extra) in [
            ("baseline", 100, 100, 0),
            ("candidate", accepted, latency, 1),
        ] {
            let path = format!("zero_rules-{i}-{role}.tsv");
            let offset = 5_000_000_000u64 + 2 * i + extra;
            fs::write(
                dir.join(&path),
                format!("{HEADER}{offset}\t{p99}\t{points}\t0\n"),
            )?;
            pair[role] = json!({"trace":path,"accepted":points,"ingress_p99_ns":p99,"duration_ns":20_000_000_000u64});
        }
        pairs.push(pair);
    }
    Ok(
        json!({"profile":"release","candidate_source_sha256":LIVE,"baseline_source_sha256":BASE,"pairs":pairs}),
    )
}

fn result(count: u64, latency: u64) -> Value {
    let met = latency <= 110;
    json!({"state":"pair_evidence_verified","throughput_ratio":count as f64/100.0,"ingress_p99":{
        "baseline_ns":100.0,"candidate_ns":latency as f64,"absolute_delta_ns":(latency as f64-100.0).abs(),
        "ratio":latency as f64/100.0,"optimization_target_percent":110,
        "target_status":if met{"target_met"}else{"target_exceeded"},
        "tracking_status":if met{"not_required"}else{"deviation_recorded"}}})
}

fn read(dir: &Path, raw: &Value, report: &Value) -> AnyhowResult<()> {
    let policy = catalog::policy(&workspace_root()?)?;
    ingress::sources(raw, LIVE, BASE)?;
    let rows = raw["pairs"].as_array().context("Missing pairs")?;
    let window = serde_json::from_value::<Window>(policy["observation"].clone())?;
    let mut traces = TraceSet::default();
    let mut frames = json!({});
    for role in [Role::Baseline, Role::Candidate] {
        let mut data = vec![];
        for row in rows {
            let named = &row[role.name()];
            let trace = traces.original(dir, named.get("trace").and_then(Value::as_str), window)?;
            trace.match_summary(named)?;
            data.push(trace.data);
        }
        frames[role.name()] = json!(data);
    }
    let measured = score(&frames, &policy["comparison"])?;
    ensure!(
        measured.proof()? == *report,
        "Final zero-rule decision differs from its verified raw observations"
    );
    Ok(())
}

fn score(frames: &Value, policy: &Value) -> AnyhowResult<pairs::IngressScore> {
    pairs::IngressScore::original(
        frames["baseline"]
            .as_array()
            .context("No original baseline")?,
        frames["candidate"]
            .as_array()
            .context("No original candidate")?,
        policy,
    )
}

/// R029. Six p99 boundaries, a low throughput pair, a mislabelled decision, and an incomplete roster.
#[test]
fn retain_measured_latency_without_relaxing_the_throughput_floor() -> AnyhowResult<()> {
    let owner = tempfile::tempdir()?;
    let dir = owner.path().canonicalize()?;
    for p99 in [90, 105, 106, 110, 111, 196] {
        read(&dir, &observations(&dir, 95, p99)?, &result(95, p99))?;
    }
    assert!(read(&dir, &observations(&dir, 94, 196)?, &result(94, 196))
        .is_err_and(|e| e.to_string().contains("hard minimum")));
    let mut raw = observations(&dir, 95, 111)?;
    let mut false_claim = result(95, 111);
    false_claim["ingress_p99"]["target_status"] = json!("target_met");
    for wrong in [false_claim, json!({})] {
        assert!(read(&dir, &raw, &wrong).is_err_and(|e| e.to_string().contains("decision differs")));
    }
    raw["pairs"].as_array_mut().context("No pairs")?.pop();
    assert!(read(&dir, &raw, &result(95, 111)).is_err_and(|e| e
        .to_string()
        .contains("Too few independent zero-rule comparison pairs")));
    Ok(())
}

/// R030. Ten correctly named sets of ingress counts are still missing the dedicated workload sources.
#[test]
fn a_generic_ingress_table_cannot_qualify_any_full_gateway_suite() -> AnyhowResult<()> {
    let owner = tempfile::tempdir()?;
    let dir = owner.path().canonicalize()?;
    let root = workspace_root()?;
    let policy = catalog::policy(&root)?;
    let mut table = json!({});
    for key in policy["workloads"]
        .as_object()
        .context("No workload registration")?
        .keys()
    {
        table[key] = observations(&dir, 95, 105)?["pairs"].take();
    }
    let matrix = Matrix::read(&root, Comparison::Foundation)?;
    let failure = coverage::verify(&root, &matrix, &table).expect_err("Generic coverage");
    assert!(
        failure
            .to_string()
            .contains("zero_rules is missing its dedicated original receipt"),
        "{failure:#}"
    );
    Ok(())
}

/// R031. The original historical threshold was 105%, independent of today's 110% optimization target.
#[test]
fn historical_terminal_cannot_inherit_the_current_optimization_target() -> AnyhowResult<()> {
    let policy = catalog::policy(&workspace_root()?)?["comparison"].take();
    let row = |n, p| json!({"accepted":n,"duration_ns":1_000_000_000,"p99_ns":p});
    let mut input = json!({"policy":policy,"frames":{"baseline":vec![row(100,100);5],"candidate":vec![row(95,106);5]}});
    for (key, replacement) in [
        ("minimum_pairs", 4),
        ("throughput_retained_percent_minimum", 94),
        (
            "historical_zero_rules_ingress_p99_ratio_percent_maximum",
            106,
        ),
        ("zero_rules_ingress_p99_optimization_target_percent", 111),
    ] {
        let mut bad = input.clone();
        bad["policy"][key] = json!(replacement);
        assert!(score(&bad["frames"], &bad["policy"])
            .is_err_and(|e| e.to_string().contains("policy differs")));
    }
    let measured = score(&input["frames"], &input["policy"])?;
    assert_eq!(measured.proof()?, result(95, 106));
    input["historical"] = json!({"baseline_medians":{"points_per_second":100.0,"ingress_p99_ns":100.0},
        "candidate_medians":{"points_per_second":95.0,"ingress_p99_ns":106.0},
        "throughput_ratio":0.95,"ingress_p99_ratio":1.06,"terminal":"THRESHOLD_FAILED"});
    assert_eq!(
        measured.historical(&input["historical"])?["terminal"],
        "THRESHOLD_FAILED"
    );
    for state in ["PASSED", "FAILED", "INTERRUPTED"] {
        let mut bad = input.clone();
        bad["historical"]["terminal"] = json!(state);
        assert!(measured
            .historical(&bad["historical"])
            .is_err_and(|e| e.to_string().contains("Historical Modbus terminal")));
    }
    input["historical"]["ingress_p99_ratio"] = json!(1.05);
    assert!(measured
        .historical(&input["historical"])
        .is_err_and(|e| e.to_string().contains("Historical Modbus terminal")));
    Ok(())
}

/// R032. Replacing a filename, body, source, count or success flag changes the evidence.
#[test]
fn raw_counts_and_their_independent_origins_survive_replay() -> AnyhowResult<()> {
    let owner = tempfile::tempdir()?;
    let dir = owner.path().canonicalize()?;
    let data = observations(&dir, 95, 105)?;
    let reject = |input: &Value, reason: &str| {
        let failure = read(&dir, input, &result(95, 105)).expect_err("Invalid evidence");
        assert!(format!("{failure:#}").contains(reason), "{failure:#}");
    };
    let mut missing = data.clone();
    missing["pairs"][0]["candidate"]
        .as_object_mut()
        .context("Missing sample")?
        .remove("trace");
    reject(&missing, "Missing raw ingress observation");
    missing["pairs"][0]["candidate"]["trace"] = json!("../candidate.tsv");
    reject(&missing, "Missing raw ingress observation");
    let mut bad = data.clone();
    bad["pairs"][0]["candidate"]["accepted"] = json!(100);
    reject(&bad, "Ingress summary differs from raw data");
    bad = data.clone();
    bad["baseline_source_sha256"] = json!("c".repeat(64));
    reject(&bad, "frozen baseline");
    let trace = dir.join("zero_rules-0-candidate.tsv");
    fs::write(&trace, format!("{HEADER}5000000000\t105\t95\t1\n"))?;
    reject(&data, "contains failures");
    fs::copy(dir.join("zero_rules-0-baseline.tsv"), &trace)?;
    reject(&data, "Reused raw ingress observation");
    Ok(())
}
