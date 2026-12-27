//! Independent checks of the full fixed-register schedule. No code in this
//! reader can open a connection or influence the serving clocks.
use super::{
    quantiles, time, Coordinate, Directory, Position, Source, CHANNELS, MODULUS, MS, SERIES, TOTAL,
    WIDTH,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;

pub(super) const WORDS: usize = 100;
const RECORD: usize = 8 + 1 + 12 + 2 + WORDS * 2;
const SLOTS: usize = WORDS / SERIES;

#[derive(Default)]
pub(super) struct Outside {
    before: Vec<u64>,
    after: Vec<u64>,
}

impl Outside {
    /// An outside-window word must have its own earlier physical request.
    /// Neither a register read during commissioning nor a drain response can
    /// substitute for the expected steady value of a point.
    pub(super) fn check(
        &self,
        index: usize,
        next: usize,
        rounds: usize,
        began: u64,
    ) -> AnyhowResult<()> {
        let requests = if next == 0 {
            &self.before
        } else {
            ensure!(
                next == rounds,
                "Sentinel inside an unfinished point schedule"
            );
            &self.after
        };
        ensure!(
            requests.get(index).is_some_and(|at| *at <= began),
            "Unbacked outside-window sample"
        );
        Ok(())
    }
    pub(super) fn counts(&self) -> (usize, usize) {
        (self.before.len(), self.after.len())
    }
}

struct Block<'a> {
    wire: u64,
    lane: usize,
    transaction: u16,
    station: usize,
    offset: usize,
    turn: Option<usize>,
    words: &'a [u8],
}

impl<'a> Block<'a> {
    fn read(raw: &'a [u8; RECORD], config: Coordinate) -> AnyhowResult<Self> {
        let wire = time(&raw[..8])?;
        let lane = usize::from(raw[8]);
        let header = &raw[9..21];
        let transaction = u16::from_be_bytes([header[0], header[1]]);
        let unit = usize::from(header[6]);
        let offset = usize::from(u16::from_be_bytes([header[8], header[9]]));
        ensure!(
            wire != 0
                && (config.events..CHANNELS).contains(&lane)
                && header[2..6] == [0, 0, 0, 6]
                && (1..=config.devices).contains(&unit)
                && header[7] == 3
                && offset < WIDTH
                && offset.is_multiple_of(WORDS)
                && header[10..] == [0, 100],
            "Unexpected TCP register request"
        );
        let turn = match (raw[21], raw[22]) {
            (u8::MAX, 0) => None,
            (index, 1) if u64::from(index) < 25_000 / config.period_ms => Some(usize::from(index)),
            _ => anyhow::bail!("Invalid polling phase"),
        };
        let words = &raw[23..];
        let station = unit - 1;
        let first = Position {
            lane,
            station,
            offset,
        };
        for (delta, word) in words.as_chunks::<2>().0.iter().enumerate() {
            let expected = turn.map_or(u32::from(u16::MAX), |n| {
                (first.base() + delta as u32 + 127 * n as u32) % MODULUS
            });
            ensure!(
                u32::from(u16::from_be_bytes(*word)) == expected,
                "Wrong register value for {lane}/{station}/{} at {turn:?}",
                offset + delta
            );
        }
        Ok(Self {
            wire,
            lane,
            transaction,
            station,
            offset,
            turn,
            words,
        })
    }
}

#[derive(Default)]
struct Clock {
    base: Option<u64>,
    next: usize,
}

impl Clock {
    fn accept(
        &mut self,
        stamp: u64,
        origin: u64,
        turn: usize,
        period: u64,
    ) -> AnyhowResult<(u64, u64)> {
        ensure!(
            stamp >= origin && self.next == turn,
            "Duplicate, missing or reordered register block"
        );
        let opening = self.base.unwrap_or(stamp);
        ensure!(
            opening - origin < period,
            "Polling started after first period"
        );
        let expected = opening + turn as u64 * period;
        let jitter = expected.abs_diff(stamp);
        ensure!(jitter < period / 2, "Ambiguous or late block phase");
        self.base = Some(opening);
        self.next += 1;
        Ok((opening - origin, jitter))
    }
}

