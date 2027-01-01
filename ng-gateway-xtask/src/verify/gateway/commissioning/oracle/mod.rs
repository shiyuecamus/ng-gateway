//! Independent IEC 104 and Modbus source-to-commit reconciliation, including the warmup.
//! Repeated, stale and late values never replace absent point/round pairs.

use polling::Outside;
use timeline::{Ack, Commits, Issue};
mod controls;
mod cutover;
mod polling;
mod timeline;
use self::{controls::Controls, cutover::Extension};
use super::{
    super::queues::commissioning,
    delivery::Acks,
    trace::{Commit, Observation, Trace},
    Coordinate, Mode, CHANNELS, WIDTH,
};
use crate::verify::{
    abi::digest,
    evidence::{bounded_bytes, read_json},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    array,
    collections::{HashMap, HashSet},
    path::Path,
    str,
};

const SERIES: usize = 50;
const FRAME: usize = 15 + 3 * SERIES;
const WIRE: usize = 10 + FRAME;
const MODULUS: u32 = 32_749;
const TOTAL: usize = 2_500_000;
const MS: u64 = 1_000_000;

#[derive(Debug, Clone, Copy)]
struct Position {
    lane: usize,
    station: usize,
    offset: usize,
}

impl Position {
    fn index(self, config: Coordinate) -> usize {
        (self.lane * config.devices + self.station) * WIDTH + self.offset
    }

    fn base(self) -> u32 {
        (self.lane * 10007 + self.station * WIDTH + self.offset) as u32
    }
}

struct Directory {
    positions: HashMap<(i32, i32, i32), Position>,
}

impl Directory {
    fn read(bytes: &[u8], ports: &[u16; CHANNELS], config: Coordinate) -> AnyhowResult<Self> {
        let points = config.points();
        let mut positions = HashMap::with_capacity(points);
        let mut visited = vec![false; points];
        let mut ids = HashSet::with_capacity(points);
        let mut channels = HashMap::new();
        let mut devices = HashMap::new();
        let mut lines = str::from_utf8(bytes)?.lines();
        for _ in 0..points {
            let mut row = lines
                .next()
                .context("Truncated installed points")?
                .split('\t');
            let mut field = || {
                row.next()
                    .and_then(|s| s.parse::<i32>().ok())
                    .filter(|v| *v > 0)
                    .context("Invalid installed coordinate")
            };
            let key = (field()?, field()?, field()?);
            let port = u16::try_from(field()?)?;
            let lane = ports
                .iter()
                .position(|p| *p == port)
                .context("Unknown station port")?;
            let (station, ioa) = if lane < config.events {
                (usize::try_from(field()? - 100)?, usize::try_from(field()?)?)
            } else {
                let unit = usize::try_from(field()? - 1)?;
                let address = row.next().context("Missing register")?.parse::<u16>()?;
                (unit, usize::from(address) + 1)
            };
            ensure!(
                station < config.devices && (1..=WIDTH).contains(&ioa),
                "Wrong station coordinate"
            );
            let point = Position {
                lane,
                station,
                offset: ioa - 1,
            };
            let index = point.index(config);
            ensure!(
                !visited[index]
                    && ids.insert(key.2)
                    && *channels.entry(key.0).or_insert(lane) == lane
                    && *devices.entry(key.1).or_insert((lane, station)) == (lane, station)
                    && row
                        .next()
                        .is_some_and(|s| s == format!("p_{lane}_{station}_{ioa}"))
                    && row.next().is_some_and(|s| s == format!("C_{lane}"))
                    && row
                        .next()
                        .is_some_and(|s| s == format!("RTU_{lane}_{station}"))
                    && row.next().is_none(),
                "Installed identity mismatch at {index}"
            );
            visited[index] = true;
            positions.insert(key, point);
        }
        ensure!(
            lines.next().is_none()
                && channels.len() == CHANNELS
                && devices.len() == config.devices * CHANNELS,
            "Unexpected topology"
        );
        Ok(Self { positions })
    }
}

fn word(raw: &[u8]) -> AnyhowResult<u16> {
    Ok(u16::from_le_bytes(raw.try_into()?))
}

fn time(raw: &[u8]) -> AnyhowResult<u64> {
    Ok(u64::from_le_bytes(raw.try_into()?))
}

struct Source {
    schedule: u64,
    issues: Vec<Issue>,
    acks: Vec<Option<Ack>>,
    sent: Vec<u64>,
    phase: Vec<u64>,
    outside: Vec<Outside>,
    wire_bytes: usize,
    timing: Value,
}

