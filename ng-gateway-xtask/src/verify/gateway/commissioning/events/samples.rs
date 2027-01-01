//! Per-coordinate chronology. A matching count, final value or ID from a different
//! station never supplies an absent event.
use super::{
    super::{
        oracle::quantiles,
        trace::{Observation, Trace},
    },
    monitor::Arrival,
    relay::{self, Wave},
    source::{self, Timeline},
    Client, EventTiming, Family,
};
use crate::verify::{abi::digest, evidence::bounded_bytes};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::json;
use std::{
    array,
    collections::{HashMap, HashSet},
    path::Path,
    str,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Initial,
    Single,
    Hundred,
    Full,
    Questionable,
    RestoredQuality,
    LateSource,
    Reconnected,
    Done,
}

struct Point {
    lane: usize,
    offset: usize,
    phase: Phase,
}

impl Point {
    fn accept(
        &mut self,
        input: Observation,
        committed: u64,
        family: Family,
        source: &Timeline,
    ) -> AnyhowResult<Option<(usize, u64)>> {
        let first = self.lane == 0 && self.offset == 0;
        let (code, quality, index, next) = match self.phase {
            Phase::Initial => {
                ensure!(
                    committed < source.before,
                    "Initial event after registration"
                );
                let next = if first {
                    Phase::Single
                } else if self.lane == 0 && self.offset < 100 {
                    Phase::Hundred
                } else {
                    Phase::Full
                };
                (1, 1, None, next)
            }
            Phase::Single => (2, 1, Some(0), Phase::Hundred),
            Phase::Hundred => (3, 1, Some(1), Phase::Full),
            Phase::Full => {
                let next = if first {
                    Phase::Questionable
                } else if self.lane == 0 {
                    Phase::Reconnected
                } else {
                    Phase::Done
                };
                (4, 1, Some(2), next)
            }
            Phase::Questionable => (4, 2, Some(3), Phase::RestoredQuality),
            Phase::RestoredQuality => (4, 1, Some(4), Phase::LateSource),
            Phase::LateSource => (5, 1, Some(5), Phase::Reconnected),
            Phase::Reconnected => {
                ensure!(
                    committed > source.after,
                    "Recovered value inside original window"
                );
                let value = match family {
                    Family::Opcua => 10_000_001,
                    Family::Iec61850 => 100_000_001,
                };
                (value, 1, None, Phase::Done)
            }
            Phase::Done => anyhow::bail!("Duplicate after terminal event"),
        };
        let expected = self.lane * 1_000_000 + self.offset * 10 + code;
        ensure!(input.value as usize==expected && input.attributes==[5,quality,1,0],
             "Unexpected sample, status or freshness during {:?} for ({},{}): {} vs {expected}, {:?}",
             self.phase,self.lane,self.offset,input.value,input.attributes);
        let measured = match index {
            Some(wave) => {
                let start = source.issued[wave].begin;
                let end = source
                    .issued
                    .get(wave + 1)
                    .map_or(source.after, |issue| issue.begin);
                ensure!(
                    (start..end).contains(&committed),
                    "Event outside its original wave"
                );
                Some((wave, committed - start))
            }
            None => None,
        };
        self.phase = next;
        Ok(measured)
    }
}

fn positions(
    input: &[u8],
    client: &Client,
    width: usize,
) -> AnyhowResult<HashMap<(i32, i32, i32), Point>> {
    let mut coordinates = HashSet::with_capacity(client.points);
    let mut installed = HashMap::with_capacity(client.points);
    for line in str::from_utf8(input)?.lines() {
        let mut it = line.split('\t');
        let lane: usize = it.next().context("Missing event group")?.parse()?;
        let offset: usize = it.next().context("No offset")?.parse()?;
        let channel: i32 = it.next().context("No channel")?.parse()?;
        let device: i32 = it.next().context("No device")?.parse()?;
        let point: i32 = it.next().context("No point")?.parse()?;
        ensure!(
            it.next().is_none()
                && client
                    .channels
                    .get(lane)
                    .is_some_and(|c| c.channel == channel)
                && offset < width
                && device > 0
                && point > 0
                && coordinates.insert((lane, offset)),
            "Missing or duplicate physical event coordinate"
        );
        ensure!(
            installed
                .insert(
                    (channel, device, point),
                    Point {
                        lane,
                        offset,
                        phase: Phase::Initial
                    }
                )
                .is_none(),
            "Duplicate installed event point"
        );
    }
    ensure!(installed.len() == client.points, "Incomplete event grid");
    Ok(installed)
}

/// One entry per host commit containing a full-change sample. Count the
/// batch once regardless of how many points it carried.
#[derive(Clone, Copy, serde::Serialize)]
struct Boundary {
    version: u64,
    start_ns: u64,
    end_ns: u64,
}

