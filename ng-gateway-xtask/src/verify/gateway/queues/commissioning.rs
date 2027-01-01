//! Reconcile physical mailbox and delivery owners at both ends of a trial.
//! Peaks belong to each owner's lifetime. These samples do not measure the
//! exact time of a peak and never supply a missing protocol confirmation.

use super::{Amount, Snapshot, Usage};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Owner {
    owner_id: Uuid,
    policy_revision: Amount,
    accepting: bool,
}

impl Owner {
    fn same(&self, closing: &Self) -> AnyhowResult<()> {
        ensure!(
            !self.owner_id.is_nil()
                && self.owner_id == closing.owner_id
                && self.policy_revision == closing.policy_revision
                && self.accepting
                && closing.accepting,
            "Stopped, replaced or reconfigured resource owner"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bus {
    #[serde(flatten)]
    owner: Owner,
    available: Amount,
    limit: Amount,
    used: Amount,
    refused_drain: Amount,
    replacing: bool,
}

impl Bus {
    fn valid(&self) -> bool {
        self.limit.0 > 0
            && self.available.0.checked_add(self.used.0) == Some(self.limit.0)
            && self.refused_drain.0 == 0
            && !self.replacing
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Events {
    #[serde(flatten)]
    owner: Owner,
    bytes: Usage,
    pending: Usage,
    execution: Usage,
    refused_bytes: Amount,
    refused_encoding: Amount,
    refused_json_work: Amount,
    refused_pending: Amount,
    refused_queue_drain: Amount,
    draining: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Retained {
    #[serde(flatten)]
    owner: Owner,
    retained: Usage,
    refused_channel_reservations: Amount,
    refused_gateway_reservations: Amount,
    staging_limit_bytes: Amount,
    staging_used_bytes: Amount,
    draining: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Control {
    #[serde(flatten)]
    owner: Owner,
    bytes: Usage,
    pending: Usage,
    preflight: Usage,
    preflight_bytes: Usage,
    refused_execution_count: Amount,
    refused_execution_bytes: Amount,
    refused_preflight_count: Amount,
    refused_preflight_bytes: Amount,
    draining: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Engineering {
    #[serde(flatten)]
    owner: Owner,
    jobs: Usage,
    model_bytes: Usage,
    refused_jobs: Amount,
    refused_model_envelope: Amount,
    refused_model_pool: Amount,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Configuration {
    #[serde(flatten)]
    owner: Owner,
    pending: Usage,
    bytes: Usage,
    refused_payload: Amount,
    refused_pending: Amount,
    refused_bytes: Amount,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Materials {
    #[serde(flatten)]
    owner: Owner,
    bytes: Usage,
    compilations: Usage,
    refused_compilation: Amount,
    refused_bytes: Amount,
    refused_verification: Amount,
}

#[derive(Deserialize)]
struct Memory {
    managed_bytes_used: Amount,
    managed_bytes_limit: Amount,
    runtime_bytes_used: Amount,
    runtime_bytes_limit: Amount,
    driver_model_bytes_used: Amount,
    driver_model_bytes_limit: Amount,
}
impl Memory {
    fn check(&self) -> AnyhowResult<()> {
        // Categories are not added to the parent. Point-in-time counters
        // are sampled independently and are not an atomic sum.
        ensure!(
            self.managed_bytes_used.0 <= self.managed_bytes_limit.0
                && (1..=self.managed_bytes_limit.0).contains(&self.runtime_bytes_limit.0)
                && self.runtime_bytes_used.0 <= self.runtime_bytes_limit.0
                && (1..=self.managed_bytes_limit.0).contains(&self.driver_model_bytes_limit.0)
                && (1..=self.driver_model_bytes_limit.0).contains(&self.driver_model_bytes_used.0),
            "No active model or invalid process memory observation"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Native {
    #[serde(flatten)]
    owner: Owner,
    images: Usage,
    runtimes: Usage,
    bytes: Usage,
}

#[derive(Deserialize)]
struct Boundary {
    start: u64,
    end: u64,
    admission: Events,
    bus: Bus,
    operations: Control,
    engineering: Engineering,
    southward: Retained,
    materials: Materials,
    memory: Memory,
    native: Native,
    configuration: Configuration,
    queues: Vec<Snapshot>,
    queue_unavailable: Vec<u8>,
}

impl Boundary {
    fn owners(&self) -> [&Owner; 8] {
        [
            &self.admission.owner,
            &self.bus.owner,
            &self.native.owner,
            &self.operations.owner,
            &self.engineering.owner,
            &self.southward.owner,
            &self.materials.owner,
            &self.configuration.owner,
        ]
    }

    fn resources(&self) -> [&Usage; 17] {
        [
            &self.southward.retained,
            &self.native.images,
            &self.native.runtimes,
            &self.native.bytes,
            &self.admission.bytes,
            &self.admission.pending,
            &self.admission.execution,
            &self.operations.bytes,
            &self.operations.pending,
            &self.operations.preflight,
            &self.operations.preflight_bytes,
            &self.engineering.jobs,
            &self.engineering.model_bytes,
            &self.materials.bytes,
            &self.materials.compilations,
            &self.configuration.pending,
            &self.configuration.bytes,
        ]
    }

    fn check(&self) -> AnyhowResult<()> {
        ensure!(
            self.start > 0
                && self.start < self.end
                && self.bus.valid()
                && !self.admission.draining
                && !self.operations.draining
                && !self.southward.draining
                && self.southward.staging_used_bytes.0 <= self.southward.staging_limit_bytes.0,
            "Unavailable, draining or overdrawn queue"
        );
        ensure!(
            [
                self.admission.refused_pending,
                self.admission.refused_bytes,
                self.admission.refused_encoding,
                self.admission.refused_json_work,
                self.admission.refused_queue_drain,
                self.southward.refused_channel_reservations,
                self.southward.refused_gateway_reservations,
                self.operations.refused_execution_count,
                self.operations.refused_execution_bytes,
                self.operations.refused_preflight_count,
                self.operations.refused_preflight_bytes,
                self.engineering.refused_jobs,
                self.engineering.refused_model_envelope,
                self.engineering.refused_model_pool,
                self.materials.refused_bytes,
                self.materials.refused_compilation,
                self.materials.refused_verification,
                self.configuration.refused_payload,
                self.configuration.refused_bytes,
                self.configuration.refused_pending
            ]
            .into_iter()
            .all(|amount| amount.0 == 0),
            "Management, event, control or retained admission refused"
        );
        ensure!(
            self.queue_unavailable.len() == self.queues.len()
                && self.queue_unavailable.iter().all(|&n| n <= 4),
            "Missing or unbounded queue observation attempts"
        );
        self.memory.check()?;
        ensure!(
            self.native.images.used.0 > 0 && self.native.runtimes.used.0 > 0,
            "Missing resident native runtime"
        );
        for meter in self.resources() {
            meter.check()?;
        }
        Ok(())
    }
}

fn app(row: &Snapshot, index: usize) -> AnyhowResult<()> {
    let expected = match index {
        0 => 16,
        1 => 2,
        _ => anyhow::bail!("Excess subscriber"),
    };
    let policy = &row.delivery;
    ensure!(
        row.app_id > 0
            && !row.owner_id.is_nil()
            && row.configuration_revision.0 == 1
            && row.accepting
            && row.connected
            && policy.ordinary_attempt_limit.0 == expected
            && policy.latest_attempt_limit.0 == expected - 1
            && policy.payload_limit_bytes.0 == 65536
            && policy.timeout_ms.0 == 10000
            && policy.retry_ms.0 == 1000,
        "Unregistered delivery policy or app"
    );
    row.retention.check()
}

#[derive(Deserialize)]
struct Subscriber {
    app: u64,
    queue_owner: Uuid,
    initial_unavailable: u8,
}

pub(in crate::verify::gateway) fn verify(
    client: &Value,
    start: u64,
    cutoff: u64,
) -> AnyhowResult<()> {
    let before = Boundary::deserialize(&client["opening"]).context("Missing opening meters")?;
    let after = Boundary::deserialize(&client["closing"]).context("Missing closing meters")?;
    ensure!(
        before.end < start && after.start >= cutoff,
        "Quota inspection overlapped measured work"
    );
    before.check()?;
    after.check()?;
    for (a, b) in before.owners().into_iter().zip(after.owners()) {
        a.same(b)?;
    }
    for (first, end) in before.resources().into_iter().zip(after.resources()) {
        ensure!(
            first.limit == end.limit && first.peak.0 <= end.peak.0,
            "Changed budget or lost peak"
        );
    }
    let routes = Option::<[Subscriber; 2]>::deserialize(
        client
            .get("subscribers")
            .context("Absent route registration")?,
    )?;
    let routes: &[Subscriber] = routes.as_ref().map_or(&[], |pair| pair.as_slice());
    ensure!(
        routes.len() == before.queues.len() && routes.len() == after.queues.len(),
        "Missing app quota owner"
    );
    let mut distinct = BTreeSet::new();
    for (i, role) in routes.iter().enumerate() {
        let a = &before.queues[i];
        let b = &after.queues[i];
        app(a, i)?;
        app(b, i)?;
        ensure!(
            role.app == a.app_id
                && role.queue_owner == a.owner_id
                && role.initial_unavailable <= 4
                && distinct.insert(a.owner_id)
                && a.app_id == b.app_id
                && a.owner_id == b.owner_id
                && b.progress.completions.broker_acknowledged.0
                    > a.progress.completions.broker_acknowledged.0
                && b.retention.ordinary_bytes.peak.0 >= a.retention.ordinary_bytes.peak.0,
            "Wrong queue owner, no acknowledgement progress or regressed peak"
        );
    }
    Ok(())
}

#[derive(Deserialize)]
struct Drain {
    acquisition_end_ns: u64,
    polls: usize,
    unavailable: Vec<[u8; 2]>,
}

impl Drain {
    fn check(&self, prior: &[u8], terminal: &[u8]) -> AnyhowResult<()> {
        ensure!(
            (2..=150).contains(&self.polls)
                && self.polls == self.unavailable.len()
                && self.unavailable.iter().flatten().all(|&n| n <= 4)
                && self.unavailable.ends_with(&[[0, 0], [0, 0]])
                && prior == [0, 0]
                && terminal == [0, 0],
            "Two uninterrupted queue readings required after the last unavailable poll"
        );
        Ok(())
    }

    /// Closing observations consume the original budget. They cannot count
    /// towards the absolute minimum spacing required for each subsequent poll.
    fn check_window(
        &self,
        acquisition_end: u64,
        closing: Range<u64>,
        prior_start: u64,
        terminal_end: u64,
    ) -> AnyhowResult<()> {
        let before_prior = u64::try_from(self.polls)?
            .checked_sub(1)
            .and_then(|count| count.checked_mul(200_000_000))
            .context("Invalid retirement poll count")?;
        ensure!(
            self.acquisition_end_ns == acquisition_end
                && acquisition_end <= closing.start
                && closing.start <= closing.end
                && prior_start
                    .checked_sub(closing.end)
                    .is_some_and(|ns| ns >= before_prior)
                && terminal_end
                    .checked_sub(prior_start)
                    .is_some_and(|ns| ns >= 200_000_000)
                && terminal_end
                    .checked_sub(acquisition_end)
                    .is_some_and(|ns| ns <= 30_000_000_000),
            "Incomplete or unbounded MQTT retirement interval"
        );
        Ok(())
    }
}

/// Verify the original owners at the end of the acquisition drain and again
/// after the route-specific backlog has had time to clear. Never add snapshots
/// or count delayed completions as steady traffic.
pub(in crate::verify::gateway) fn quiescent(
    client: &Value,
    acquisition_end: u64,
) -> AnyhowResult<[bool; 2]> {
    let closing = Boundary::deserialize(&client["closing"])?;
    let drain = &client["drained"];
    let terminal = Boundary::deserialize(&drain["terminal"])?;
    let previous = Boundary::deserialize(&drain["prior"])?;
    let readings = Drain::deserialize(drain)?;
    readings.check(&previous.queue_unavailable, &terminal.queue_unavailable)?;
    readings.check_window(
        acquisition_end,
        closing.start..closing.end,
        previous.start,
        terminal.end,
    )?;
    let mut last = &closing;
    let mut complete = [true; 2];
    for next in [&previous, &terminal] {
        ensure!(
            last.queues.len() == 2
                && next.queues.len() == 2
                && next
                    .start
                    .checked_sub(last.end)
                    .is_some_and(|ns| ns >= 200_000_000)
                && next.end >= next.start,
            "Inconsistent retiring owners"
        );
        next.check()?;
        for (a, b) in last.owners().into_iter().zip(next.owners()) {
            a.same(b)?;
        }
        for (i, (before, after)) in last.queues.iter().zip(&next.queues).enumerate() {
            app(after, i)?;
            ensure!(
                before.app_id == after.app_id
                    && before.owner_id == after.owner_id
                    && before.progress.completions.broker_acknowledged.0
                        <= after.progress.completions.broker_acknowledged.0
                    && before.retention.ordinary_bytes.peak.0
                        <= after.retention.ordinary_bytes.peak.0,
                "Changed queue or regressed acknowledgement during drain"
            );
            complete[i] &= !after.progress.has_pending_work;
        }
        last = next;
    }
    Ok(complete)
}

/// Fixed sampling offsets, the original fault and cutover delimit comparable
/// running periods. Lifetime high-water marks are not concurrent occupancy.
#[derive(Deserialize)]
struct Occupancy {
    at: u64,
    collector_tasks: u64,
    memory: Memory,
    controls: Usage,
    jobs: Usage,
    native: Usage,
    runtimes: Usage,
    southward: Usage,
    queue_bytes: [Usage; 2],
    latest_slots: [Usage; 2],
    queue_unavailable: [u8; 2],
}

impl Occupancy {
    fn check(&self) -> AnyhowResult<()> {
        self.memory.check()?;
        for item in [
            &self.controls,
            &self.jobs,
            &self.native,
            &self.runtimes,
            &self.southward,
            &self.queue_bytes[0],
            &self.queue_bytes[1],
            &self.latest_slots[0],
            &self.latest_slots[1],
        ] {
            item.check()?;
        }
        ensure!(
            self.native.used.0 > 0
                && self.runtimes.used.0 > 0
                && self.queue_unavailable.iter().all(|&n| n <= 4),
            "Unverifiable live delivery owners"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
struct Process {
    at_ns: u64,
    complete_ns: u64,
    rss_bytes: u64,
    file_descriptors: u64,
    threads: u64,
}

#[derive(Serialize)]
struct Band {
    count: usize,
    min: u64,
    max: u64,
    thirds: [u64; 3],
    rising: bool,
}

impl TryFrom<Vec<u64>> for Band {
    type Error = AnyhowError;

    fn try_from(mut series: Vec<u64>) -> AnyhowResult<Self> {
        let n = series.len();
        ensure!(n >= 6, "Insufficient matched readings for a resource trend");
        let min = *series.iter().min().context("No readings")?;
        let max = *series.iter().max().context("No readings")?;
        let (head, rest) = series.split_at_mut(n / 3);
        let (middle, tail) = rest.split_at_mut(n * 2 / 3 - n / 3);
        let median = |s: &mut [u64]| {
            let rank = (s.len() - 1) / 2;
            *s.select_nth_unstable(rank).1
        };
        let thirds = [median(head), median(middle), median(tail)];
        let rising =
            thirds[0] < thirds[1] && thirds[1] < thirds[2] && tail.iter().all(|&v| v > thirds[0]);
        Ok(Self {
            count: n,
            min,
            max,
            thirds,
            rising,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::verify::gateway) enum Gauge {
    RssBytes,
    Descriptors,
    Threads,
    ManagedBytes,
    RuntimeBytes,
    ModelBytes,
    NativeImages,
    NativeRuntimes,
    CollectorTasks,
    EngineeringJobs,
    PendingControls,
    SouthwardBytes,
    NormalBytes,
    DelayedBytes,
    NormalSlots,
    DelayedSlots,
}

#[derive(Serialize)]
struct Readings {
    initial: Band,
    restored: Band,
    installed: Band,
}

impl Readings {
    fn sustained(&self) -> bool {
        self.restored.rising
            && self.installed.rising
            && self.installed.thirds[2] > self.restored.thirds[2]
    }
}

#[derive(Serialize)]
pub(in crate::verify::gateway) struct Trends {
    intervals_ns: [Range<u64>; 3],
    series: BTreeMap<Gauge, Readings>,
    pub sustained_growth: Vec<Gauge>,
}

impl Trends {
    fn measure<T>(
        &mut self,
        name: Gauge,
        groups: &[Vec<&T>; 3],
        value: impl Fn(&T) -> u64,
    ) -> AnyhowResult<()> {
        let read =
            |items: &[&T]| Band::try_from(items.iter().map(|row| value(row)).collect::<Vec<_>>());
        let [initial, restored, installed] = groups;
        let measure = Readings {
            initial: read(initial)?,
            restored: read(restored)?,
            installed: read(installed)?,
        };
        if measure.sustained() {
            self.sustained_growth.push(name);
        }
        self.series.insert(name, measure);
        Ok(())
    }

    pub(in crate::verify::gateway) fn inspect(
        evidence: &Value,
        origin: u64,
        minutes: usize,
        intervals_ns: [Range<u64>; 3],
    ) -> AnyhowResult<Self> {
        let process = Vec::<Process>::deserialize(&evidence["process"])?;
        let quotas = Vec::<Occupancy>::deserialize(&evidence["client"]["resources"])?;
        ensure!(
            quotas.windows(2).all(|w| w[0].at < w[1].at)
                && intervals_ns
                    .iter()
                    .all(|range| range.start >= origin && range.start < range.end)
                && intervals_ns.windows(2).all(|w| w[0].end <= w[1].start),
            "Invalid resource interval"
        );
        ensure!(
            process.len() == minutes && quotas.len() == 2 * minutes,
            "Missing full process or queue series"
        );
        for (index, row) in quotas.iter().enumerate() {
            ensure!(
                row.at
                    .checked_sub(origin)
                    .is_some_and(|time| time / 30_000_000_000 == index as u64),
                "Missing or late workload meter at {index}"
            );
            row.check()?;
        }
        let procs = intervals_ns.each_ref().map(|span| {
            process
                .iter()
                .filter(|item| span.contains(&item.at_ns) && span.contains(&item.complete_ns))
                .collect::<Vec<_>>()
        });
        // Meters are requested every 30s, controls every 60s. Take the
        // original minute slots for trend comparisons; validate all readings.
        let meters = intervals_ns.each_ref().map(|span| {
            quotas
                .iter()
                .filter(|item| {
                    span.contains(&item.at) && (item.at - origin) % 60_000_000_000 < 30_000_000_000
                })
                .collect::<Vec<_>>()
        });
        let mut out = Self {
            intervals_ns,
            series: BTreeMap::new(),
            sustained_growth: Vec::new(),
        };
        out.measure(Gauge::RssBytes, &procs, |v| v.rss_bytes)?;
        out.measure(Gauge::Descriptors, &procs, |v| v.file_descriptors)?;
        out.measure(Gauge::Threads, &procs, |v| v.threads)?;
        out.measure(Gauge::ManagedBytes, &meters, |v| {
            v.memory.managed_bytes_used.0
        })?;
        out.measure(Gauge::RuntimeBytes, &meters, |v| {
            v.memory.runtime_bytes_used.0
        })?;
        out.measure(Gauge::ModelBytes, &meters, |v| {
            v.memory.driver_model_bytes_used.0
        })?;
        out.measure(Gauge::NativeImages, &meters, |v| v.native.used.0)?;
        out.measure(Gauge::NativeRuntimes, &meters, |v| v.runtimes.used.0)?;
        out.measure(Gauge::CollectorTasks, &meters, |v| v.collector_tasks)?;
        out.measure(Gauge::EngineeringJobs, &meters, |v| v.jobs.used.0)?;
        out.measure(Gauge::PendingControls, &meters, |v| v.controls.used.0)?;
        out.measure(Gauge::SouthwardBytes, &meters, |v| v.southward.used.0)?;
        out.measure(Gauge::NormalBytes, &meters, |v| v.queue_bytes[0].used.0)?;
        out.measure(Gauge::DelayedBytes, &meters, |v| v.queue_bytes[1].used.0)?;
        out.measure(Gauge::NormalSlots, &meters, |v| v.latest_slots[0].used.0)?;
        out.measure(Gauge::DelayedSlots, &meters, |v| v.latest_slots[1].used.0)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn workload_trend_needs_repeated_growth_after_both_interventions() -> AnyhowResult<()> {
        assert!(Band::try_from(vec![1, 2, 3, 4, 5]).is_err());
        let mut reads = Readings {
            initial: Band::try_from(vec![1, 1, 2, 2, 3, 3])?,
            restored: Band::try_from(vec![10, 11, 12, 13, 14, 15])?,
            installed: Band::try_from(vec![15, 16, 17, 18, 19, 20])?,
        };
        assert!(reads.sustained());
        assert_eq!(reads.installed.thirds, [15, 17, 19]);
        reads.installed = Band::try_from(vec![16, 15, 42, 16, 15, 16])?;
        assert!(!reads.sustained());
        reads.installed = Band::try_from(vec![7, 7, 8, 8, 9, 9])?;
        assert!(reads.installed.rising && !reads.sustained());
        reads.installed = Band::try_from(vec![15, 15, 15, 16, 16, 16, 15, 18, 18])?;
        assert!(!reads.installed.rising);
        Ok(())
    }

    #[test]
    fn retirement_cannot_extend_the_original_thirty_seconds() -> AnyhowResult<()> {
        let mut history = Drain {
            acquisition_end_ns: 901,
            polls: 150,
            unavailable: vec![[0, 0]; 150],
        };
        let closed = 901_u64;
        let prior = closed + 29_800_000_000;
        let end = closed + 30_000_000_000;
        history.check(&[0, 0], &[0, 0])?;
        history.check_window(closed, closed..closed, prior, end)?;
        assert!(history
            .check_window(closed, closed..closed, prior, end + 1)
            .is_err());
        assert!(history
            .check_window(closed, closed..closed, prior - 1, end)
            .is_err());
        assert!(history
            .check_window(closed, closed..closed, prior, closed - 1)
            .is_err());
        history.polls += 1;
        history.unavailable.push([0, 0]);
        assert!(history.check(&[0, 0], &[0, 0]).is_err());
        Ok(())
    }

    #[test]
    fn closing_work_and_retries_spend_the_original_retirement_budget() -> AnyhowResult<()> {
        let second = 1_000_000_000;
        let cutoff = 26 * second;
        let mut reads = Drain {
            acquisition_end_ns: cutoff,
            polls: 3,
            unavailable: vec![[1, 0], [0, 0], [0, 0]],
        };
        let prepared = cutoff + 2 * second;
        let closing = cutoff..prepared;
        let prior = prepared + 28 * second - 200_000_000;
        reads.check(&[0, 0], &[0, 0])?;
        reads.check_window(cutoff, closing.clone(), prior, cutoff + 30 * second)?;
        for invalid in [
            reads.check_window(cutoff, closing.clone(), prior, cutoff + 30 * second + 1),
            reads.check_window(cutoff, closing.clone(), prior, prepared + 29 * second),
            reads.check_window(cutoff, cutoff - 1..prepared, prior, cutoff + 30 * second),
            reads.check_window(cutoff, closing.clone(), prepared + 399_999_999, prior),
        ] {
            assert!(invalid.is_err());
        }
        // A re-encoded report cannot move acquisition to the end of closing.
        reads.acquisition_end_ns = prepared;
        assert!(reads
            .check_window(cutoff, closing, prior, prepared + 29 * second)
            .is_err());
        Ok(())
    }

    #[test]
    fn missing_or_retried_snapshots_cannot_complete_the_terminal_pair() -> AnyhowResult<()> {
        let mut history = Drain {
            acquisition_end_ns: 901,
            polls: 3,
            unavailable: vec![[0, 2], [0, 0], [0, 0]],
        };
        history.check(&[0, 0], &[0, 0])?;
        assert!(history.check(&[1, 0], &[0, 0]).is_err());
        assert!(history.check(&[0, 0], &[0, 1]).is_err());
        for (turn, count) in [(0, 5), (1, 1), (2, 1)] {
            history.unavailable[turn][0] = count;
            assert!(history.check(&[0, 0], &[0, 0]).is_err());
            history.unavailable[turn][0] = 0;
        }
        history.unavailable.pop();
        assert!(history.check(&[0, 0], &[0, 0]).is_err());
        Ok(())
    }

    #[test]
    fn endpoint_count_cannot_substitute_for_actual_queue_owner_or_reservations() -> AnyhowResult<()>
    {
        let mut row = json!({"ownerId":Uuid::new_v4(),"policyRevision":"1","limit":"20","used":"11",
            "available":"9","accepting":true,"replacing":false,"refusedDrain":"0"});
        let original = Bus::deserialize(&row)?;
        assert!(original.valid());
        original.owner.same(&original.owner)?;
        row["available"] = json!("10");
        assert!(!Bus::deserialize(&row)?.valid());
        row["available"] = json!("9");
        row["ownerId"] = json!(Uuid::new_v4());
        assert!(original.owner.same(&Bus::deserialize(&row)?.owner).is_err());
        row["refusedDrain"] = json!("1");
        assert!(!Bus::deserialize(&row)?.valid());
        row["used"] = json!("011");
        assert!(Bus::deserialize(&row).is_err());
        Ok(())
    }
}
