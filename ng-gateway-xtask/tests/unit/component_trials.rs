//! Independent collection axes and adversarial delivery trial coordinates.
use super::{summarize, Domain, Input, Profiler};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn state() -> Input {
    let mut rows = Vec::new();
    for n in 1..=5 {
        let base = |name: &str| {
            json!({"workload":name,"run":n,"p50_ns":n,"p95_ns":n+1,"p99_ns":n+2,"max_ns":n+3,
            "ops_per_sec":1,"retained_bytes_peak":1,"post_drop_leak_bytes":0})
        };
        let mut dirty = |name: &str, devices: usize, points: usize, delta: usize, fixed: bool| {
            let mut row = base(name);
            row["devices"] = json!(devices);
            row["points_per_device"] = json!(points);
            row["dirty_points"] = json!(delta);
            for key in [
                "iterations",
                "cow_copied_bytes_max",
                "words_scanned_per_drain",
            ] {
                row[key] = json!(1);
            }
            if fixed {
                row["retained_bytes_steady"] = json!(1);
            }
            rows.push(row);
        };
        for devices in [100, 1000, 10000, 50000, 100000] {
            dirty("fixed_1_dirty_scale_devices", devices, 64, 1, true);
        }
        for points in [64, 1024, 16384, 100000] {
            dirty("fixed_1_dirty_scale_points", 1, points, 1, true);
        }
        for (name, changed) in [
            ("sparse_update", 1),
            ("full_page_update", 64),
            ("full_channel_update", 1000),
        ] {
            dirty(name, 1, 1000, changed, false);
        }
        let mut held = base("long_payload_and_old_reader");
        held["payload_bytes"] = json!(32768);
        held["iterations"] = json!(1);
        rows.push(held);
        let mut churn = base("config_churn_concurrent_readers");
        churn["torn_reads"] = json!(0);
        churn["reloads"] = json!(1);
        churn["concurrent_reads"] = json!(1);
        rows.push(churn);
    }
    let runs = (1..=5)
        .map(|n| json!({"run":n,"real_s":4,"user_cpu_s":1,"sys_cpu_s":2,"peak_rss_bytes":100}))
        .collect();
    Input {
        domain: Domain::Collection,
        rows,
        processes: BTreeMap::from([(Profiler::State, runs)]),
    }
}

/// R058. Count the original 14 coordinates and keep the maximum post-drop observation.
#[test]
fn all_state_windows_and_leak_observations_are_kept() -> AnyhowResult<()> {
    let actual = summarize(&state())?;
    let rows = actual["summary"].as_array().context("No profile rows")?;
    assert_eq!(rows.len(), 14);
    assert!(rows
        .iter()
        .all(|s| s["runs"] == 5 && s["median_p99_ns"] == 5));
    assert_eq!(actual["failures"], json!([]));
    let mut leak = state();
    leak.rows.last_mut().context("Missing sample")?["post_drop_leak_bytes"] = json!(1);
    assert!(summarize(&leak)?["failures"]
        .as_array()
        .is_some_and(|failures| failures
            .iter()
            .any(|f| f.as_str().is_some_and(|s| s.contains("retained memory")))));
    Ok(())
}

#[test]
fn counters_and_throughput_require_real_work_in_every_trial() {
    let mut accepted = Vec::new();
    for (index, key) in [
        (13, "concurrent_reads"),
        (13, "reloads"),
        (0, "iterations"),
        (0, "ops_per_sec"),
    ] {
        let mut data = state();
        data.rows[index][key] = json!(0);
        if summarize(&data).is_ok_and(|value| value["failures"] == json!([])) {
            accepted.push(key);
        }
    }
    assert!(accepted.is_empty(), "Zero-work sample passed: {accepted:?}");
}

/// R070. Equal total cardinality cannot promote a foreign workload.
#[test]
fn every_delivery_label_must_be_registered() {
    let mut rows = Vec::new();
    for (family, expected) in [("northward", 8), ("codec", 6), ("ws", 9)] {
        for number in 0..expected {
            for trial in 1..=5 {
                rows.push(json!({"_suite":family,"workload":format!("unregistered_{number}"),"run":trial}));
            }
        }
    }
    assert_eq!(rows.len(), 115);
    let invalid = Input {
        domain: Domain::Delivery,
        rows,
        processes: BTreeMap::new(),
    };
    assert!(summarize(&invalid).is_err_and(|e| e.to_string().contains("Unregistered")));
}

/// R071. Duplicate, absent, wrong scalar type and wrong axis each fail independently.
#[test]
fn no_trial_can_substitute_another_run_or_scale() -> AnyhowResult<()> {
    summarize(&state())?;
    for fault in 0..6 {
        let mut trial = state();
        match fault {
            0 => {
                trial.rows.pop();
            }
            1 => {
                let n = trial.rows.len();
                trial.rows[n - 1] = trial.rows[n - 2].clone();
            }
            2 => trial.rows[0]["run"] = json!(true),
            3 => trial.rows[0]["retained_bytes_peak"] = Value::Null,
            4 => trial.rows[0]["retained_bytes_peak"] = json!(1.25),
            _ => trial.rows[0]["dirty_points"] = json!(true),
        }
        assert!(summarize(&trial).is_err(), "{fault}");
    }
    Ok(())
}

/// R072. Supply all surrounding fields so the missing witness remains the reason for rejection.
#[test]
fn missing_d2_allocations_and_ws_serializations_fail_at_the_exact_measurement() {
    for (suite,workload,missing,fields) in [
        ("codec","d2_borrowed_vs_owned_1000","borrowed_allocations",
            "samples wire_bytes owned_p50_ns owned_p99_ns borrowed_p50_ns borrowed_p99_ns speedup iterations owned_allocations owned_allocated_bytes borrowed_allocated_bytes"),
        ("ws","ws_sparse_delta_128","serializations_total",
            "subscribers serializations_per_tick tick_p50_ns tick_p95_ns tick_p99_ns ops_per_sec post_drop_leak_bytes points ticks cache_hits_total body_bytes peak_retained_bytes")
    ]{
        let mut row=json!({"_suite":suite,"workload":workload,"run":1,"json_byte_identical":true});
        for key in fields.split_ascii_whitespace(){row[key]=json!(1);}
        let error=summarize(&Input{domain:Domain::Delivery,rows:vec![row],processes:BTreeMap::new()}).expect_err("Missing metric was accepted");
        assert!(error.to_string().contains(&format!("invalid measurement {missing}")),"{error:#}");
    }
}
