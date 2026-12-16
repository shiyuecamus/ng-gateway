//! Join native entry, receive, publish and release by the original three-part identity.
use super::{distribution, number, records, total, Role, Window};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path};

#[derive(Default)]
struct Attempt {
    entry: Option<[u64; 3]>,
    receive: Option<[u64; 7]>,
    commit: Option<[u64; 3]>,
    release: Option<[u64; 2]>,
}

fn payload<const N: usize>(instant: u64, fields: &[u64]) -> AnyhowResult<[u64; N]> {
    ensure!(
        fields.len() + 1 == N,
        "Malformed original dynamic collection event"
    );
    let mut result = [0; N];
    result[0] = instant;
    result[1..].copy_from_slice(fields);
    Ok(result)
}

pub(super) fn measure(
    path: &Path,
    role: Role,
    points: u64,
    window: Window,
    ingress: &Value,
    installed: bool,
) -> AnyhowResult<Value> {
    let mut attempts = BTreeMap::<[u64; 3], Attempt>::new();
    let mut commits = Vec::new();
    records(path, |line, entry| {
        let mut columns = entry.split('\t');
        let event = columns.next().context("Missing dynamic event")?;
        let tokens = columns
            .take(11)
            .map(number)
            .collect::<AnyhowResult<Vec<_>>>()?;
        ensure!(
            line <= 32_768 && tokens.len() >= 5,
            "Malformed original dynamic collection event"
        );
        let identity = [tokens[1], tokens[2], tokens[3]];
        ensure!(
            !identity.contains(&0),
            "Absent original dynamic collection identity"
        );
        let attempt = attempts.entry(identity).or_default();
        let time = tokens[0];
        let data = &tokens[4..];
        let repeated = match event {
            "entry" => attempt.entry.replace(payload(time, data)?).is_some(),
            "receive" => attempt.receive.replace(payload(time, data)?).is_some(),
            "commit" => {
                commits.push((time, identity));
                attempt.commit.replace(payload(time, data)?).is_some()
            }
            "release" => attempt.release.replace(payload(time, data)?).is_some(),
            _ => anyhow::bail!("Unknown dynamic collection event {event}"),
        };
        ensure!(
            !repeated,
            "Repeated or absent original dynamic collection identity"
        );
        Ok(())
    })?;
    ensure!(
        attempts
            .values()
            .all(|a| a.entry.is_some() && (a.receive.is_none() || a.release.is_some())),
        "The original dynamic collection withheld a returned owner"
    );
    commits.sort_unstable();
    let bounds = window.bounds(
        commits
            .first()
            .context("No actual dynamic collection reached publication")?
            .0,
    )?;
    let measured: Vec<_> = commits
        .iter()
        .filter(|(t, _)| bounds.contains(t))
        .map(|(_, id)| *id)
        .collect();
    ensure!(
        points > 0
            && !measured.is_empty()
            && commits.last().is_some_and(|(time, _)| *time >= bounds.end)
            && points.checked_mul(measured.len() as u64) == ingress["accepted"].as_u64()
            && ingress["committed_batch_ids"]
                .as_array()
                .is_some_and(|rows| rows.len() == measured.len()),
        "The original ABI observations disagree with the measured host collection window"
    );
    let mut discarded = 0;
    for run in attempts.values() {
        if let Some([end, status]) = run.release {
            if status == 0 {
                continue;
            }
            ensure!(
                !installed
                    && role == Role::Baseline
                    && status == 1
                    && run.commit.is_none()
                    && run
                        .receive
                        .is_some_and(|[start, ..]| start <= end
                            && (end < bounds.start || start >= bounds.end)),
                "The original dynamic collection refused release or lost a measured disposition"
            );
            discarded += 1;
        }
    }
    let (mut entries, mut callbacks) = (Vec::new(), Vec::new());
    let (mut leases, mut copies) = (0, 0);
    for id in &measured {
        let data = &attempts[id];
        let missing = "Missing original ABI or retirement boundary";
        let [entry, duration, status] = data.entry.context(missing)?;
        let [receive, latency, calls, envelopes, count, lease, copied] =
            data.receive.context(missing)?;
        let [commit, accepted, applied] = data.commit.context(missing)?;
        let [released, _] = data.release.context(missing)?;
        ensure!(
            entry <= receive
                && receive <= commit
                && commit <= released
                && duration > 0
                && status == 0
                && envelopes == 1
                && count == points
                && lease > 0
                && accepted == points
                && applied == points,
            "The actual original batch or receiving lease differs for {id:?}"
        );
        if installed || role == Role::Candidate {
            ensure!(
                calls == 1 && latency > 0 && (installed || copied > 0) && copied <= lease,
                "The loaded C image did not supply the actual retained host batch"
            );
            callbacks.push(latency);
        } else {
            ensure!(
                calls == 0 && latency == 0 && copied == 0,
                "The original Rust trait unexpectedly reports C callbacks"
            );
        }
        entries.push(duration);
        total(&mut leases, lease)?;
        total(&mut copies, copied)?;
    }
    ensure!(
        ingress["point_key_copy_bytes"].as_u64() == Some(copies),
        "Native boundary and original ingress report different point-key copies"
    );
    let mut entry = distribution(entries)?;
    entry["count"] = json!(measured.len());
    let n = callbacks.len();
    let mut visitor = if n == 0 {
        json!({})
    } else {
        distribution(callbacks)?
    };
    visitor["count"] = json!(n);
    Ok(
        json!({"accepted_points":ingress["accepted"], "window_ns":bounds.end-bounds.start,
              "batch_and_lease_ids":measured,"entry":entry,"visitor":visitor,"retirements":measured.len(),
              "discarded_legacy_outcomes_outside_window":discarded, "retained_sample_bytes":leases,"copied_key_bytes":copies}),
    )
}

#[cfg(test)]
#[path = "../../../../tests/unit/native_dispositions.rs"]
mod tests;
