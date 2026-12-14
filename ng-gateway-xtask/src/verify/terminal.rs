//! A worker's exit code cannot overrule interruption, leaked children or cleanup failures.
use super::{abi::digest, evidence::read_json};
use anyhow::{ensure, Context, Result as AnyhowResult};
use chrono::{DateTime, TimeDelta};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::Path,
};

pub(super) fn outcome(facts: &Value) -> AnyhowResult<Value> {
    let exit = &facts["exit_code"];
    ensure!(exit.is_null() || exit.is_i64(), "Invalid exit code");
    let leaked = facts["unretired_group_members_after_leader_exit"]
        .as_array()
        .context("Missing process group readback")?;
    let state = if !facts["external_signal"].is_null() {
        "INTERRUPTED"
    } else if !facts["environment_stop"].is_null() {
        "ENVIRONMENT_STOP"
    } else if !facts["runner_error"].is_null()
        || !leaked.is_empty()
        || !facts["cleanup_error"].is_null()
    {
        "RUNNER_ERROR"
    } else if exit == 0 {
        "PASSED"
    } else {
        "FAILED"
    };
    Ok(json!(state))
}

pub(super) fn log(path: &Path) -> AnyhowResult<String> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= 64 * 1024 * 1024,
        "Oversized or redirected case log"
    );
    let text = fs::read_to_string(path)?;
    ensure!(
        text.len() as u64 == meta.len(),
        "Case log changed during read"
    );
    Ok(text)
}

pub(super) fn measurement_end(facts: &Value) -> AnyhowResult<Value> {
    let terminal = &facts["terminal"];
    let elapsed = terminal["elapsed_seconds"]
        .as_f64()
        .filter(|s| s.is_finite() && *s > 0.0)
        .context("Invalid performance run duration")?;
    let previous = &facts["previous"];
    if let Some(interval) = terminal.get("monotonic_ns") {
        ensure!(
            interval
                .as_object()
                .is_some_and(|o| o.len() == 2 && o.contains_key("start") && o.contains_key("end")),
            "Invalid monotonic performance run interval"
        );
        let start = interval["start"]
            .as_u64()
            .context("Invalid monotonic performance run bounds or duration")?;
        let end = interval["end"]
            .as_u64()
            .context("Invalid monotonic performance run bounds or duration")?;
        ensure!(
            end > start && (end - start) as f64 / 1_000_000_000.0 == elapsed,
            "Invalid monotonic performance run bounds or duration"
        );
        ensure!(
            previous.is_null() || previous.as_u64().is_some_and(|n| n <= start),
            "Performance runs overlap or use different recorded clocks"
        );
        return Ok(json!(end));
    }
    let start = DateTime::parse_from_rfc3339(
        terminal["at_utc"]
            .as_str()
            .context("Missing original start time")?,
    )?;
    if !previous.is_null() {
        let before = DateTime::parse_from_rfc3339(
            previous
                .as_str()
                .context("Performance runs overlap or use different recorded clocks")?,
        )?;
        ensure!(before <= start, "Performance runs overlap");
    }
    let micros = (elapsed * 1_000_000.0).round_ties_even();
    ensure!(
        (1.0..i64::MAX as f64).contains(&micros),
        "Invalid performance run duration"
    );
    Ok(json!(start
        .checked_add_signed(TimeDelta::microseconds(micros as i64))
        .context("Invalid endpoint")?
        .to_rfc3339()))
}

pub(super) fn totals(directory: &Path) -> AnyhowResult<Value> {
    let terminal: Value = read_json(&directory.join("workspace-tests.json"))?;
    let offset = terminal["test_stdout_start_bytes"]
        .as_u64()
        .context("Missing test output position")?;
    read_tests(&directory.join("cargo-test.stdout"), offset)
}

pub(super) fn read_tests(path: &Path, offset: u64) -> AnyhowResult<Value> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    ensure!(
        size > offset && size - offset <= 64 * 1024 * 1024,
        "Missing or oversized Release test output"
    );
    file.seek(SeekFrom::Start(offset))?;
    let mut stream = BufReader::new(file);
    let mut cases = BTreeSet::new();
    let mut counts = [0u64; 4];
    let mut line = Vec::new();
    let mut position = offset;
    loop {
        line.clear();
        let length = (&mut stream)
            .take(1024 * 1024 + 1)
            .read_until(b'\n', &mut line)?;
        if length == 0 {
            break;
        }
        position += length as u64;
        ensure!(
            position <= size && length <= 1024 * 1024,
            "Release test output changed or exceeded bounds"
        );
        let text = String::from_utf8_lossy(&line);
        let line = text.trim_end();
        if let Some(name) = line
            .strip_prefix("test ")
            .and_then(|v| v.strip_suffix(" ... FAILED"))
        {
            cases.insert(name.to_owned());
        }
        let Some(body) = line.strip_prefix("test result: ") else {
            continue;
        };
        let (status, summary) = body.split_once(". ").context("Invalid libtest result")?;
        ensure!(
            matches!(status, "ok" | "FAILED"),
            "Unexpected test exit {status}"
        );
        let mut fields = summary.split("; ");
        let mut batch = [0; 3];
        for (value, field) in batch.iter_mut().zip([" passed", " failed", " ignored"]) {
            *value = fields
                .next()
                .and_then(|s| s.strip_suffix(field))
                .context("Missing test count")?
                .parse::<u64>()?;
        }
        ensure!(
            (status == "ok") == (batch[1] == 0),
            "Libtest status and failures disagree"
        );
        counts[0] += 1;
        for (sum, n) in counts[1..].iter_mut().zip(batch) {
            *sum = sum.checked_add(n).context("Libtest count overflow")?;
        }
    }
    ensure!(position == size, "Truncated test evidence");
    let mut result =
        json!({"suites":counts[0],"passed":counts[1],"failed":counts[2],"ignored":counts[3]});
    if !cases.is_empty() {
        result["failed_cases"] = json!(cases);
    }
    Ok(result)
}

