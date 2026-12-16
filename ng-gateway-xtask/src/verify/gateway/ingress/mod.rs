//! Count only actual committed batches inside the measurement interval.
use super::{distribution, number, records, total, Window};
use crate::verify::{abi::digest, evidence::valid_hash};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};

/// File identity, not the observed rate, distinguishes physical samples.
#[derive(Default)]
pub(super) struct TraceSet {
    digests: BTreeSet<String>,
}

pub(super) struct Trace {
    pub(super) data: Value,
    pub(super) sha256: String,
}

impl TraceSet {
    pub(super) fn original(
        &mut self,
        dir: &Path,
        name: Option<&str>,
        window: Window,
    ) -> AnyhowResult<Trace> {
        let name = name
            .filter(|s| s.ends_with(".tsv") && !s.contains(['/', '\\', '\0']) && s.len() > 4)
            .context("Missing raw ingress observation")?;
        let path = dir.join(name);
        ensure!(
            path.canonicalize()
                .as_deref()
                .is_ok_and(|file| file == path)
                && path.is_file(),
            "Missing raw ingress observation"
        );
        let sha256 = digest(&path)?;
        ensure!(
            self.digests.insert(sha256.clone()),
            "Reused raw ingress observation"
        );
        let data = measure(&path, window)?;
        ensure!(
            data["failed"] == 0
                && data["p99_ns"].as_u64().is_some_and(|v| v > 0)
                && digest(&path)? == sha256,
            "Zero-rule ingress observation contains failures or no measurable p99"
        );
        Ok(Trace { data, sha256 })
    }
}

impl Trace {
    pub(super) fn match_summary(&self, reported: &Value) -> AnyhowResult<()> {
        ensure!(
            reported["accepted"] == self.data["accepted"]
                && reported["duration_ns"] == self.data["duration_ns"]
                && reported["ingress_p99_ns"] == self.data["p99_ns"],
            "Ingress summary differs from raw data"
        );
        Ok(())
    }
}

pub(super) fn sources(receipt: &Value, candidate: &str, baseline: &str) -> AnyhowResult<()> {
    ensure!(
        receipt["profile"] == "release"
            && receipt["candidate_source_sha256"] == candidate
            && receipt["baseline_source_sha256"] == baseline
            && candidate != baseline
            && valid_hash(&receipt["candidate_source_sha256"])
            && valid_hash(&receipt["baseline_source_sha256"]),
        "Performance comparison lacks the frozen baseline and current Release source identities"
    );
    Ok(())
}

const MAX_BATCHES: usize = 131_072;
const COLUMNS: [&str; 9] = [
    "publication_offset_ns",
    "ingress_latency_ns",
    "accepted",
    "failed",
    "allocation_requests",
    "allocated_bytes",
    "coverage_checks",
    "coverage_dispositions",
    "point_key_copy_bytes",
];

/// One successful host allocation or reallocation accounts for at least one byte.
/// A measured interval may also contain no requests.
pub(super) fn allocations(requests: u64, bytes: u64) -> AnyhowResult<()> {
    ensure!(
        (requests == 0) == (bytes == 0) && bytes >= requests,
        "Invalid actual allocator counters"
    );
    Ok(())
}

pub(super) fn measure(path: &Path, window: Window) -> AnyhowResult<Value> {
    let range = window.bounds(0)?;
    let mut counters = [0u64; 7];
    let mut failed_only = Vec::new();
    let mut latencies = Vec::new();
    let (mut identified, mut width) = (false, 0);
    records(path, |line, row| {
        if line == 1 {
            identified = row.starts_with("batch_id\t");
            let columns = row.strip_prefix("batch_id\t").unwrap_or(row);
            width = columns.split('\t').count();
            ensure!(
                matches!(width, 4 | 6 | 9)
                    && (!identified || width == 9)
                    && columns.split('\t').eq(COLUMNS[..width].iter().copied()),
                "Unexpected ingress observation columns"
            );
            return Ok(());
        }
        let batch = line - 1;
        ensure!(batch <= MAX_BATCHES, "Invalid ingress observation capacity");
        let mut fields = row.split('\t');
        if identified {
            ensure!(
                fields.next().is_some_and(|id| {
                    matches!(id.as_bytes().first(), Some(b'1'..=b'9'))
                        && id.parse::<usize>() == Ok(batch)
                }),
                "Ingress batch identity differs at row {batch}"
            );
        }
        let mut values = [0; 9];
        for value in &mut values[..width] {
            *value = number(fields.next().context("Invalid ingress observation")?)
                .context("Invalid ingress observation")?;
        }
        ensure!(fields.next().is_none(), "Invalid ingress observation");
        let [offset, latency, accepted, failed, requests, bytes, checks, dispositions, _] = values;
        ensure!(
            range.contains(&offset) && (accepted > 0 || failed > 0),
            "Ingress observation has invalid publication time or count"
        );
        if width >= 6 {
            allocations(requests, bytes)?;
        }
        if width == 9 {
            ensure!(
                checks == dispositions && Some(checks) == accepted.checked_add(failed),
                "Actual coverage visits disagree"
            );
        }
        for (sum, value) in counters.iter_mut().zip(&values[2..width]) {
            total(sum, *value)?;
        }
        if accepted > 0 {
            latencies.push(latency);
        } else if identified {
            failed_only.push(batch);
        }
        Ok(())
    })
    .context("Invalid ingress observation")?;
    ensure!(
        !latencies.is_empty(),
        "Ingress observation has no accepted batches"
    );
    let published = latencies.len();
    let mut result = distribution(latencies)?;
    result["duration_ns"] = json!(range.end - range.start);
    for (key, value) in COLUMNS[2..width].iter().zip(counters) {
        result[*key] = json!(value);
    }
    if identified {
        // The physical sequence has already been checked without gaps. Keep only
        // the missing commits during sampling, then allocate the exact output
        // after releasing the percentile buffer.
        let batches = published + failed_only.len();
        let mut omitted = failed_only.into_iter().peekable();
        let mut committed = Vec::with_capacity(published);
        for id in 1..=batches {
            if omitted.next_if_eq(&id).is_none() {
                committed.push(Value::from(id));
            }
        }
        result["committed_batch_ids"] = Value::Array(committed);
    }
    Ok(result)
}

#[cfg(test)]
#[path = "../../../../tests/unit/ingress_ledger.rs"]
mod tests;
