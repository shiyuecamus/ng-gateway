//! The timer's platform and its unit both belong to the measured child.
use super::{measure_usage, profile_rows, Profiler, Timer};
use anyhow::Result as AnyhowResult;
use serde_json::json;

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