pub(super) fn ui(facts: &Value) -> AnyhowResult<Value> {
    let terminal = &facts["terminal"];
    ensure!(
        terminal["state"] == outcome(terminal)?,
        "UI terminal inconsistent with process facts"
    );
    let mut observed = json!({"state":terminal["state"],"exit_code":terminal["exit_code"],"stdout_sha256":terminal["log"]["sha256"],"stderr_sha256":terminal["stderr"]["sha256"]});
    if terminal["state"] != "PASSED" {
        return Ok(observed);
    }
    let path = |key: &str| -> AnyhowResult<&Path> {
        let file = Path::new(
            terminal[key]["path"]
                .as_str()
                .context("Missing quality log")?,
        );
        ensure!(
            terminal[key]["sha256"] == digest(file)?,
            "UI diagnostic log changed"
        );
        Ok(file)
    };
    let out = path("log")?;
    let err = path("stderr")?;
    match facts["name"].as_str() {
        Some("ui_artifact") => {
            let body = log(out)?;
            let words = body.split_whitespace().collect::<Vec<_>>();
            let ["UI", tree, "verified:", files, "files,", bytes, "content", "bytes"] =
                words.as_slice()
            else {
                anyhow::bail!("Invalid UI artifact report")
            };
            let size = bytes.parse::<u64>()?;
            let files = files.parse::<u64>()?;
            ensure!(
                size > 0 && files > 0 && facts["tree"] == *tree,
                "Release UI tree changed"
            );
            observed["tree"] = json!(tree);
            observed["files"] = json!(files);
            observed["content_bytes"] = json!(size);
        }
        Some("ui_unit") => {
            let unit: Value = read_json(out)?;
            ensure!(
                unit["success"] == true
                    && unit["numPassedTestSuites"].as_u64().is_some_and(|n| n > 0)
                    && unit["numPassedTests"].as_u64().is_some_and(|n| n > 0)
                    && unit["numFailedTestSuites"] == 0
                    && unit["numFailedTests"] == 0
                    && unit["numTotalTests"] == unit["numPassedTests"],
                "Incomplete UI unit tests"
            );
            observed["suites"] = unit["numPassedTestSuites"].clone();
            observed["tests"] = unit["numPassedTests"].clone();
        }
        Some(name @ ("ui_declarations" | "ui_typecheck" | "ui_e2e_typecheck" | "ui_lint")) => {
            for file in [out, err] {
                for line in log(file)?.lines() {
                    ensure!(
                        !line.contains("error TS")
                            && !line.starts_with("Error:")
                            && !line.contains("error vue-tsc"),
                        "Unresolved {name} diagnostic: {line}"
                    );
                }
            }
            if name == "ui_declarations" {
                let file = out
                    .parent()
                    .context("Missing declaration output")?
                    .join("out/use-tabs-view-scroll.d.ts");
                ensure!(
                    log(&file)?.contains("export declare function useTabsViewScroll"),
                    "Missing emitted scroll viewport declaration"
                );
                observed["artifact_sha256"] = json!(digest(&file)?);
            }
        }
        Some("fmt") => {}
        _ => anyhow::bail!("Unregistered quality check"),
    }
    Ok(observed)
}

#[cfg(test)]
mod tests {
    use super::outcome;
    use anyhow::Result as AnyhowResult;
    use serde_json::json;
    #[test]
    fn zero_exit_does_not_erase_abnormal_termination() -> AnyhowResult<()> {
        let mut row = json!({"exit_code":0,"unretired_group_members_after_leader_exit":[]});
        assert_eq!(outcome(&row)?, "PASSED");
        row["cleanup_error"] = json!("unretired");
        assert_eq!(outcome(&row)?, "RUNNER_ERROR");
        row["environment_stop"] = json!("TIMEOUT");
        assert_eq!(outcome(&row)?, "ENVIRONMENT_STOP");
        row["external_signal"] = json!(15);
        assert_eq!(outcome(&row)?, "INTERRUPTED");
        assert!(outcome(&json!({"exit_code":0})).is_err());
        Ok(())
    }
}
