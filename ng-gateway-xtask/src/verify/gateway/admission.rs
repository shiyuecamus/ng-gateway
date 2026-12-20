//! Require raw physical evidence before discarding either side of a comparison.
use super::{
    attempts::{Admission, PAIRS},
    number,
    reference::Shape,
    resume::COLLECTOR_FAILURE,
    total,
};
use crate::verify::{
    abi::digest,
    evidence::{decode, read_json, records, valid_hash, Fingerprint},
    terminal::{self, TerminalState},
    Comparison,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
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

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Counters {
    Normal,
    CollectorFailure,
    Silence,
}

pub(super) fn collect(dir: &Path, channels: &BTreeSet<u64>, mode: Counters) -> AnyhowResult<Value> {
    ensure!(
        !channels.contains(&0) && !channels.is_empty(),
        "Invalid collector channel"
    );
    let first = dir.join("start.prom");
    let last = dir.join("end.prom");
    let start = cycles(&first, channels)?;
    let end = cycles(&last, channels)?;
    let sha = json!({"start":digest(&first)?,"end":digest(&last)?});
    if mode == Counters::Silence {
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
        let state: Value = read_json(&work.join("terminal.json"))?;
        let reason = SILENCE;
        let log = work.join("actor.stderr");
        ensure!(
            TerminalState::read_command(&state)? == TerminalState::Failed
                && state["exit_code"] == 1
                && state["stderr"]["sha256"] == digest(&log)?
                && terminal::log(&log)?.lines().any(|s| s == reason),
            "Missing original held-input failure"
        );
        let mut hashes = BTreeMap::new();
        for path in [
            work.join("terminal.json"),
            log,
            work.join("relay-terminal.json"),
            work.join("relay-ready.json"),
            work.join("schedule.json"),
            dir.join("channel-1-applied.json"),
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
            json!({"state":"FAILED","exit_code":1,"detail":reason,"real_modbus_reads":reads,"successful_collector_cycles_at_start":successes,"successful_collector_cycles_at_end":successes,"raw_sha256":hashes}),
        );
    }
    let failure = mode == Counters::CollectorFailure;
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

pub(super) const SILENCE: &str =
    "Error: Timed out waiting for an actual held-register response from the original peer";

#[derive(Deserialize)]
struct Rejection<'a> {
    state: TerminalState,
    exit_code: i32,
    detail: &'a str,
    #[serde(borrow)]
    raw_sha256: BTreeMap<&'a str, Fingerprint<'a>>,
}

#[derive(Deserialize)]
struct Silence {
    #[serde(rename = "real_modbus_reads")]
    _physical_reads: NonZeroU64,
    successful_collector_cycles_at_start: NonZeroU64,
    successful_collector_cycles_at_end: NonZeroU64,
}

#[derive(Deserialize)]
struct CollectorFailure<'a> {
    #[serde(borrow)]
    collectors: CountersAtFailure<'a>,
    #[serde(borrow)]
    real_modbus_reads: Vec<Read<'a>>,
}

#[derive(Deserialize)]
struct CountersAtFailure<'a> {
    #[serde(rename = "success")]
    _successful: NonZeroU64,
    failed: u64,
    timeout: u64,
    #[serde(borrow)]
    scrapes_sha256: Scrapes<'a>,
}

#[derive(Deserialize)]
struct Scrapes<'a> {
    #[serde(borrow)]
    start: Fingerprint<'a>,
    #[serde(borrow)]
    end: Fingerprint<'a>,
}

#[derive(Deserialize)]
struct Read<'a> {
    #[serde(rename = "reads")]
    _physical: NonZeroU64,
    #[serde(rename = "trace_sha256", borrow)]
    _trace: Fingerprint<'a>,
}

impl Admission {
    pub(super) fn required(self) -> &'static [&'static str] {
        match self {
            Self::Silence => &[
                "terminal.json",
                "actor.stderr",
                "schedule.json",
                "relay-terminal.json",
                "relay-ready.json",
                "start.prom",
                "end.prom",
                "channel-1-applied.json",
                "channel-1-peer.jsonl",
            ],
            Self::Collector => &[
                "relay-terminal.json",
                "relay-ready.json",
                "terminal.json",
                "schedule.json",
                "ingress.tsv",
            ],
        }
    }

    pub(super) fn admitted(self, baseline: &Value) -> bool {
        let Ok(failure) = Rejection::deserialize(baseline) else {
            return false;
        };
        let required = self.required();
        if failure.state != TerminalState::Failed
            || failure.raw_sha256.len() != required.len()
            || !required
                .iter()
                .all(|name| failure.raw_sha256.contains_key(name))
        {
            return false;
        }
        match self {
            Self::Silence => {
                failure.exit_code == 1
                    && failure.detail == SILENCE
                    && Silence::deserialize(baseline).is_ok_and(|sample| {
                        sample.successful_collector_cycles_at_start
                            == sample.successful_collector_cycles_at_end
                    })
            }
            Self::Collector => {
                failure.exit_code == 0
                    && failure.detail == COLLECTOR_FAILURE
                    && CollectorFailure::deserialize(baseline).is_ok_and(|sample| {
                        let counts = sample.collectors;
                        !sample.real_modbus_reads.is_empty()
                            && (counts.failed > 0 || counts.timeout > 0)
                            && counts.scrapes_sha256.start != counts.scrapes_sha256.end
                    })
            }
        }
    }
}

pub(super) fn discarded(rows: &[Value], suite: Comparison) -> AnyhowResult<()> {
    let mut seen = BTreeSet::new();
    let mut traces = BTreeSet::new();
    for row in rows {
        let allowed = Admission::for_shape(suite, Shape::deserialize(row)?);
        let mut replaced = [0u64; PAIRS];
        for code in [Admission::Silence, Admission::Collector] {
            let field = code.field();
            let Some(discarded) = row.get(field) else {
                continue;
            };
            let attempts = discarded.as_array().context("Missing discarded trials")?;
            ensure!(
                !attempts.is_empty() && allowed == Some(code),
                "Misapplied replacement for {}/{}: {field}",
                suite.name(),
                row["points"]
            );
            let mut previous = 0;
            let mut last = 0;
            for item in attempts {
                let pair = item["pair"]
                    .as_u64()
                    .filter(|n| (1..=PAIRS as u64).contains(n))
                    .context("Invalid replacement pair")?;
                let attempt = item["attempt"]
                    .as_u64()
                    .context("Missing replacement number")?;
                let failed = &item["baseline"];
                let candidate = &item["candidate"];
                ensure!(
                    code.admitted(failed)
                        && pair >= previous
                        && attempt == if pair == previous { last + 1 } else { 1 }
                        && item["order"] == row["pairs"][pair as usize - 1]["order"]
                        && TerminalState::deserialize(&candidate["state"])?
                            == TerminalState::Passed
                        && i32::deserialize(&candidate["exit_code"])? == 0
                        && seen.insert(
                            failed["raw_sha256"]["terminal.json"]
                                .as_str()
                                .context("No terminal")?
                        )
                        && seen.len() <= PAIRS,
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
                replaced[pair as usize - 1] = attempt;
                previous = pair;
                last = attempt;
            }
        }
        if let Some(pairs) = row.get("pairs") {
            for (i, pair) in pairs
                .as_array()
                .context("Missing scored attempts")?
                .iter()
                .enumerate()
            {
                ensure!(
                    replaced.get(i).is_some_and(|n| pair["attempt"] == *n + 1),
                    "Dirty replay omitted a registered replacement"
                );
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
