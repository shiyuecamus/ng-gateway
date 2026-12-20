//! The timer's platform and its unit both belong to the measured child.
use super::{
    check_allocator, hash, measure_usage, native_cases, profile_rows, Execution, Profiler, Timer,
    Trials,
};
use anyhow::{Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

#[test]
fn allocator_totals_follow_the_ordered_callbacks_and_selected_core() -> AnyhowResult<()> {
    let sdk = "a".repeat(64);
    let image = "b".repeat(64);
    let host = "c".repeat(64);
    let core = "d".repeat(64);
    let output = "e".repeat(64);
    let name = "ng_gateway_core-1234567890abcdef";
    let trace = "ng-gateway.foundation.collection-image.v1\nordinal\tallocations\tallocated_bytes\n1\t3\t30\n2\t2\t50\n";
    let log = |extension| {
        json!({"path":format!("/source/target/run/components/image-allocator.{extension}"),
        "bytes":100,"sha256":output})
    };
    let process = json!({"state":"PASSED","cwd":"/source/ng-gateway-core","at_utc":"2026-12-17T00:00:01Z",
        "argv":[format!("/source/target/measurement/deps/{name}"),native_cases::COLLECTOR,"--ignored","--exact","--show-output","--test-threads=1"],
        "monotonic_ns":{"start":1,"end":1_000_000_001},"elapsed_seconds":1.0,
        "termination_signal":null,"exit_code":0,"external_signal":null,"term_sent":false,"kill_sent":false,
        "environment_stop":null,"cleanup_error":null,"runner_error":null,"unretired_group_members_after_leader_exit":[],
        "log":log("stdout"),"stderr":log("stderr"),"minimum_free_bytes":null,"free_bytes_at_start":null});
    let raw = json!({"sdk_build_id":sdk,"profilers":{"state":{"executable":name,"sha256":core}},
        "allocator_witness":{"case":native_cases::COLLECTOR,"sdk_build_id":sdk,"image_sha256":image,
        "trace_sha256":hex::encode(Sha256::digest(trace.as_bytes())),"output_sha256":output,"executable_sha256":core,
        "callbacks":2,"allocations":5,"allocated_bytes":80,"samples":[[3,30],[2,50]],"process":process,
        "build":{"role":"candidate","events_sha256":sdk,"metadata_sha256":sdk,"terminal_sha256":sdk,
            "products":{"host":host,"image":image}}}});
    check_allocator(&raw)?;
    for (field, value) in [
        ("/callbacks", json!(1)),
        ("/allocations", json!(6)),
        ("/allocated_bytes", json!(81)),
        ("/samples", json!([[2, 50], [3, 30]])),
        ("/samples", json!([[u64::MAX, u64::MAX], [1, 2]])),
        ("/trace_sha256", json!(image)),
        ("/executable_sha256", json!(host)),
        ("/process/argv/0", json!("/another/core")),
        ("/process/log/sha256", json!(host)),
        (
            "/build/products",
            json!({"host":host,"image":image,"kafka":core}),
        ),
    ] {
        let mut other = raw.clone();
        *other["allocator_witness"]
            .pointer_mut(field)
            .context("No witness field")? = value;
        assert!(
            check_allocator(&other).is_err(),
            "Accepted substituted allocator evidence: {field}"
        );
    }
    Ok(())
}

#[test]
fn time_samples_use_the_original_os_units_and_consume_each_line_exactly_once() -> AnyhowResult<()> {
    let apple="        0.12 real         0.05 user         0.01 sys\n          2048  maximum resident set size\n             0  swaps\n";
    let linux = "NG_PROFILE_USAGE 0.12 0.05 0.01 2\n";
    let expected =
        json!({"run":2,"real_s":0.12,"user_cpu_s":0.05,"sys_cpu_s":0.01,"peak_rss_bytes":2048});
    assert_eq!(measure_usage(Timer::Darwin, 2, apple)?, expected);
    assert_eq!(measure_usage(Timer::Linux, 2, linux)?, expected);
    for (platform, raw) in [
        (Timer::Darwin, linux),
        (Timer::Linux, apple),
        (Timer::Darwin, "0.12 real 0.05 user 0.01 sys\n"),
        (Timer::Linux, "NG_PROFILE_USAGE NaN 0.05 0.01 2\n"),
        (
            Timer::Linux,
            "NG_PROFILE_USAGE 1 1 1 18446744073709551615\n",
        ),
        (Timer::Linux, "NG_PROFILE_USAGE 1 0 -1 2\n"),
        (
            Timer::Darwin,
            "1 real 1 user 0 sys\n0 maximum resident set size\n",
        ),
    ] {
        assert!(measure_usage(platform, 2, raw).is_err(), "{raw}");
    }
    for (platform, raw) in [(Timer::Darwin, apple), (Timer::Linux, linux)] {
        assert!(measure_usage(platform, 1, &raw.repeat(2)).is_err());
    }
    Ok(())
}

#[test]
fn component_cases_cannot_supply_a_sibling_process_or_a_different_trial() -> AnyhowResult<()> {
    let profile = Profiler::Codec;
    let mut text = format!("running 1 test\ntest {} ... ", profile.case());
    for n in 0..6 {
        text.push_str(&format!(
            "DELIVERY_CODEC_JSON:{{\"workload\":\"probe-{n}\",\"run\":2}}\n"
        ));
    }
    text.push_str("ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out; finished in 0.01s\n");
    let rows = profile_rows(&text, profile, 2)?;
    assert_eq!(rows.len(), 6);
    assert!(rows.iter().all(|row| row["_suite"] == "codec"));
    for bad in [
        text.replacen("\"run\":2", "\"run\":1", 1),
        text.replacen("\"run\":2", "\"run\":1,\"run\":2", 1),
        text.replace("DELIVERY_CODEC_JSON:", "DELIVERY_WS_JSON:"),
        text.replace("probe-1", "probe-0"),
        text.replace("1 passed", "0 passed"),
        text.replace("0 ignored", "1 ignored"),
    ] {
        assert!(profile_rows(&bad, profile, 2).is_err());
    }
    Ok(())
}

#[test]
fn each_timed_program_has_one_non_overlapping_process_and_the_right_case() -> AnyhowResult<()> {
    let program = "ng_gateway_core-1234567890abcdef";
    let owner = Profiler::State;
    let row = |n: u64, start: u64| -> AnyhowResult<serde_json::Value> {
        let stem = format!("/source/target/verification-owned/components/state-run-{n}");
        let log = |ext: &str| json!({"path":format!("{stem}.{ext}"),"sha256":format!("{n:064x}"),"bytes":10});
        let terminal = json!({"cwd":"/source","state":"PASSED","at_utc":"2026-12-17T00:00:01Z",
            "argv":["/usr/bin/time","-l","-o",format!("{stem}.usage"),format!("/source/target/measurement/deps/{program}"),
                "--exact",owner.case(),"--ignored","--nocapture","--test-threads=1"],
            "monotonic_ns":{"start":start,"end":start+1_000_000_000},"elapsed_seconds":1.0,
            "termination_signal":null,"exit_code":0,"external_signal":null,"term_sent":false,"kill_sent":false,
            "environment_stop":null,"cleanup_error":null,"runner_error":null,"unretired_group_members_after_leader_exit":[],
            "log":log("stdout"),"stderr":log("stderr"),"minimum_free_bytes":null,"free_bytes_at_start":null});
        Ok(
            json!({"process":terminal,"terminal_sha256":hash(&terminal)?,"run":n,"profiler":owner,"case":owner.case(),
            "timer":"darwin","time_output":"sample","rows_sha256":"b".repeat(64),"executable_sha256":"a".repeat(64)}),
        )
    };
    let first = row(1, 100)?;
    let next = row(2, 1_000_000_100)?;
    let overlapping = row(2, 101)?;
    let mut runs = Trials::default();
    runs.observe(&Execution::deserialize(&first)?, &first["process"], program)?;
    assert!(runs
        .observe(
            &Execution::deserialize(&overlapping)?,
            &overlapping["process"],
            program
        )
        .is_err());
    runs.observe(&Execution::deserialize(&next)?, &next["process"], program)?;
    for (n, replacement) in [
        (1, "-f"),
        (3, "/source/other.usage"),
        (4, "/other/program"),
        (6, Profiler::Northward.case()),
    ] {
        let mut changed = first.clone();
        changed["process"]["argv"][n] = json!(replacement);
        changed["terminal_sha256"] = json!(hash(&changed["process"])?);
        let trial = Execution::deserialize(&changed)?;
        assert!(Trials::default()
            .observe(&trial, &changed["process"], program)
            .is_err());
    }
    Ok(())
}
