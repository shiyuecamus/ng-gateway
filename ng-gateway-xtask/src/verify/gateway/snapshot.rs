//! Require a physically correlated pair of devices, a retained owner and two real subscribers.
use super::{ingress, monitor, number, records, total, Role, Window};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const DEVICE_POINTS: u64 = 50;
const POINTS: u64 = 2 * DEVICE_POINTS;
const MAX_BODIES: u64 = 192;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SharedReader {
    reader: usize,
    device: u64,
    bodies: u64,
    unique_revisions: u64,
    acquisition_allocations: u64,
    acquisition_allocated_bytes: u64,
    peak_version_header_lease_bytes: u64,
    probe_visits: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrozenReader {
    reader: usize,
    device: u64,
    bodies: u64,
    unique_revisions: u64,
    point_clones: u64,
    inline_cloned_bytes: u64,
    peak_retained_bytes: u64,
}

/// Preserve the association between each original client and the device it
/// retained. Independent readers can have identical counts.
pub(super) fn review_readers(role: Role, readers: &Value) -> AnyhowResult<()> {
    let rows = readers
        .as_array()
        .filter(|r| r.len() == 2)
        .context("Missing snapshot reader")?;
    let mut devices = BTreeSet::new();
    for (position, row) in rows.iter().enumerate() {
        let (reader, device, bodies, revisions) = match role {
            Role::Candidate => {
                let sample = SharedReader::deserialize(row)?;
                ensure!(
                    sample.acquisition_allocations == sample.bodies
                        && sample.acquisition_allocated_bytes >= sample.acquisition_allocations
                        && sample.peak_version_header_lease_bytes > 0
                        && sample.probe_visits >= sample.bodies
                        && sample
                            .bodies
                            .checked_mul(DEVICE_POINTS)
                            .is_some_and(|max| sample.probe_visits <= max),
                    "Unverified shared snapshot reader {position}"
                );
                (
                    sample.reader,
                    sample.device,
                    sample.bodies,
                    sample.unique_revisions,
                )
            }
            Role::Baseline => {
                let sample = FrozenReader::deserialize(row)?;
                ensure!(
                    sample.point_clones == 0
                        && sample.inline_cloned_bytes == 0
                        && sample.peak_retained_bytes == 0,
                    "Changed frozen snapshot reader {position}"
                );
                (
                    sample.reader,
                    sample.device,
                    sample.bodies,
                    sample.unique_revisions,
                )
            }
        };
        ensure!(
            reader == position
                && device > 0
                && devices.insert(device)
                && (2..=MAX_BODIES).contains(&bodies)
                && (1..=bodies).contains(&revisions),
            "Invalid or repeated snapshot reader or device"
        );
    }
    Ok(())
}

#[derive(Default)]
struct Publications {
    first: Option<u64>,
    last: Option<u64>,
    points: [u64; 2],
    values: [BTreeMap<u64, u64>; 2],
}

impl Publications {
    fn capture(
        path: &Path,
        devices: [u64; 2],
        physical: &BTreeMap<u64, u64>,
    ) -> AnyhowResult<Self> {
        ensure!(
            devices[0] != devices[1] && !devices.contains(&0),
            "Missing distinct snapshot devices"
        );
        let mut history = Self::default();
        let mut keys = BTreeSet::new();
        records(path, |_, line| {
            let row = line
                .split('\t')
                .take(12)
                .map(number)
                .collect::<AnyhowResult<Vec<_>>>()?;
            let &[at, config, session, attempt, count, d1, p1, a, d2, p2, b] = row.as_slice()
            else {
                anyhow::bail!("Invalid snapshot publication")
            };
            let key = [config, session, attempt];
            ensure!(
                history.last.is_none_or(|value| at > value)
                    && !key.contains(&0)
                    && keys.insert(key)
                    && count == POINTS
                    && p1 != p2
                    && p1 > 0
                    && p2 > 0,
                "Invalid two-device atomic publication"
            );
            let (points, values) = if [d1, d2] == devices {
                ([p1, p2], [a, b])
            } else {
                ensure!([d2, d1] == devices, "Changed publication identities");
                ([p2, p1], [b, a])
            };
            ensure!(
                physical.contains_key(&values[0])
                    && values[0].checked_sub(DEVICE_POINTS) == Some(values[1]),
                "Snapshot devices did not use the same complete original Modbus reply"
            );
            if history.first.is_none() {
                history.first = Some(at);
                history.points = points;
            }
            ensure!(history.points == points, "Snapshot point changed");
            for (table, value) in history.values.iter_mut().zip(values) {
                ensure!(
                    table.insert(value, at).is_none(),
                    "Repeated snapshot generation"
                );
            }
            history.last = Some(at);
            Ok(())
        })?;
        Ok(history)
    }
}

#[derive(Eq, PartialEq)]
struct Read {
    at: u64,
    value: u64,
    revision: u64,
    cost: [u64; 6],
}

impl Read {
    fn cost(fields: &[u64], shared: bool, reading: bool) -> AnyhowResult<[u64; 6]> {
        match (shared, fields) {
            (true, &[requests, bytes, view, root, layout, visits]) => {
                ensure!(requests>0&&bytes>=view&&view>0&&root>0&&layout>view&&(1..=DEVICE_POINTS).contains(&visits),"Invalid measured reader allocation, immutable version charge or sampled slot count");
                Ok([requests, bytes, view, root, layout, visits])
            }
            (false, &[clones, bytes, retained]) => {
                ensure!(
                    (clones == 0) == (bytes == 0)
                        && bytes >= clones
                        && retained == 0
                        && clones == if reading { 0 } else { DEVICE_POINTS },
                    "Frozen reader clone trace differs from actual read"
                );
                Ok([clones, bytes, retained, 0, 0, 0])
            }
            _ => anyhow::bail!("Wrong snapshot cost layout"),
        }
    }
}

#[derive(Default)]
struct Readers {
    reads: [Vec<Read>; 2],
    retained: Option<Read>,
    release: Option<u64>,
    held: usize,
}
impl Readers {
    fn open(
        path: &Path,
        role: Role,
        devices: [u64; 2],
        published: &Publications,
    ) -> AnyhowResult<Self> {
        let shared = role == Role::Candidate;
        let mut result = Self::default();
        let mut previous = 0;
        records(path, |n, line| {
            if n == 1 && shared {
                ensure!(
                    line == "ng-gateway.snapshot-reader.v3",
                    "Missing the current host allocator and version lease snapshot schema"
                );
                return Ok(());
            }
            let mut fields = line.split('\t');
            let stage = fields.next().context("Missing snapshot event")?;
            let data = fields
                .take(13)
                .map(number)
                .collect::<AnyhowResult<Vec<_>>>()?;
            let &[at, id, device, point, value, revision, ref cost @ ..] = data.as_slice() else {
                anyhow::bail!("Incomplete reader observation")
            };
            let index = usize::try_from(id)?;
            ensure!(
                at >= previous
                    && index < 2
                    && devices[index] == device
                    && published.points[index] == point
                    && published.values[index].contains_key(&value)
                    && revision > 0,
                "Snapshot reader did not retain its actual authorized publication"
            );
            previous = at;
            let observation = Read {
                at,
                value,
                revision,
                cost: Read::cost(cost, shared, stage == "read")?,
            };
            if stage == "read" {
                ensure!(
                    result.reads[index].len() < MAX_BODIES as usize,
                    "Snapshot read window exceeded the independent client bound"
                );
                result.reads[index].push(observation);
                return Ok(());
            }
            ensure!(
                id == 0 && result.release.is_none(),
                "Ambiguous retained reader"
            );
            if stage == "hold" {
                ensure!(
                    result.retained.replace(observation).is_none(),
                    "Duplicate snapshot hold"
                );
            } else {
                let origin = result
                    .retained
                    .as_ref()
                    .context("Lost original snapshot hold")?;
                ensure!(
                    observation.value == origin.value
                        && observation.revision == origin.revision
                        && observation.cost == origin.cost,
                    "An old reader changed after publication"
                );
                match stage {
                    "held" => result.held += 1,
                    "release" => result.release = Some(at),
                    _ => anyhow::bail!("Unknown snapshot reader event"),
                }
            }
            Ok(())
        })?;
        Ok(result)
    }
}

pub(super) fn measure(
    directory: &Path,
    devices: [u64; 2],
    role: Role,
    window: Window,
) -> AnyhowResult<Value> {
    let physical = monitor::physical(&directory.join("channel-1-peer.jsonl"), POINTS)?;
    let history = Publications::capture(
        &directory.join("snapshot-publications.tsv"),
        devices,
        &physical,
    )?;
    let readers = Readers::open(
        &directory.join("snapshot-readers.tsv"),
        role,
        devices,
        &history,
    )?;
    let clients = monitor::clients(directory, role, 2)?;
    let bounds = window.bounds(history.first.context("No two-device publications")?)?;
    let duration = bounds.end - bounds.start;
    let first = readers
        .retained
        .context("Missing original retained reader")?;
    let end = readers.release.context("Missing snapshot release")?;
    ensure!(
        end >= first.at
            && end - first.at >= duration
            && readers.held > 0
            && history.last.is_some_and(|at| at >= bounds.end),
        "Retained snapshot did not cover the registered window"
    );
    let later = readers.reads[0]
        .iter()
        .filter(|row| {
            row.at >= first.at
                && row.at < end
                && history.values[0][&row.value] > history.values[0][&first.value]
        })
        .map(|r| r.value)
        .collect::<BTreeSet<_>>();
    ensure!(!later.is_empty(), "No newer publications during retention");
    let mut held =
        json!({"value":first.value,"held_ns":end-first.at,"newer_publications":later.len()});
    let keys: &[&str] = if role == Role::Candidate {
        held["version"] = json!(first.revision);
        &[
            "acquisition_allocations",
            "acquisition_bytes",
            "view_bytes",
            "version_header_lease_bytes",
            "sample_layout_bytes",
            "probe_visits",
        ]
    } else {
        held["revision_ms"] = json!(first.revision);
        &["clones", "copy_bytes", "retained_bytes"]
    };
    for (key, n) in keys.iter().zip(first.cost) {
        held[*key] = json!(n);
    }
    let mut results = Vec::new();
    for (i, client) in clients.iter().enumerate() {
        let reads = &readers.reads[i];
        ensure!(
            client
                .bodies
                .iter()
                .filter_map(|b| b.value)
                .eq(reads.iter().map(|r| r.value)),
            "Snapshot values disagree with independent client"
        );
        let mut revisions = BTreeSet::new();
        let mut distinct = BTreeSet::new();
        let (mut n, mut requests, mut bytes, mut peak, mut visits) = (0, 0, 0, 0, 0);
        for row in reads
            .iter()
            .filter(|r| bounds.contains(&history.values[i][&r.value]))
        {
            n += 1;
            revisions.insert(row.revision);
            distinct.insert(row.value);
            total(&mut requests, row.cost[0])?;
            total(&mut bytes, row.cost[1])?;
            if role == Role::Candidate {
                ensure!(
                    row.cost[0] == 1 && row.cost[1] == row.cost[2],
                    "Steady observation allocated storage beyond its fixed shared view"
                );
                peak = peak.max(row.cost[3]);
                total(&mut visits, row.cost[5])?;
            } else {
                peak = peak.max(row.cost[2]);
            }
        }
        ensure!(distinct.len() >= 2, "No concurrent revisions");
        let mut stats =
            json!({"reader":i,"device":devices[i],"bodies":n,"unique_revisions":revisions.len()});
        if role == Role::Candidate {
            stats["acquisition_allocations"] = json!(requests);
            stats["acquisition_allocated_bytes"] = json!(bytes);
            stats["peak_version_header_lease_bytes"] = json!(peak);
            stats["probe_visits"] = json!(visits);
        } else {
            stats["point_clones"] = json!(requests);
            stats["inline_cloned_bytes"] = json!(bytes);
            stats["peak_retained_bytes"] = json!(peak);
        }
        results.push(stats);
    }
    let groups = history.values[0]
        .values()
        .filter(|t| bounds.contains(t))
        .count();
    let ingress = ingress::measure(&directory.join("ingress.tsv"), window)?;
    let accepted = ingress["accepted"]
        .as_u64()
        .context("Missing accepted snapshot count")?;
    ensure!(
        groups > 0
            && accepted > 0
            && accepted % POINTS == 0
            && ingress["failed"] == 0
            && ingress["committed_batch_ids"].is_array(),
        "Invalid measured snapshot window"
    );
    let readers = Value::Array(results);
    review_readers(role, &readers)?;
    Ok(
        json!({"ingress":ingress,"accepted_points":accepted,"window_ns":duration,"published_groups":groups,"readers":readers,"retained_reader":held}),
    )
}

#[cfg(test)]
mod tests {
    use super::{review_readers, Publications, Readers, Role};
    use anyhow::Result as AnyhowResult;
    use serde_json::json;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn equal_reader_metrics_require_distinct_devices_and_the_registered_role() -> AnyhowResult<()> {
        let shared = |id, device| {
            json!({"reader":id,"device":device,"bodies":100,
            "unique_revisions":100,"acquisition_allocations":100,
            "acquisition_allocated_bytes":10400,"peak_version_header_lease_bytes":192,"probe_visits":100})
        };
        let frozen = |id, device| {
            json!({"reader":id,"device":device,"bodies":100,
            "unique_revisions":100,"point_clones":0,"inline_cloned_bytes":0,"peak_retained_bytes":0})
        };
        for (role, other, mut readings) in [
            (
                Role::Candidate,
                Role::Baseline,
                json!([shared(0, 11), shared(1, 14)]),
            ),
            (
                Role::Baseline,
                Role::Candidate,
                json!([frozen(0, 11), frozen(1, 14)]),
            ),
        ] {
            review_readers(role, &readings)?;
            assert!(review_readers(other, &readings).is_err());
            for (key, value) in [
                ("device", 11),
                ("reader", 0),
                ("bodies", 193),
                ("unique_revisions", 101),
            ] {
                let mut changed = readings.clone();
                changed[1][key] = json!(value);
                assert!(review_readers(role, &changed).is_err(), "{role:?} {key}");
            }
            readings[1] = readings[0].clone();
            assert!(review_readers(role, &readings).is_err());
        }
        Ok(())
    }

    #[test]
    fn unmetered_snapshot_cannot_claim_live_reader_storage() -> AnyhowResult<()> {
        let folder = tempdir()?;
        let file = folder.path().join("reader.tsv");
        let mut history = Publications {
            points: [10, 20],
            ..Publications::default()
        };
        history.values[0].insert(4, 1);
        for (row, error) in [
            (
                "read\t1\t0\t1\t10\t4\t1\t0\t0\t0\n",
                "current host allocator",
            ),
            (
                "ng-gateway.snapshot-reader.v3\nread\t1\t0\t1\t10\t4\t1\t0\t0\t104\t0\t304\t1\n",
                "Invalid measured reader allocation",
            ),
        ] {
            fs::write(&file, row)?;
            let actual = Readers::open(&file, Role::Candidate, [1, 2], &history);
            assert!(actual.is_err_and(|e| format!("{e:#}").contains(error)));
        }
        Ok(())
    }
}
