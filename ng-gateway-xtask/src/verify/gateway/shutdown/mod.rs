//! Authenticate the sole zero-rule failure that permits a complete replacement cohort.
use super::{
    admission::{self, Counters},
    attempts::PAIRS,
    observation::{Clock, State},
    samples, trials, Role,
};
use crate::verify::{
    abi::digest,
    evidence::{decode, read_json, records, valid_hash, Fingerprint},
    peers::modbus::VERSION,
    system::Revision,
    terminal::{self, TerminalState},
    Comparison,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const FAILURE: &str = r#"Error: Owned Gateway failed to join: {"code":null,"signal":"SIGKILL"}"#;
const FILES: [&str; 6] = [
    "terminal.json",
    "actor.stderr",
    "schedule.json",
    "process-retirement.json",
    "channel-1-applied.json",
    "channel-1-peer.jsonl",
];

/// The input must have made actual progress before the specific teardown failure.
pub(super) fn authenticate(root: &Path, dir: &Path, plan: &Value) -> AnyhowResult<Value> {
    ensure!(
        Role::deserialize(&plan["role"])? == Role::Baseline
            && plan["points"] == 10000
            && plan["channels"]
                .as_array()
                .is_some_and(|items| items.len() == 1)
            && [
                "dirty",
                "native_abi",
                "monitor",
                "snapshot",
                "preparation",
                "mapping",
                "fanout",
                "gateway_contract"
            ]
            .iter()
            .all(|&key| plan.get(key).is_none()),
        "The reference shutdown decision belongs to the registered zero-rule scale"
    );
    let (state, data) = trials::read_terminal(root, dir, plan)
        .context("The failed original role did not run the pinned physical input")?;
    ensure!(
        state == TerminalState::Failed && data["exit_code"] == 1,
        "The failed original role did not run the pinned physical input"
    );
    let output = dir.join("output");
    let errors = terminal::log(&dir.join("actor.stderr"))?;
    ensure!(
        errors.lines().filter(|line| *line == FAILURE).count() == 1,
        "The original role lacks the shutdown failure diagnostic"
    );
    let process: Value = read_json(&output.join("process-retirement.json"))?;
    ensure!(
        process
            == json!({"gateway":{"code":null,"signal":"SIGKILL"},"peers":[{
        "peer":"channel-1-peer","code":null,"signal":"SIGTERM","drain":null}]}),
        "The original role was not retired by the controlled teardown"
    );
    let applied: Value = read_json(&output.join("channel-1-applied.json"))?;
    let installed = applied["actual_devices"]
        .as_array()
        .context("Missing installed devices")?;
    let channel = applied["id"]
        .as_u64()
        .filter(|n| *n > 0)
        .context("Missing channel")?;
    Revision::channel(&applied["current"])?;
    ensure!(
        installed.len() == 10
            && installed
                .iter()
                .filter_map(Value::as_u64)
                .filter(|v| *v > 0)
                .collect::<BTreeSet<_>>()
                .len()
                == 10
            && valid_hash(&applied["workbook_sha256"])
            && applied["workbook_sha256"] == plan["channels"][0]["sha256"],
        "The failed original role did not admit the registered topology"
    );
    let collectors = admission::collect(&output, &BTreeSet::from([channel]), Counters::Normal)?;
    let mut reads = 0;
    records(&output.join("channel-1-peer.jsonl"), |index, raw| {
        let row: Value = decode(raw.as_bytes())?;
        if index == 1 {
            ensure!(
                row["mode"] == "tcp" && row["library"] == VERSION,
                "Wrong independent Modbus source"
            );
        } else if row.get("function").is_some() {
            reads += 1;
            samples::range(&row, 10, 1000, reads)?;
        } else {
            ensure!(
                row["reads"] == reads && row["writes"] == 0 && row["active"].is_u64(),
                "Invalid physical counters"
            );
        }
        Ok(())
    })?;
    ensure!(
        reads > 0,
        "No independent field workload preceded the shutdown failure"
    );
    let mut hashes = BTreeMap::new();
    for (i, key) in FILES.into_iter().enumerate() {
        let path = if i < 3 {
            dir.join(key)
        } else {
            output.join(key)
        };
        hashes.insert(key, digest(&path)?);
    }
    Ok(
        json!({"state":"FAILED","exit_code":1,"detail":FAILURE,"real_modbus_reads":reads,
        "collectors":collectors,"execution":trials::interval(dir,&data)?,"observations_sha256":hashes}),
    )
}

fn failure(row: &Value) -> bool {
    let evidence = &row["observations_sha256"];
    let cycles = &row["collectors"];
    matches!(State::deserialize(&row["state"]), Ok(State::Failed))
        && row["exit_code"] == 1
        && row["detail"] == FAILURE
        && cycles["success"].as_u64().is_some_and(|n| n > 0)
        && cycles["failed"] == 0
        && cycles["timeout"] == 0
        && ["start", "end"]
            .iter()
            .all(|&name| valid_hash(&cycles["scrapes_sha256"][name]))
        && row["real_modbus_reads"].as_u64().is_some_and(|n| n > 0)
        && evidence
            .as_object()
            .is_some_and(|items| items.len() == FILES.len())
        && FILES.iter().all(|&key| valid_hash(&evidence[key]))
        && evidence["terminal.json"] == row["execution"]["terminal_sha256"]
}

#[derive(Default)]
struct Windows<'a> {
    end: u64,
    terminals: BTreeSet<Fingerprint<'a>>,
    traces: BTreeSet<Fingerprint<'a>>,
}

