//! Count only actual committed batches inside the measurement interval.
use super::{distribution, number, records, total, Window};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::path::Path;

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

pub(super) fn measure(path: &Path, window: Window) -> AnyhowResult<Value> {
    let range = window.bounds(0)?;
    let mut counters = [0u64; 7];
    let mut committed_ids = Vec::new();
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
                fields.next() == Some(batch.to_string().as_str()),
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
            ensure!(
                (requests == 0) == (bytes == 0) && bytes >= requests,
                "Invalid actual allocator counters"
            );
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
            if identified {
                committed_ids.push(batch);
            }
        }
        Ok(())
    })
    .context("Invalid ingress observation")?;
    ensure!(
        !latencies.is_empty(),
        "Ingress observation has no accepted batches"
    );
    let mut result = distribution(latencies)?;
    result["duration_ns"] = json!(range.end - range.start);
    for (key, value) in COLUMNS[2..width].iter().zip(counters) {
        result[*key] = json!(value);
    }
    if identified {
        result["committed_batch_ids"] = json!(committed_ids);
    }
    Ok(result)
}