impl Source {
    fn new(config: Coordinate, origin: u64) -> Self {
        Self {
            schedule: origin,
            issues: Vec::new(),
            acks: Vec::new(),
            phase: vec![0; config.points() / SERIES],
            outside: (0..config.points() / polling::WORDS)
                .map(|_| Outside::default())
                .collect(),
            sent: vec![0; TOTAL / SERIES],
            wire_bytes: 0,
            timing: json!({}),
        }
    }

    fn read(
        config: Coordinate,
        origin: u64,
        wire: &[u8],
        log: &str,
        controls: &mut Controls,
    ) -> AnyhowResult<Self> {
        let expected = TOTAL / SERIES / CHANNELS * config.events * WIRE;
        ensure!(
            config.events > 0 && wire.len() == expected,
            "Expected {} wire bytes, got {}",
            expected,
            wire.len()
        );
        let period = config.period_ms * MS;
        let rounds = 25_000 / config.period_ms;
        let mut ready = false;
        let mut summary = vec![false; config.events];
        let mut connected = vec![false; config.events];
        let mut physical = Vec::new();
        let mut issue_delay = Vec::new();
        for line in log.lines() {
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            match fields.as_slice() {
                ["ready"] if !ready => ready = true,
                ["active", c, "1"] if ready => {
                    let lane = connected
                        .get_mut(c.parse::<usize>()?)
                        .context("Extra connection")?;
                    ensure!(!*lane, "Duplicate association");
                    *lane = true;
                }
                ["round", number, start, end] if connected.iter().all(|v| *v) => {
                    let turn = number.parse::<u64>()?;
                    ensure!(
                        turn == physical.len() as u64 && turn < rounds,
                        "Unexpected round order"
                    );
                    let due = origin + turn * period;
                    let at = start.parse::<u64>()?;
                    let until = end.parse::<u64>()?;
                    ensure!(
                        due <= at && at <= until && until < due + period,
                        "Source missed a round"
                    );
                    physical.push(Issue {
                        start: at,
                        end: until,
                    });
                    issue_delay.push(at - due);
                }
                ["station", c, "1", "1", commands, sent] if physical.len() == rounds as usize => {
                    let expected = if *c == "0" { controls.count() } else { 0 };
                    ensure!(
                        commands.parse::<usize>()? == expected,
                        "Unregistered request on station {c}"
                    );
                    let station = summary
                        .get_mut(c.parse::<usize>()?)
                        .context("Unknown station")?;
                    ensure!(
                        !*station && sent.parse::<usize>()? == TOTAL / SERIES / CHANNELS,
                        "Incorrect station volume"
                    );
                    *station = true;
                }
                _ => anyhow::bail!("Unexpected independent station lifecycle: {line}"),
            }
        }
        ensure!(
            summary.into_iter().all(|v| v) && physical.len() == rounds as usize,
            "Incomplete station termination"
        );
        let mut source = Self::new(config, origin);
        let sent = &mut source.sent;
        let mut counts = [0; CHANNELS];
        let mut times = Vec::with_capacity(sent.len());
        for raw in wire.as_chunks::<WIRE>().0 {
            let at = time(&raw[..8])?;
            let lane = usize::from(raw[8]);
            ensure!(
                lane < config.events && usize::from(raw[9]) == FRAME,
                "Malformed wire station"
            );
            let apdu = &raw[10..];
            let seq = counts[lane];
            counts[lane] += 1;
            let (tx, rx) = if lane == 0 {
                controls.data(seq, at)?
            } else {
                (seq, 0)
            };
            ensure!(
                apdu[0] == 0x68
                    && apdu[1] as usize + 2 == FRAME
                    && usize::from(word(&apdu[2..4])?) == tx * 2
                    && usize::from(word(&apdu[4..6])?) == rx * 2
                    && apdu[6..10] == [11, 0x80 | 50, 3, 0]
                    && apdu[14] == 0,
                "Wrong link sequence, type, VSQ or cause at {lane}/{seq}"
            );
            let row = seq * SERIES;
            let turn = row / (config.devices * WIDTH);
            let station = (row / WIDTH) % config.devices;
            let offset = row % WIDTH;
            ensure!(
                usize::from(word(&apdu[10..12])?) == 100 + station
                    && usize::from(word(&apdu[12..14])?) == 1 + offset,
                "Wire CA or IOA mismatch"
            );
            let issued = physical.get(turn).context("Extra source turn")?.start;
            let due = origin + turn as u64 * period;
            let deadline = due + period;
            ensure!(
                at >= issued && at < deadline,
                "Station {lane} missed wire deadline on round {turn} device {station} offset {offset}, scheduled={due}, source={issued}, emitted={at}, deadline={deadline} ns"
            );
            for (n, value) in apdu[15..].as_chunks::<3>().0.iter().enumerate() {
                let coordinate = Position {
                    lane,
                    station,
                    offset: offset + n,
                };
                let expected = (coordinate.base() + turn as u32 * 127) % MODULUS;
                ensure!(
                    u32::from(word(&value[..2])?) == expected && value[2] == 0,
                    "Wrong independently emitted value or QDS"
                );
            }
            let position = Position {
                lane,
                station,
                offset,
            };
            let index = (turn * config.points() + position.index(config)) / SERIES;
            ensure!(sent[index] == 0, "Duplicate raw station event");
            sent[index] = at;
            times.push(at - issued);
        }
        controls.finish()?;
        let width = config.points() / SERIES;
        let active = width / CHANNELS * config.events;
        ensure!(
            sent.chunks_exact(width)
                .all(|row| row[..active].iter().all(|at| *at != 0)),
            "Missing wire frame"
        );
        source.wire_bytes = wire.len() / WIRE * FRAME;
        source.issues = physical;
        source.timing = json!({"scheduled_to_issue_ns":quantiles(issue_delay),"issue_to_wire_ns":quantiles(times),
            "spontaneous_channels":config.events,"iec104_apdu_bytes":source.wire_bytes});
        Ok(source)
    }
}