impl<'a> Windows<'a> {
    fn observe(&mut self, rows: &'a [Value], failure_at: Option<usize>) -> AnyhowResult<()> {
        for (index, row) in rows.iter().enumerate() {
            let roles = Role::order(index + 1);
            ensure!(
                row["pair"] == index + 1
                    && <[Role; 2]>::deserialize(&row["order"])? == roles
                    && row["measured"]
                        .as_object()
                        .is_some_and(|m| m.len() == roles.len()),
                "Switched a role in the original shutdown remeasurement"
            );
            for role in roles {
                let sample = &row["measured"][role.name()];
                let stamp = Clock::deserialize(&sample["execution"])?;
                ensure!(
                    stamp.start_ns >= self.end
                        && stamp.end_ns > stamp.start_ns
                        && self.terminals.insert(stamp.terminal_sha256),
                    "Overlapping or repeated shutdown attempt"
                );
                self.end = stamp.end_ns;
                if failure_at == Some(index + 1) && role == Role::Baseline {
                    ensure!(failure(sample), "Missing original failed role");
                } else {
                    ensure!(
                        State::deserialize(&sample["state"])? == State::Observed
                            && i32::deserialize(&sample["exit_code"])? == 0
                            && self
                                .traces
                                .insert(Fingerprint::try_from(&sample["ingress_sha256"])?),
                        "Unsuccessful or repeated zero-rule ingress trace"
                    );
                }
            }
        }
        Ok(())
    }

    fn original(suite: Comparison, old: &'a Value) -> AnyhowResult<Self> {
        let pairs = old["pairs"].as_array().context("Missing failed cohort")?;
        ensure!(
            suite != Comparison::Lifecycle
                && old["points"] == 10_000
                && (1..=PAIRS).contains(&pairs.len())
                && old.get("rejected_reference_shutdown").is_none()
                && <[Fingerprint<'_>; 1]>::deserialize(&old["workbook_sha256"]).is_ok(),
            "Unregistered shutdown remeasurement"
        );
        let mut original = Self::default();
        original.observe(pairs, Some(pairs.len()))?;
        Ok(original)
    }
}

pub(super) fn eligible(suite: Comparison, old: &Value) -> bool {
    Windows::original(suite, old).is_ok()
}

/// Re-establish the original roster and the time boundary when the replacement has finished.
pub(super) fn review(suite: Comparison, rejected: &Value, fresh: &Value) -> AnyhowResult<Value> {
    let mut windows = Windows::original(suite, rejected)?;
    let old = rejected["pairs"]
        .as_array()
        .context("Missing failed cohort")?;
    let new = fresh["pairs"]
        .as_array()
        .context("Missing replacement cohort")?;
    let books = &rejected["workbook_sha256"];
    ensure!(
        fresh["points"] == 10000 && new.len() == PAIRS && books == &fresh["workbook_sha256"],
        "The zero-rule receipt substituted or exceeded the original shutdown remeasurement"
    );
    windows.observe(new, None)?;
    let result = json!({"schema_version":3,"failed_pair":old.len(),"points":10000,"workbook_sha256":books,
        "observed_pairs":rejected["observed_pairs"],"pair_medians":rejected["pair_medians"],"pairs":old});
    ensure!(
        fresh
            .get("rejected_reference_shutdown")
            .is_none_or(|item| *item == result),
        "The zero-rule receipt substituted or exceeded the original shutdown remeasurement"
    );
    Ok(result)
}

#[cfg(test)]
#[path = "../../../../tests/unit/zero_shutdown.rs"]
mod tests;
