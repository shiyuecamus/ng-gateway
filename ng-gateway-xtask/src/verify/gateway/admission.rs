//! Require raw physical evidence before discarding either side of a comparison.
use super::{number, total};
use crate::verify::{
    abi::digest,
    evidence::{decode, read_json, records, valid_hash},
    terminal,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const COUNT: &str = "ng_gateway_southward_collect_cycle_seconds_count{";
const STATES: [&str; 3] = ["success", "failed", "timeout"];

fn cycles(file: &Path, channels: &BTreeSet<u64>) -> AnyhowResult<BTreeMap<(u64, usize), u64>> {
    let mut found = BTreeMap::new();
    records(file, |_, text| {
        let Some(body) = text.strip_prefix(COUNT) else {
            return Ok(());
        };
        let (labels, value) = body
            .rsplit_once('}')
            .context("Malformed collector series")?;
        let (mut channel, mut state) = (None, None);
        for label in labels.split(',') {
            if let Some(raw) = label
                .strip_prefix("channel_id=\"")
                .and_then(|s| s.strip_suffix('"'))
            {
                ensure!(
                    channel.replace(number(raw)?).is_none(),
                    "Duplicate channel label"
                );
            }
            if let Some(kind) = label
                .strip_prefix("result=\"")
                .and_then(|s| s.strip_suffix('"'))
            {
                ensure!(state.is_none(), "Duplicate result label");
                state = STATES.iter().position(|&key| key == kind);
            }
        }
        if let (Some(id), Some(i)) = (channel, state) {
            if channels.contains(&id) {
                ensure!(
                    found.insert((id, i), number(value.trim_start())?).is_none(),
                    "Duplicate collection cycle series"
                );
            }
        }
        Ok(())
    })?;
    ensure!(
        !channels.is_empty() && found.len() == channels.len() * 3,
        "Missing collection cycle series in {}",
        file.display()
    );
    Ok(found)
}

pub(in crate::verify) fn observe(facts: &Value) -> AnyhowResult<Value> {
    let dir = Path::new(
        facts["directory"]
            .as_str()
            .context("Missing collector samples")?,
    );
    let channels = serde_json::from_value(facts["channels"].clone())?;
    let first = dir.join("start.prom");
    let last = dir.join("end.prom");
    let start = cycles(&first, &channels)?;
    let end = cycles(&last, &channels)?;
    let sha = json!({"start":digest(&first)?,"end":digest(&last)?});
    if facts["mode"] == "silence" {
        ensure!(
            start == end && channels.len() == 1,
            "Baseline made progress in the measuring window"
        );
        let channel = channels.first().context("No channel")?;
        let successes = start[&(*channel, 0)];
        ensure!(successes > 0, "Baseline never started");
        let trace = dir.join("channel-1-peer.jsonl");
        let mut reads = 0;
        records(&trace, |_, raw| {
            let row: Value = decode(raw.as_bytes())?;
            ensure!(
                row.get("held").is_none_or(|v| v == false)
                    && row.get("writes").is_none_or(|v| v == 0),
                "Baseline peer performed a physical hold or write"
            );
            reads += usize::from(row["function"] == 3);
            Ok(())
        })?;
        ensure!(reads > 0, "No physical baseline reads");
        let work = dir.parent().context("No worker directory")?;
        let state: Value = read_json(&work.join("baseline-terminal.json"))?;
        let reason = SILENCE;
        let log = work.join("baseline.stderr");
        ensure!(
            terminal::outcome(&state)? == "FAILED"
                && state["state"] == "FAILED"
                && state["exit_code"] == 1
                && state["stderr"]["sha256"] == digest(&log)?
                && terminal::log(&log)?.lines().any(|s| s == reason),
            "Missing original held-input failure"
        );
        let mut hashes = BTreeMap::new();
        for path in [
            work.join("baseline-terminal.json"),
            log,
            work.join("relay-terminal.json"),
            first,
            last,
            trace,
        ] {
            hashes.insert(
                path.file_name()
                    .context("Missing file name")?
                    .to_string_lossy()
                    .into_owned(),
                digest(&path)?,
            );
        }
        return Ok(
            json!({"state":"FAILED","exit_code":1,"detail":reason,"successful_collector_cycles_at_start":successes,"successful_collector_cycles_at_end":successes,"raw_sha256":hashes}),
        );
    }
    let failure = facts["mode"] == "collector_failure";
    ensure!(
        failure || facts["mode"] == "normal",
        "Invalid collector contract"
    );
    let mut deltas = [0; 3];
    for (key, value) in start {
        let change = end[&key]
            .checked_sub(value)
            .context("The measured collectors failed, timed out, stalled, or reset")?;
        ensure!(
            if key.1 == 0 {
                change > 0
            } else {
                failure || change == 0
            },
            "The measured collectors failed, timed out, stalled, or reset"
        );
        total(&mut deltas[key.1], change)?;
    }
    ensure!(
        !failure || deltas[1] > 0 || deltas[2] > 0,
        "The original input did not contain a measured collector failure or timeout"
    );
    Ok(json!({"success":deltas[0],"failed":deltas[1],"timeout":deltas[2],"scrapes_sha256":sha}))
}

const SILENCE: &str =
    "Error: Timed out waiting for an actual held-register response from the original peer";

fn admitted(kind: &str, baseline: &Value) -> bool {
    let raw = &baseline["raw_sha256"];
    let required: &[&str] = if kind == "input_loss" {
        &[
            "baseline-terminal.json",
            "baseline.stderr",
            "relay-terminal.json",
            "start.prom",
            "end.prom",
            "channel-1-peer.jsonl",
        ]
    } else {
        &[
            "relay-terminal.json",
            "relay-ready.json",
            "baseline-terminal.json",
            "baseline.json",
            "ingress.tsv",
        ]
    };
    if baseline["state"] != "FAILED"
        || !raw
            .as_object()
            .is_some_and(|rows| rows.len() == required.len())
        || !required.iter().all(|&key| valid_hash(&raw[key]))
    {
        return false;
    }
    if kind == "input_loss" {
        return baseline["exit_code"] == 1
            && baseline["detail"] == SILENCE
            && baseline["successful_collector_cycles_at_start"]
                .as_u64()
                .is_some_and(|count| {
                    count > 0 && baseline["successful_collector_cycles_at_end"] == count
                });
    }
    let collectors = &baseline["collectors"];
    let scrapes = &collectors["scrapes_sha256"];
    baseline["exit_code"] == 0
        && collectors["success"].as_u64().is_some_and(|n| n > 0)
        && collectors["failed"].is_u64()
        && collectors["timeout"].is_u64()
        && (collectors["failed"] != 0 || collectors["timeout"] != 0)
        && valid_hash(&scrapes["start"])
        && valid_hash(&scrapes["end"])
        && baseline["real_modbus_reads"]
            .as_array()
            .is_some_and(|reads| {
                !reads.is_empty()
                    && reads.iter().all(|row| {
                        row["reads"].as_u64().is_some_and(|n| n > 0)
                            && valid_hash(&row["trace_sha256"])
                    })
            })
}

fn cause(shape: &Value, suite: &str) -> Option<&'static str> {
    let eligible = shape["scope"] == "fixed_dirty" && shape["changed"] == 100;
    if eligible && shape["points"] == 10_000 {
        Some("input_loss")
    } else if eligible && shape["points"] == 1000 && suite != "lifecycle" {
        Some("collector_failure")
    } else {
        None
    }
}