pub(super) fn quantiles(mut items: Vec<u64>) -> Value {
    if items.is_empty() {
        return Value::Null;
    }
    items.sort_unstable();
    let pick = |p: usize| items[(items.len() * p).div_ceil(100) - 1];
    json!({"n":items.len(),"p50":pick(50),"p95":pick(95),"p99":pick(99),"max":pick(100)})
}

#[derive(Default)]
struct Lane {
    generation: Option<u64>,
    after: Option<u64>,
    transition: Option<u64>,
    version: u64,
    observed: usize,
    pre_schedule: usize,
    drain: usize,
    wrong: usize,
    duplicate: usize,
    late: usize,
    out_of_order: usize,
    warm: usize,
    steady: usize,
    receipt: Vec<u64>,
    commit: Vec<u64>,
    cycle: Vec<u64>,
}

impl Lane {
    /// Distinguish channel-version progression, topology generation and the
    /// native association count checked by the independent station.
    fn commit(
        &mut self,
        delta: Option<Extension>,
        channel: i32,
        generation: u64,
        version: u64,
        entered: u64,
        committed: u64,
    ) -> AnyhowResult<()> {
        ensure!(version > self.version, "Repeated channel commit");
        let prior = *self.generation.get_or_insert(generation);
        let scope = delta.filter(|scope| scope.channel == channel);
        if generation == prior {
            ensure!(
                self.after.is_none(),
                "Old generation published after activation"
            );
            ensure!(
                scope.is_none_or(|scope| committed <= scope.completed),
                "Prior generation survived confirmation"
            );
        } else {
            let scope = scope.context("Unexpected topology generation")?;
            ensure!(
                entered >= scope.opening
                    && *self.after.get_or_insert(generation) == generation
                    && generation > prior,
                "Misordered or repeated read extension"
            );
            self.transition.get_or_insert(entered);
        }
        self.version = version;
        Ok(())
    }
}

/// Scheduled idle time is excluded. When phases of adjacent polling rounds
/// overlap, the shared time is included exactly once.
#[derive(Clone, Copy, Debug)]
pub(super) struct BurstRate {
    samples: u64,
    elapsed_ns: u64,
}

impl BurstRate {
    fn per_second(self) -> f64 {
        self.samples as f64 * 1e9 / self.elapsed_ns as f64
    }

    pub(super) fn retention(self, baseline: Self) -> f64 {
        self.per_second() / baseline.per_second()
    }

    pub(super) fn retained(self, baseline: Self) -> bool {
        u128::from(self.samples) * u128::from(baseline.elapsed_ns) * 100
            >= u128::from(baseline.samples) * u128::from(self.elapsed_ns) * 95
    }
}

#[derive(Default)]
struct Burst {
    stations: [Commits; CHANNELS],
    delivered: usize,
    minimum_slack: Option<u64>,
    completed: u64,
}

struct Service {
    rate: Option<BurstRate>,
    facts: Value,
}