#[derive(Default, Clone, serde::Serialize)]
struct Batches {
    count: usize,
    first: Option<Boundary>,
    last: Option<Boundary>,
    longest_idle_ns: Option<u64>,
    idle_between_versions: Option<[u64; 2]>,
    overlapping: usize,
}

impl Batches {
    fn record(&mut self, next: Boundary) {
        self.count += 1;
        if self
            .first
            .is_none_or(|prior| next.start_ns < prior.start_ns)
        {
            self.first = Some(next);
        }
        if let Some(prior) = self.last {
            if let Some(gap) = next.start_ns.checked_sub(prior.end_ns) {
                if self.longest_idle_ns.is_none_or(|old| gap > old) {
                    self.longest_idle_ns = Some(gap);
                    self.idle_between_versions = Some([prior.version, next.version]);
                }
            } else {
                self.overlapping += 1;
            }
        }
        if self.last.is_none_or(|prior| next.end_ns > prior.end_ns) {
            self.last = Some(next);
        }
    }
}

pub(super) fn reconcile(
    dir: &Path,
    client: &Client,
    width: usize,
    timelines: &[Timeline],
) -> AnyhowResult<EventTiming> {
    let catalog = dir.join("event-points.tsv");
    let mut positions = positions(&bounded_bytes(&catalog, 8 * 1024 * 1024)?, client, width)?;
    let trace = dir.join("host.bin");
    ensure!(
        str::from_utf8(&bounded_bytes(&dir.join("host-observation.status"), 128)?)?.trim()
            == "complete",
        "Unconfirmed host trace"
    );
    let bytes = bounded_bytes(&trace, 32 * 1024 * 1024)?;
    let mut frames = Trace::new(&bytes, width)?;
    let mut previous = HashMap::new();
    let mut issued: [Vec<u64>; 6] = array::from_fn(|_| Vec::new());
    let mut latencies = Vec::new();
    let mut received = 0;
    let mut batches = vec![Batches::default(); timelines.len()];
    while let Some(frame) = frames.read()? {
        if let Some((epoch, version)) =
            previous.insert(frame.channel, (frame.generation, frame.version))
        {
            ensure!(
                epoch == frame.generation && version < frame.version,
                "Out of order installation, version or epoch"
            );
        }
        latencies.push(frame.committed - frame.start);
        let mut full_lane = None;
        for raw in frame.samples {
            let sample = Observation::try_from(raw)?;
            let point = positions
                .get_mut(&(frame.channel, sample.device, sample.point))
                .context("Host sample does not exist in the enrolled event grid")?;
            if let Some((wave, elapsed)) = point.accept(
                sample,
                frame.committed,
                client.protocol,
                &timelines[point.lane],
            )? {
                issued[wave].push(elapsed);
                if wave == 2 {
                    ensure!(
                        *full_lane.get_or_insert(point.lane) == point.lane,
                        "Mixed full-change lanes"
                    );
                }
            }
            received += 1;
        }
        if let Some(lane) = full_lane {
            batches[lane].record(Boundary {
                version: frame.version,
                start_ns: frame.start,
                end_ns: frame.committed,
            });
        }
    }
    let expected = 2 * client.points + 104 + width;
    ensure!(
        received == expected
            && positions.values().all(|point| point.phase == Phase::Done)
            && previous.len() == client.channels.len(),
        "Missing, repeated or incomplete event sequence"
    );
    let mut times = json!({});
    for (i, wave) in issued.into_iter().enumerate() {
        ensure!(
            wave.len() == [1, 100, client.points, 1, 1, 1][i],
            "Missing registered wave"
        );
        times[source::WAVES[i].to_string()] = quantiles(wave);
    }
    let initial = timelines
        .iter()
        .map(|station| station.issued[2].begin)
        .min()
        .context("No event start")?;
    let mut boundaries = Vec::with_capacity(timelines.len());
    for (i, source) in timelines.iter().enumerate() {
        let issue = source.issued[2];
        let first = batches[i].first.context("No full-change start")?.start_ns;
        let last = batches[i].last.context("No full-change end")?.end_ns;
        ensure!(
            issue.begin <= first && first <= last && issue.applied <= last,
            "Full change outside station {i} lifetime"
        );
        let sampled = match &source.sampling {
            Some(schedule) => {
                let at = schedule
                    .full_change_sample()
                    .context("Missing OPC UA sampling witness")?;
                ensure!(
                    issue.applied <= at && at <= first,
                    "First host commit predates actual server sampling in lane {i}"
                );
                Some(at)
            }
            None => None,
        };
        let (inbound, relay) = if client.protocol == Family::Iec61850 {
            let frame = bounded_bytes(
                &dir.join(format!("station-{i}-0.first")),
                16 + u64::from(u16::MAX),
            )?;
            let arrival = Arrival::verify(&frame, i, width / 250, issue.applied, first)
                .with_context(|| format!("Station {i} first TPKT"))?;
            ensure!(
                client.bursts[2]
                    .2
                    .checked_sub(arrival.frame_complete_ns)
                    .is_some_and(|held| held >= 3_200_000_000),
                "Incomplete settlement after first report in lane {i}"
            );
            let transfer = relay::inspect(
                dir,
                i,
                client.channels[i].port,
                width,
                Wave {
                    recording: client.channels[i].activated_ns..=client.sealed_ns,
                    dispatched: client.bursts[2].1,
                    start: issue.applied,
                    end: client.bursts[2].2,
                    health: &source.health,
                },
                first..=last,
                &frame,
            )
            .with_context(|| format!("Station {i} downstream transfer"))?;
            (Some(arrival), Some(transfer))
        } else {
            (None, None)
        };
        boundaries.push(
            json!({"lane":i,"issued_ns":issue.begin,"applied_ns":issue.applied,"first_report":inbound,
            "relay":relay,
            "sampled_ns":sampled,"first_commit_start_ns":first,"last_commit_ns":last,
            "full_change_batches":batches[i]}),
        );
    }
    let final_burst = batches
        .iter()
        .filter_map(|lane| lane.last.map(|last| last.end_ns))
        .max()
        .context("No event completion")?;
    let final_lanes = batches
        .iter()
        .enumerate()
        .filter(|(_, lane)| lane.last.is_some_and(|last| last.end_ns == final_burst))
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    ensure!(final_burst > initial, "Invalid event service span");
    let span = final_burst - initial;
    let observations = json!({
        "events":received,"initial":client.points,"restored":width,
        "commits":latencies.len(),"host_commit_ns":quantiles(latencies),
        "issue_to_commit_ns":times,"full_change_span_ns":span,"full_change_stations":boundaries,
        "full_change_last_lanes":final_lanes,
        "full_change_samples_per_active_second":client.points as f64*1e9/(span as f64),
        "trace_sha256":digest(&trace)?,"coordinates_sha256":digest(&catalog)?
    });
    Ok(EventTiming {
        full_change_ns: span,
        observations,
    })
}