pub(super) fn discarded(rows: &[Value], suite: &str) -> AnyhowResult<()> {
    let mut seen = BTreeSet::new();
    let mut traces = BTreeSet::new();
    for row in rows {
        for (field, code) in [
            ("discarded_baseline_input_loss", "input_loss"),
            ("discarded_original_collector_failure", "collector_failure"),
        ] {
            let Some(discarded) = row.get(field) else {
                continue;
            };
            let attempts = discarded.as_array().context("Missing discarded trials")?;
            ensure!(
                !attempts.is_empty() && cause(row, suite) == Some(code),
                "Misapplied replacement for {suite}/{}: {field}",
                row["points"]
            );
            let mut previous = 0;
            let mut last = 0;
            for item in attempts {
                let pair = item["pair"]
                    .as_u64()
                    .filter(|n| (1..=5).contains(n))
                    .context("Invalid replacement pair")?;
                let attempt = item["attempt"]
                    .as_u64()
                    .context("Missing replacement number")?;
                let failed = &item["baseline"];
                let candidate = &item["candidate"];
                ensure!(
                    admitted(code, failed)
                        && pair >= previous
                        && attempt == if pair == previous { last + 1 } else { 1 }
                        && item["order"] == row["pairs"][pair as usize - 1]["order"]
                        && candidate["state"] == "PASSED"
                        && seen.insert(
                            failed["raw_sha256"]["baseline-terminal.json"]
                                .as_str()
                                .context("No terminal")?
                        )
                        && seen.len() <= 5,
                    "Invalid or repeated discarded baseline: {} pair {pair} attempt {attempt}",
                    row["points"]
                );
                for key in ["dirty_sha256", "broker_sha256", "ingress_sha256"] {
                    ensure!(
                        valid_hash(&candidate[key])
                            && traces.insert(
                                candidate[key].as_str().context("Missing discarded trace")?
                            ),
                        "Repeated discarded candidate: {pair}/{attempt}/{key}"
                    );
                }
                previous = pair;
                last = attempt;
            }
        }
    }
    for row in rows {
        let scales = row
            .get("pairs")
            .or_else(|| row.get("candidate_rounds"))
            .and_then(Value::as_array)
            .context("Missing fixed change attempts")?;
        for pair in scales {
            for (role, sample) in pair["results"]
                .as_object()
                .context("Missing change-only measurements")?
            {
                for key in ["dirty_sha256", "broker_sha256", "ingress_sha256"] {
                    ensure!(
                        valid_hash(&sample[key])
                            && traces.insert(sample[key].as_str().context("Missing change trace")?),
                        "{} points, {} changes, {role}: reused or missing {key}",
                        row["points"],
                        row["changed"]
                    );
                }
            }
        }
    }
    Ok(())
}

pub(in crate::verify) fn retry(facts: &Value) -> AnyhowResult<Value> {
    let shape = &facts["shape"];
    let suite = facts["suite"].as_str().context("Missing retry contract")?;
    ensure!(
        matches!(suite, "collection" | "lifecycle" | "foundation"),
        "Invalid retry comparison"
    );
    let allowed = cause(shape, suite);
    let Some(results) = facts.get("results") else {
        return Ok(json!(allowed));
    };
    let baseline = &results["baseline"];
    let verified = allowed.is_some_and(|kind| admitted(kind, baseline))
        && results["candidate"]["state"] == "PASSED";
    let replay = facts["replay"].as_bool().context("Missing mode")?;
    let prior = facts["recorded"]
        .as_bool()
        .context("Missing recorded rejection")?;
    let used = facts["used"].as_u64().context("No retry counter")?;
    let limit = facts["limit"].as_u64().context("Missing retry cap")?;
    ensure!(
        limit == 5 && used <= limit && (!prior || replay && verified),
        "Recorded baseline input loss no longer matches the executed pair"
    );
    Ok(json!(prior || (!replay && verified && used < limit)))
}