impl Service {
    fn measure(config: Coordinate, source: &Source, deliveries: &[Burst]) -> AnyhowResult<Self> {
        let points = config.points();
        let period = config.period_ms * MS;
        let warmup = 5000 / config.period_ms;
        let mut durations = Vec::with_capacity(deliveries.len());
        let mut source_spans = Vec::with_capacity(deliveries.len());
        let mut tails = Vec::with_capacity(deliveries.len());
        let mut slack = Vec::with_capacity(deliveries.len());
        let mut elapsed_ns = 0;
        let mut previous_end = 0;
        let mut overlap_ns = 0;
        for (n, burst) in deliveries.iter().enumerate() {
            if burst.delivered != points {
                continue;
            }
            let turn = n + warmup as usize;
            let frames = &source.sent[turn * points / SERIES..(turn + 1) * points / SERIES];
            let first = *frames.iter().min().context("Missing opening frame")?;
            let last = *frames.iter().max().context("Missing closing frame")?;
            let release = source.schedule + turn as u64 * period;
            let deadline = release + period;
            let margin = if config.events == CHANNELS {
                ensure!(
                    first >= release && burst.completed < deadline,
                    "Overlapping or invalid cadence interval"
                );
                deadline - burst.completed
            } else {
                ensure!(
                    first >= release - period / 2 && burst.completed < deadline + period,
                    "Invalid staggered polling interval"
                );
                burst
                    .minimum_slack
                    .filter(|v| *v > 0)
                    .context("No per-point polling margin")?
            };
            ensure!(
                burst.completed >= last && burst.completed > first,
                "Impossible completion time"
            );
            source_spans.push(last - first);
            durations.push(burst.completed - first);
            tails.push(burst.completed - last);
            slack.push(margin);
            let overlap = previous_end.min(burst.completed).saturating_sub(first);
            overlap_ns += overlap;
            elapsed_ns += burst.completed - first - overlap;
            previous_end = previous_end.max(burst.completed);
        }
        let complete = durations.len();
        let rate = (complete == deliveries.len() && complete > 0).then_some(BurstRate {
            samples: (points * complete) as u64,
            elapsed_ns,
        });
        let minimum_slack = slack.iter().min().copied();
        Ok(Self {
            rate,
            facts: json!({
                "complete_rounds":complete, "expected_rounds":deliveries.len(),
                "complete_rounds_total_ns":elapsed_ns,"overlap_ns":overlap_ns,
                "complete_round_samples_per_active_second":rate.map(BurstRate::per_second),
                "first_wire_to_last_wire_ns":quantiles(source_spans),
                "first_wire_to_last_commit_ns":quantiles(durations),
                "last_wire_to_last_commit_ns":quantiles(tails),
                "deadline_margin_ns":quantiles(slack), "minimum_deadline_margin_ns":minimum_slack,
            }),
        })
    }
}

/// The single subscribed device's exact sample origins, retained only
/// while reconciling a supervised benchmark on the checker.
#[derive(Default, Clone, Copy)]
pub(super) struct Sample {
    pub point: i32,
    pub device: i32,
    pub committed: u64,
    pub wire: u64,
}

pub(super) struct Measurement {
    pub subscribed: Vec<Sample>,
    pub broker: Option<Acks>,
    pub rate: Option<BurstRate>,
    pub valid: bool,
    pub points: u64,
    pub commit_p99: u64,
    pub facts: Value,
}