#[cfg(test)]
mod tests {
    use super::{super::source::Issue, *};
    use serde_json::Value;

    fn sample(value: u32, quality: u8) -> Observation {
        Observation {
            device: 1,
            point: 7,
            value,
            attributes: [5, quality, 1, 0],
        }
    }

    #[test]
    fn overlapping_batches_do_not_create_idle_time_or_shorten_the_measured_span() {
        let mut batches = Batches::default();
        for (version, start_ns, end_ns) in [(1, 8, 30), (2, 10, 20), (4, 39, 40), (7, 41, 42)] {
            batches.record(Boundary {
                version,
                start_ns,
                end_ns,
            });
        }
        assert_eq!(batches.count, 4);
        assert_eq!(batches.first.map(|item| item.start_ns), Some(8));
        assert_eq!(batches.last.map(|item| item.end_ns), Some(42));
        assert_eq!(batches.overlapping, 1);
        assert_eq!(batches.longest_idle_ns, Some(9));
        assert_eq!(batches.idle_between_versions, Some([1, 4]));
    }

    #[test]
    fn same_value_needs_the_exact_quality_phase_and_clock_before_recovery() -> AnyhowResult<()> {
        let timing = Timeline {
            health: Vec::new(),
            issued: [20, 30, 40, 50, 60, 70].map(|begin| Issue {
                requested: begin,
                begin,
                applied: begin,
            }),
            sampling: None,
            before: 10,
            after: 80,
            report: Value::Null,
        };
        let mut point = Point {
            lane: 0,
            offset: 0,
            phase: Phase::Initial,
        };
        for (value, instant) in [(1, 5), (2, 21), (3, 31), (4, 40)] {
            point.accept(sample(value, 1), instant, Family::Iec61850, &timing)?;
        }
        assert!(point
            .accept(sample(4, 1), 50, Family::Iec61850, &timing)
            .is_err());
        assert!(point
            .accept(sample(4, 2), 49, Family::Iec61850, &timing)
            .is_err());
        assert!(point
            .accept(sample(4, 2), 60, Family::Iec61850, &timing)
            .is_err());
        point.accept(sample(4, 2), 51, Family::Iec61850, &timing)?;
        point.accept(sample(4, 1), 62, Family::Iec61850, &timing)?;
        point.accept(sample(5, 1), 72, Family::Iec61850, &timing)?;
        assert_ne!(point.phase, Phase::Done);
        assert!(point
            .accept(sample(10_000_001, 1), 90, Family::Iec61850, &timing)
            .is_err());
        assert!(point
            .accept(sample(100_000_001, 1), 80, Family::Iec61850, &timing)
            .is_err());
        point.accept(sample(100_000_001, 1), 83, Family::Iec61850, &timing)?;
        assert_eq!(point.phase, Phase::Done);
        assert!(point
            .accept(sample(100_000_001, 1), 85, Family::Iec61850, &timing)
            .is_err());
        Ok(())
    }
}