/// Reconstruct the setup boundary from real traffic. The acquisition window
/// cannot slide in response to any value generated after calibration.
fn calibration(origin: u64, period: u64, clocks: &[Outside]) -> AnyhowResult<u64> {
    ensure!(
        origin > 1_000 * MS && !clocks.is_empty(),
        "Insufficient calibration time or input"
    );
    let mut phases = clocks
        .iter()
        .map(|readings| {
            let second = *readings
                .before
                .get(1)
                .context("No independent calibration")?;
            ensure!(
                second <= origin - 1_000 * MS,
                "Calibration overlapped measurement"
            );
            Ok(second % period)
        })
        .collect::<AnyhowResult<Vec<_>>>()?;
    phases.sort_unstable();
    let mut interval = 0;
    let mut offset = None;
    for (n, at) in phases.iter().copied().enumerate() {
        let following = phases.get(n + 1).copied().unwrap_or(phases[0] + period);
        let width = following - at;
        if width >= interval {
            interval = width;
            offset = Some((at + width / 2) % period);
        }
    }
    ensure!(
        offset == Some(origin % period),
        "Unregistered polling start phase"
    );
    Ok(interval)
}

impl Source {
    pub(super) fn polling(
        &mut self,
        config: Coordinate,
        raw: &[u8],
        log: &str,
    ) -> AnyhowResult<()> {
        let mut lines = log.lines();
        ensure!(lines.next() == Some("ready"), "Polling server did not open");
        for lane in config.events..CHANNELS {
            ensure!(
                lines
                    .next()
                    .is_some_and(|row| row == format!("channel {lane} 1")),
                "Unexpected connection count on polling lane {lane}"
            );
        }
        ensure!(lines.next().is_none(), "Unexpected polling server output");
        let (traffic, remainder) = raw.as_chunks::<RECORD>();
        ensure!(remainder.is_empty(), "Truncated Modbus trace");
        let mut transactions = [0u16; CHANNELS];
        let mut previous = 0;
        let period = config.period_ms * MS;
        let points = config.points();
        let rounds = TOTAL / points;
        let mut clocks: Vec<Clock> = (0..points / WORDS).map(|_| Clock::default()).collect();
        let mut jitter = Vec::new();
        let mut request_count = 0;
        let mut pre = 0;
        let mut drain = 0;
        for record in traffic {
            let block = Block::read(record, config)?;
            let next = &mut transactions[block.lane];
            ensure!(
                block.transaction == *next && block.wire >= previous,
                "Discontinuous transaction or timestamp on lane {}",
                block.lane
            );
            *next = next.wrapping_add(1);
            previous = block.wire;
            let origin = Position {
                lane: block.lane,
                station: block.station,
                offset: block.offset,
            }
            .index(config);
            let clock = &mut clocks[origin / WORDS];
            let Some(turn) = block.turn else {
                let outside = &mut self.outside[origin / WORDS];
                if block.wire < self.schedule && clock.next == 0 {
                    pre += 1;
                    outside.before.push(block.wire);
                } else {
                    let first = clock.base.context("Unscheduled first sample")?;
                    ensure!(
                        clock.next == rounds
                            && block.wire >= first + rounds as u64 * period - period / 2,
                        "Early drain value"
                    );
                    drain += 1;
                    outside.after.push(block.wire);
                }
                continue;
            };
            let (phase, skew) = clock.accept(block.wire, self.schedule, turn, period)?;
            jitter.push(skew);
            let pos = origin / SERIES;
            self.phase[pos..pos + SLOTS].fill(phase);
            let start = turn * (points / SERIES) + pos;
            let span = &mut self.sent[start..start + SLOTS];
            ensure!(span.iter().all(|t| *t == 0), "Duplicate register response");
            span.fill(block.wire);
            request_count += 1;
            self.wire_bytes += 12 + 9 + block.words.len();
        }
        ensure!(
            request_count == TOTAL / WORDS / CHANNELS * (CHANNELS - config.events)
                && clocks[config.events * config.devices * WIDTH / WORDS..]
                    .iter()
                    .all(|c| c.next == rounds)
                && self.sent.iter().all(|t| *t != 0),
            "Missing acquired block"
        );
        let gap = calibration(
            self.schedule,
            period,
            &self.outside[config.events * config.devices * WIDTH / WORDS..],
        )?;
        let offsets = clocks
            .into_iter()
            .filter_map(|c| c.base.map(|at| at - self.schedule))
            .collect();
        self.timing["polling"] = json!({"connections":CHANNELS-config.events,"function_code":3,
          "calibration_gap_ns":gap,"origin_mod_period_ns":self.schedule%period,"confirmed_blocks":request_count,"verified_words":request_count*WORDS,"pre_schedule_blocks":pre,"drain_blocks":drain,
          "first_arrival_offset_ns":quantiles(offsets),"absolute_request_jitter_ns":quantiles(jitter),
          "request_bytes":request_count*12,"reply_bytes":request_count*(9+2*WORDS)});
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Operator {
    queries: Vec<Page>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    channel: i32,
    device: i32,
    page: usize,
    start_ns: u64,
    end_ns: u64,
    keys: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: i32,
    key: String,
    address: usize,
}

pub(super) fn check_pages(data: Value, origin: u64, directory: &Directory) -> AnyhowResult<Value> {
    let action: Operator = serde_json::from_value(data)?;
    ensure!(action.queries.len() == 100, "Missing management reads");
    let mut previous = origin;
    let mut visited = HashSet::new();
    let mut elapsed = Vec::new();
    let mut start_delay = Vec::new();
    for (index, page) in action.queries.into_iter().enumerate() {
        let lane = index % CHANNELS;
        let due = origin + (5_000 + index as u64 * 200) * MS;
        ensure!(
            page.page == index / CHANNELS + 1
                && page.keys.len() == 100
                && page.start_ns >= previous.max(due)
                && page.start_ns < page.end_ns
                && page.end_ns < origin + 25_000 * MS,
            "Invalid page or operator interval"
        );
        previous = page.end_ns;
        elapsed.push(page.end_ns - page.start_ns);
        start_delay.push(page.start_ns - due);
        for entry in page.keys {
            let point = directory
                .positions
                .get(&(page.channel, page.device, entry.id))
                .context("Unknown management result")?;
            ensure!(
                point.lane == lane
                    && point.station == 0
                    && point.offset == entry.address
                    && entry.key == format!("p_{lane}_0_{}", point.offset + 1)
                    && visited.insert(entry.id),
                "Crossed, missing or repeated polling coordinate"
            );
        }
    }
    ensure!(
        visited.len() == WIDTH * CHANNELS,
        "Incomplete operator coverage"
    );
    Ok(
        json!({"queries":100,"signals":visited.len(),"latency_ns":quantiles(elapsed),"start_delay_ns":quantiles(start_delay)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrong_unit_quantity_write_order_address_or_word_is_not_a_read() -> AnyhowResult<()> {
        let config = Coordinate {
            period_ms: 1000,
            devices: 10,
            events: 5,
        };
        let mut raw = [0; RECORD];
        raw[..8].copy_from_slice(&21u64.to_le_bytes());
        raw[8] = 6;
        raw[9..21].copy_from_slice(&[1, 2, 0, 0, 0, 6, 2, 3, 0, 100, 0, 100]);
        raw[21] = 4;
        raw[22] = 1;
        for (delta, word) in raw[23..].as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *word = (((6 * 10007 + 1100 + 4 * 127 + delta) % 32749) as u16).to_be_bytes();
        }
        let entry = Block::read(&raw, config)?;
        assert_eq!(
            (
                entry.lane,
                entry.transaction,
                entry.station,
                entry.offset,
                entry.turn
            ),
            (6, 258, 1, 100, Some(4))
        );
        for (index, other) in [
            (8, 4),
            (11, 1),
            (14, 7),
            (15, 0),
            (16, 6),
            (17, 1),
            (18, 0),
            (20, 99),
            (21, 3),
            (22, 0),
            (222, 255),
        ] {
            let mut wrong = raw;
            wrong[index] = other;
            assert!(Block::read(&wrong, config).is_err(), "{index}");
        }
        Ok(())
    }

    #[test]
    fn only_the_preselected_phase_can_open_the_calendar() -> AnyhowResult<()> {
        let rows = [10, 30, 75, 90].map(|ms| Outside {
            before: vec![ms * MS, (100 + ms) * MS],
            after: vec![],
        });
        let phase = 2_000 * MS + 52_500_000;
        assert_eq!(calibration(phase, 100 * MS, &rows)?, 45 * MS);
        assert!(calibration(phase + 1, 100 * MS, &rows).is_err());
        assert!(calibration(phase, 100 * MS, &rows[..2]).is_err());
        Ok(())
    }

    #[test]
    fn independent_phase_rejects_repeated_missed_and_ambiguous_arrivals() -> AnyhowResult<()> {
        let mut clock = Clock::default();
        assert!(clock.accept(1100, 1000, 0, 100).is_err());
        let mut clock = Clock::default();
        assert_eq!(clock.accept(1090, 1000, 0, 100)?, (90, 0));
        assert!(clock.accept(1091, 1000, 0, 100).is_err());
        assert!(clock.accept(1290, 1000, 2, 100).is_err());
        assert!(clock.accept(1240, 1000, 1, 100).is_err());
        assert!(clock.accept(1140, 1000, 1, 100).is_err());
        assert_eq!(clock.accept(1141, 1000, 1, 100)?, (90, 49));
        Ok(())
    }
}