fn published(
    config: Coordinate,
    source: &Source,
    directory: &Directory,
    host: &[u8],
    delta: Option<Extension>,
) -> AnyhowResult<Measurement> {
    let mut trace = Trace::new(host, config.points() / CHANNELS)?;
    let mut lanes: [Lane; CHANNELS] = array::from_fn(|_| Lane::default());
    let mut present = vec![false; TOTAL];
    let mut outside = vec![(0usize, 0usize); config.points()];
    let mut last = vec![(0usize, 0u64); config.points()];
    let mut code = vec![None; MODULUS as usize];
    let period = config.period_ms * MS;
    let warmup = 5000 / config.period_ms;
    let mut throughput = 0;
    let mut subscribed = vec![Sample::default(); WIDTH * (25_000 / config.period_ms) as usize];
    let mut steady: Vec<Burst> = (0..20_000 / config.period_ms)
        .map(|_| Burst::default())
        .collect();
    let mut slack = Vec::new();
    for turn in 0..25000 / config.period_ms {
        code[(turn * 127 % u64::from(MODULUS)) as usize] = Some(turn as usize);
    }
    while let Some(Commit {
        channel,
        generation,
        version,
        start,
        committed,
        samples,
    }) = trace.read()?
    {
        let mut lane_index = None;
        for raw in samples {
            let Observation {
                device,
                point,
                value,
                attributes,
            } = Observation::try_from(raw)?;
            let position = *directory
                .positions
                .get(&(channel, device, point))
                .context("Unknown committed point, device or channel")?;
            let lane = &mut lanes[position.lane];
            if lane_index.is_none() {
                lane.commit(delta, channel, generation, version, start, committed)?;
                lane_index = Some(position.lane);
            }
            ensure!(lane_index == Some(position.lane), "Mixed station commit");
            let original = position.index(config);
            let polled = position.lane >= config.events;
            let quality = if polled { [4, 0, 1, 0] } else { [3, 1, 1, 0] };
            if polled && value == u32::from(u16::MAX) && attributes == quality {
                let (before, after) = &mut outside[original];
                let index = if last[original].0 == 0 {
                    lane.pre_schedule += 1;
                    before
                } else {
                    lane.drain += 1;
                    after
                };
                source.outside[original / polling::WORDS].check(
                    *index,
                    last[original].0,
                    TOTAL / config.points(),
                    start,
                )?;
                *index += 1;
                continue;
            }
            lane.observed += 1;
            if attributes != quality || value >= MODULUS {
                lane.wrong += 1;
                continue;
            }
            let delta = (value + MODULUS - position.base() % MODULUS) % MODULUS;
            let Some(turn) = code[delta as usize] else {
                lane.wrong += 1;
                continue;
            };
            let key = turn * config.points() + original;
            let wire = source.sent[key / SERIES];
            if present[key] {
                lane.duplicate += 1;
                continue;
            }
            if start < wire {
                lane.wrong += 1;
                continue;
            }
            present[key] = true;
            if position.lane == 0 && position.station == 0 {
                subscribed[turn * WIDTH + position.offset] = Sample {
                    point,
                    device,
                    committed,
                    wire,
                };
            }
            let (next, prior) = last[original];
            if next > turn || prior > committed {
                lane.out_of_order += 1;
            }
            last[original] = (turn + 1, committed);
            let due =
                source.schedule + source.phase[original / SERIES] + (turn as u64 + 1) * period;
            if committed >= due {
                lane.late += 1;
                continue;
            }
            if turn < warmup as usize {
                lane.warm += 1;
                continue;
            }
            if next == turn && prior != 0 {
                lane.cycle.push(committed.saturating_sub(prior));
            }
            let burst = &mut steady[turn - warmup as usize];
            if !polled {
                burst.stations[position.lane].observe(wire, start, committed);
            }
            burst.delivered += 1;
            burst.minimum_slack = Some(
                burst
                    .minimum_slack
                    .map_or(due - committed, |m| m.min(due - committed)),
            );
            burst.completed = burst.completed.max(committed);
            lane.steady += 1;
            throughput += 1;
            lane.receipt.push(committed - wire);
            lane.commit.push(committed - start);
            slack.push(due - committed);
        }
    }
    let mut uncommitted_drain = 0;
    for (position, &(before, after)) in outside.iter().enumerate() {
        let (expected, drain) = source.outside[position / polling::WORDS].counts();
        ensure!(
            before == expected && after <= drain,
            "Missing pre-schedule receipt or excess drain sample"
        );
        // Shutdown may cancel a scan after the server has sent its final
        // sentinel. It is never attributed to an in-window measurement.
        uncommitted_drain += drain - after;
    }
    let missing = present.iter().filter(|v| !**v).count();
    let service = Service::measure(config, source, &steady)?;
    let mut valid = missing == 0 && throughput == 2_000_000 && service.rate.is_some();
    let all_commit = quantiles(
        lanes
            .iter()
            .flat_map(|lane| lane.commit.iter().copied())
            .collect(),
    );
    let commit_p99 = all_commit["p99"].as_u64().unwrap_or_default();
    if delta.is_some() {
        let initial = lanes
            .iter()
            .filter_map(|lane| lane.generation)
            .collect::<HashSet<_>>();
        let next = initial.iter().max().and_then(|v| v.checked_add(1));
        ensure!(
            initial.len() == CHANNELS
                && next.is_some()
                && lanes[0].after == next
                && lanes[1..].iter().all(|lane| lane.after.is_none()),
            "Missing or misbound activation change"
        );
    }
    let mut channels = Vec::new();
    for (index, lane) in lanes.into_iter().enumerate() {
        valid &= lane.warm == 50_000
            && lane.steady == 200_000
            && lane.observed == 250_000
            && lane.out_of_order == 0
            && lane.wrong == 0
            && lane.duplicate == 0
            && lane.late == 0;
        let protocol = if index < config.events {
            "iec104"
        } else {
            "modbus"
        };
        channels.push(json!({"index":index,"protocol":protocol,"pre_schedule":lane.pre_schedule,"drain":lane.drain,
            "initial_generation":lane.generation,"extension_generation":lane.after,
            "extension_first_commit_entered_ns":lane.transition,"observed":lane.observed,"warmup":lane.warm,"steady":lane.steady,
            "wrong":lane.wrong,"duplicate":lane.duplicate,"late":lane.late,"out_of_order":lane.out_of_order,
            "wire_to_commit_ns":quantiles(lane.receipt),"commit_ns":quantiles(lane.commit),"interval_ns":quantiles(lane.cycle)}));
    }
    Ok(Measurement {
        subscribed,
        broker: None,
        rate: service.rate,
        valid,
        points: throughput,
        commit_p99,
        facts: json!({"channels":channels,"missing":missing,
        "schedule":source.timing,"application_wire_bytes":source.wire_bytes,"burst_service":service.facts,
        "station_rounds":source.station_rounds(config, &steady)?,
        "uncommitted_drain_words":uncommitted_drain,
        "steady_samples_per_wall_second":throughput as f64 / 20.0,"steady_commit_ns":all_commit,"slack_ns":quantiles(slack)}),
    })
}

pub(super) fn verify(
    dir: &Path,
    config: Coordinate,
    ports: &[u16; CHANNELS],
    mode: Mode,
    control_profile: bool,
) -> AnyhowResult<Measurement> {
    let status = bounded_bytes(&dir.join("host-observation.status"), 64)?;
    ensure!(status == b"complete\n", "Measurement did not finish");
    let mut timed: Value = read_json(&dir.join("client.stdout"))?;
    let origin = timed["origin_ns"]
        .as_u64()
        .filter(|n| *n > 0 && *n < u64::MAX - 30_000_000_000)
        .context("Missing schedule clock")?;
    ensure!(
        bounded_bytes(&dir.join("cadence-start"), 64)? == format!("{origin}\n").as_bytes(),
        "Altered origin"
    );
    let before = bounded_bytes(&dir.join("coordinates.tsv"), 16 * 1024 * 1024)?;
    let directory = Directory::read(&before, ports, config)?;
    let delta = Extension::read(dir, mode, &timed, origin, &directory)?;
    let after = bounded_bytes(&dir.join("coordinates-after.tsv"), 16 * 1024 * 1024)?;
    let extra = after
        .strip_prefix(before.as_slice())
        .context("Existing installed coordinates changed")?;
    let expected = if let Some(change) = delta {
        format!(
            "{}\t{}\t{}\t{}\t100\t1001\tp_0_0_1001\tC_0\tRTU_0_0\n",
            change.channel, change.device, change.point, ports[0]
        )
    } else {
        String::new()
    };
    ensure!(
        extra == expected.as_bytes(),
        "Unexpected post-run coordinate set"
    );
    ensure!(
        timed["writable"].is_i64() == control_profile && (mode != Mode::Control || control_profile),
        "Commissioned control scope changed"
    );
    let mut hashes = json!({
        "coordinates":digest(&dir.join("coordinates.tsv"))?,
        "coordinates_after":digest(&dir.join("coordinates-after.tsv"))?,
        "host":digest(&dir.join("host.bin"))?,
        "client":digest(&dir.join("client.stdout"))?,
    });
    if delta.is_some() {
        hashes["request"] = json!(digest(&dir.join("requested-change.json"))?);
    }
    let (mut source, control) = if config.events > 0 {
        let frames = bounded_bytes(&dir.join("station.bin"), 16 * 1024 * 1024)?;
        let log = bounded_bytes(&dir.join("station.stdout"), 128 * 1024)?;
        let commands = bounded_bytes(&dir.join("commands.bin"), 32 * 1024)?;
        let mut controls = Controls::read(config, mode, &timed, &directory, &commands)?;
        let mut source = Source::read(
            config,
            origin,
            &frames,
            str::from_utf8(&log)?,
            &mut controls,
        )?;
        let link = dir.join("station-ack.bin");
        source.supervisory(
            config,
            &bounded_bytes(&link, 35 * 50_000)?,
            controls.count(),
        )?;
        hashes["supervisory"] = json!(digest(&link)?);
        hashes["commands"] = json!(digest(&dir.join("commands.bin"))?);
        hashes["station"] = json!(digest(&dir.join("station.bin"))?);
        hashes["traffic"] = json!(digest(&dir.join("station.stdout"))?);
        (source, controls.facts)
    } else {
        ensure!(
            !control_profile && timed["controls"].is_null(),
            "Unexpected control workload"
        );
        (Source::new(config, origin), Value::Null)
    };
    if config.events < CHANNELS {
        let wire = bounded_bytes(&dir.join("poll.bin"), 16 * 1024 * 1024)?;
        let log = bounded_bytes(&dir.join("poll.stdout"), 4096)?;
        source.polling(config, &wire, str::from_utf8(&log)?)?;
        hashes["modbus"] = json!(digest(&dir.join("poll.bin"))?);
        hashes["calibration"] = json!(digest(&dir.join("poll-phases"))?);
        hashes["poll_lifecycle"] = json!(digest(&dir.join("poll.stdout"))?);
    }
    let trace = bounded_bytes(&dir.join("host.bin"), 64 * 1024 * 1024)?;
    let mut output = published(config, &source, &directory, &trace, delta)?;
    let cutoff = origin
        + if config.events < CHANNELS {
            26_000 * MS
        } else {
            25_000 * MS
        };
    commissioning::verify(&timed, origin, cutoff).context("Unverified queue or resource owner")?;
    output.facts["control"] = control;
    output.facts["input_sha256"] = hashes;
    if mode == Mode::Polling {
        output.facts["operator_reads"] =
            polling::check_pages(timed["interaction"].take(), origin, &directory)?;
    }
    output.facts["client"] = timed;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(dst: &mut Vec<u8>, version: u64, at: u64, value: u32, flags: [u8; 4]) {
        dst.extend(1u32.to_le_bytes());
        dst.extend(3i32.to_le_bytes());
        dst.extend(1u64.to_le_bytes());
        dst.extend(version.to_le_bytes());
        dst.extend((at - 1).to_le_bytes());
        dst.extend(at.to_le_bytes());
        dst.extend(7i32.to_le_bytes());
        dst.extend(11i32.to_le_bytes());
        dst.extend(value.to_le_bytes());
        dst.extend(flags);
    }

    #[test]
    fn warmup_duplicates_late_quality_and_replay_never_supply_missing_samples() -> AnyhowResult<()>
    {
        let config = Coordinate {
            events: CHANNELS,
            devices: 1,
            period_ms: 100,
        };
        let book = Directory {
            positions: HashMap::from([(
                (3, 7, 11),
                Position {
                    lane: 0,
                    station: 0,
                    offset: 0,
                },
            )]),
        };
        let origin = 1_000_000_000;
        let send = (0..TOTAL / SERIES)
            .map(|i| origin + (i as u64 / 200) * 100 * MS)
            .collect();
        let source = Source {
            schedule: origin,
            sent: send,
            ..Source::new(config, 0)
        };
        let flags = [3, 1, 1, 0];
        let mut bytes = b"NGCOM001".to_vec();
        put(&mut bytes, 1, origin + 4999 * MS, 49 * 127, flags);
        put(&mut bytes, 2, origin + 5001 * MS, 50 * 127, flags);
        put(&mut bytes, 3, origin + 5002 * MS, 50 * 127, flags);
        put(&mut bytes, 4, origin + 5200 * MS, 51 * 127, flags);
        put(&mut bytes, 5, origin + 5201 * MS, 52 * 127, [3, 3, 1, 0]);
        put(&mut bytes, 6, origin + 5202 * MS, 52 * 127 + 1, flags);
        let result = published(config, &source, &book, &bytes, None)?;
        ensure!(!result.valid && result.points == 1);
        let channel = &result.facts["channels"][0];
        assert_eq!(channel["warmup"], 1);
        assert_eq!(channel["duplicate"], 1);
        assert_eq!(channel["wrong"], 2);
        assert_eq!(channel["late"], 1);
        assert_eq!(result.facts["missing"], TOTAL - 3);
        put(&mut bytes, 6, origin + 5301 * MS, 53 * 127, flags);
        assert!(published(config, &source, &book, &bytes, None).is_err());
        bytes.truncate(bytes.len() - 1);
        assert!(published(config, &source, &book, &bytes, None).is_err());
        Ok(())
    }

    #[test]
    fn unknown_register_quality_is_not_a_good_value_and_phase_is_not_global() -> AnyhowResult<()> {
        let config = Coordinate {
            events: 0,
            devices: 1,
            period_ms: 100,
        };
        let origin = 1_000_000_000;
        let mut source = Source::new(config, origin);
        source.phase[0] = 70 * MS;
        let mut bytes = b"NGCOM001".to_vec();
        let directory = Directory {
            positions: HashMap::from([(
                (3, 7, 11),
                Position {
                    lane: 0,
                    station: 0,
                    offset: 0,
                },
            )]),
        };
        for n in 50..=52 {
            source.sent[n * config.points() / SERIES] = origin + (n as u64 * 100 + 70) * MS;
        }
        put(&mut bytes, 1, origin + 5110 * MS, 50 * 127, [4, 0, 1, 0]);
        put(&mut bytes, 2, origin + 5210 * MS, 51 * 127, [4, 1, 1, 0]);
        put(&mut bytes, 3, origin + 5370 * MS, 52 * 127, [4, 0, 1, 0]);
        let result = published(config, &source, &directory, &bytes, None)?;
        assert!(!result.valid);
        assert_eq!(result.points, 1);
        assert_eq!(result.facts["channels"][0]["late"], 1);
        assert_eq!(result.facts["channels"][0]["wrong"], 1);
        put(&mut bytes, 4, origin + 5380 * MS, 65535, [4, 0, 1, 0]);
        assert!(published(config, &source, &directory, &bytes, None).is_err());
        Ok(())
    }

    #[test]
    fn equal_counts_with_longer_burst_duration_do_not_certify_retained_throughput(
    ) -> AnyhowResult<()> {
        let config = Coordinate {
            events: CHANNELS,
            devices: 1,
            period_ms: 100,
        };
        let base = 1_000_000_000;
        let frames = config.points() / SERIES;
        let mut source = Source {
            schedule: base,
            sent: vec![0; frames * 52],
            ..Source::new(config, 0)
        };
        for (index, sample) in source.sent.iter_mut().enumerate() {
            *sample = base + (index / frames) as u64 * 100 * MS + (index % frames) as u64;
        }
        let deliver = |n: u64, latency| Burst {
            delivered: config.points(),
            minimum_slack: None,
            completed: base + (50 + n) * 100 * MS + latency,
            ..Burst::default()
        };
        let baseline =
            Service::measure(config, &source, &[deliver(0, 19 * MS), deliver(1, 19 * MS)])?;
        let rate = baseline.rate.context("No baseline rate")?;
        assert_eq!(baseline.facts["minimum_deadline_margin_ns"], 81 * MS);
        let edge = Service::measure(config, &source, &[deliver(0, 20 * MS), deliver(1, 20 * MS)])?;
        assert!(edge.rate.context("No edge rate")?.retained(rate));
        let slow = Service::measure(
            config,
            &source,
            &[deliver(0, 20 * MS), deliver(1, 20 * MS + 1)],
        )?;
        assert!(!slow.rate.context("No slow rate")?.retained(rate));
        let partial = Service::measure(config, &source, &[deliver(0, 20 * MS), Burst::default()])?;
        assert!(partial.rate.is_none());
        assert_eq!(partial.facts["complete_rounds"], 1);
        assert!(Service::measure(config, &source, &[deliver(0, 100 * MS)]).is_err());
        Ok(())
    }

    #[test]
    fn only_the_confirmed_channel_can_advance_once_across_the_publish_cutover() -> AnyhowResult<()>
    {
        let installed = Some(Extension {
            channel: 3,
            device: 11,
            point: 101,
            opening: 900,
            completed: 1200,
        });
        let mut lane = Lane::default();
        lane.commit(None, 3, 1, 1, 10, 11)?;
        assert!(lane.commit(None, 3, 2, 2, 901, 902).is_err());
        assert!(lane.commit(installed, 2, 2, 2, 901, 902).is_err());
        assert!(lane.commit(installed, 3, 2, 2, 899, 902).is_err());
        assert!(lane.commit(installed, 3, 1, 2, 1199, 1201).is_err());
        lane.commit(installed, 3, 1, 2, 1100, 1101)?;
        lane.commit(installed, 3, 11, 3, 1299, 1300)?;
        assert!(lane.commit(installed, 3, 1, 4, 1300, 1301).is_err());
        assert!(lane.commit(installed, 3, 12, 4, 1300, 1301).is_err());
        assert!(lane.commit(installed, 3, 11, 3, 1300, 1301).is_err());
        lane.commit(installed, 3, 11, 4, 1300, 1301)?;
        assert_eq!(lane.transition, Some(1299));
        Ok(())
    }

    #[test]
    fn station_cannot_omit_last_frame_or_substitute_state_for_physical_traffic() {
        let config = Coordinate {
            events: CHANNELS,
            devices: 1,
            period_ms: 100,
        };
        assert!(Source::read(config, 42, &[], "ready\n", &mut Controls::default()).is_err());
        let wrong = vec![0; TOTAL / SERIES * WIRE - 1];
        assert!(Source::read(config, 42, &wrong, "ready\n", &mut Controls::default()).is_err());
        assert!(Directory::read(
            b"1\t1\t1\t4300\t100\t1\tp_0_0_2\tC_0\tRTU_0_0\n",
            &[4300; 10],
            config
        )
        .is_err());
    }
}
