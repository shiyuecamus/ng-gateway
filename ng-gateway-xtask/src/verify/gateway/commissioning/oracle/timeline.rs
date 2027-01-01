//! Join station callbacks to admitted samples after the trial has retired.
//! All times use the same monotonic clock as the resource sampling intervals.
use super::{time, word, Burst, Coordinate, Source, CHANNELS, MS, SERIES};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Serialize;
use serde_json::{json, Value};

pub(super) struct Issue {
    pub start: u64,
    pub end: u64,
}

/// The wire timestamp belongs to an actual sample of this commit. It is
/// neither a socket-read timestamp nor the last callback of the entire round.
#[derive(Clone, Copy, Serialize)]
struct Endpoint {
    wire_ns: u64,
    start_ns: u64,
    committed_ns: u64,
}

#[derive(Default, Serialize)]
pub(super) struct Commits {
    samples: usize,
    first: Option<Endpoint>,
    last: Option<Endpoint>,
}

impl Commits {
    pub fn observe(&mut self, wire_ns: u64, start_ns: u64, committed_ns: u64) {
        let endpoint = Endpoint {
            wire_ns,
            start_ns,
            committed_ns,
        };
        self.samples += 1;
        if self
            .first
            .is_none_or(|old| (start_ns, wire_ns) < (old.start_ns, old.wire_ns))
        {
            self.first = Some(endpoint);
        }
        if self
            .last
            .is_none_or(|old| (committed_ns, wire_ns) > (old.committed_ns, old.wire_ns))
        {
            self.last = Some(endpoint);
        }
    }
}

/// Position in the telemetry stream is distinct from the link's I-frame
/// sequence, which also counts command responses. The receive callback is
/// when the peer processed the S-frame, not when the host sent it.
#[derive(Clone, Copy, Serialize)]
pub(super) struct Ack {
    received_ns: u64,
    receive_sequence: u16,
    last_sleep_start_ns: u64,
    last_sleep_end_ns: u64,
}

impl Source {
    pub(super) fn supervisory(
        &mut self,
        config: Coordinate,
        raw: &[u8],
        controls: usize,
    ) -> AnyhowResult<()> {
        let (rows, tail) = raw.as_chunks::<35>();
        ensure!(
            tail.is_empty() && rows.len() <= self.sent.len(),
            "Malformed S-frame observation"
        );
        let mut counts = [0usize; CHANNELS];
        let mut prior = [(0usize, 0u16); CHANNELS];
        let mut previous = 0;
        let width = config.points() / SERIES;
        let frames = width / CHANNELS;
        self.acks.resize(self.sent.len(), None);
        for row in rows {
            let at = time(&row[..8])?;
            let before = time(&row[8..16])?;
            let after = time(&row[16..24])?;
            let mark = u32::from_le_bytes(row[24..28].try_into()?) as usize;
            let lane = usize::from(row[28]);
            let nr = word(&row[33..])?;
            ensure!(
                lane < config.events
                    && row[29..33] == [0x68, 4, 1, 0]
                    && nr & 1 == 0
                    && mark > 0
                    && mark <= self.sent.len() / CHANNELS
                    && previous <= at
                    && before <= after
                    && after <= at,
                "Invalid supervisory receipt"
            );
            let nr = nr / 2;
            let commands = if lane == 0 { 2 * controls } else { 0 };
            ensure!(
                usize::from(nr) <= mark + commands && mark >= prior[lane].0 && nr >= prior[lane].1,
                "S-frame advanced beyond wire or moved backwards"
            );
            let slot = |n: usize| (n / frames) * width + lane * frames + n % frames;
            let position = slot(mark - 1);
            ensure!(
                self.sent[position] <= at
                    && self.sent.get(slot(mark)).is_none_or(|&next| at <= next),
                "Supervisory watermark escaped its telemetry interval"
            );
            self.acks[position].get_or_insert(Ack {
                received_ns: at,
                receive_sequence: nr,
                last_sleep_start_ns: before,
                last_sleep_end_ns: after,
            });
            counts[lane] += 1;
            prior[lane] = (mark, nr);
            previous = at;
        }
        ensure!(
            counts[..config.events].iter().all(|&n| n > 0),
            "Missing S-frame history"
        );
        self.timing["supervisory_counts"] = json!(&counts[..config.events]);
        Ok(())
    }
}

impl Issue {
    fn lane(
        &self,
        index: usize,
        wire: &[u64],
        commits: &Commits,
        acks: &[Option<Ack>],
    ) -> AnyhowResult<Value> {
        let first = *wire.first().context("Empty station timeline")?;
        ensure!(
            first >= self.start && wire.is_sorted(),
            "Unordered station callbacks"
        );
        let (left, gap) = wire
            .windows(2)
            .enumerate()
            .max_by_key(|(_, pair)| pair[1] - pair[0])
            .context("No station callback interval")?;
        Ok(json!({
            "lane":index,"first_wire_ns":first,"last_wire_ns":wire.last(),
            "frames_after_issue":wire.len()-wire.partition_point(|at| *at <= self.end),
            "max_gap_after_frame_index":left,"gap_start_ns":gap[0],"gap_end_ns":gap[1],
            "first_ack_in_gap":acks.get(left).copied().flatten(),
            "commits":commits,
        }))
    }
}

impl Source {
    pub(super) fn station_rounds(
        &self,
        config: Coordinate,
        steady: &[Burst],
    ) -> AnyhowResult<Value> {
        if self.issues.is_empty() {
            return Ok(Value::Null);
        }
        let width = config.points() / SERIES;
        let frames = width / CHANNELS;
        let warmup = (5000 / config.period_ms) as usize;
        ensure!(
            self.issues.len() == warmup + steady.len(),
            "Missing station rounds"
        );
        let mut rounds = Vec::with_capacity(steady.len());
        for (i, burst) in steady.iter().enumerate() {
            let turn = warmup + i;
            let issue = &self.issues[turn];
            let mut stations = Vec::with_capacity(config.events);
            for lane in 0..config.events {
                let offset = turn * width + lane * frames;
                let wire = self
                    .sent
                    .get(offset..offset + frames)
                    .context("Short station timeline")?;
                let acks = self
                    .acks
                    .get(offset..offset + frames)
                    .context("Short supervisory timeline")?;
                stations.push(issue.lane(lane, wire, &burst.stations[lane], acks)?);
            }
            rounds.push(json!({
                "round":turn, "scheduled_ns":self.schedule+turn as u64*config.period_ms*MS,
                "issue_start_ns":issue.start,"issue_end_ns":issue.end,"stations":stations,
            }));
        }
        Ok(Value::Array(rounds))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_stalls_and_commit_boundaries_use_their_own_station_callbacks() -> AnyhowResult<()> {
        let issue = Issue { start: 20, end: 30 };
        let mut commits = Commits::default();
        commits.observe(54, 60, 68);
        commits.observe(30, 35, 40);
        commits.observe(22, 35, 40);
        commits.observe(56, 60, 68);
        let lane = issue.lane(3, &[22, 30, 54, 56], &commits, &[])?;
        assert_eq!(lane["frames_after_issue"], 2);
        assert_eq!(lane["max_gap_after_frame_index"], 1);
        assert_eq!(lane["gap_start_ns"], 30);
        assert_eq!(lane["gap_end_ns"], 54);
        assert_eq!(lane["commits"]["first"]["wire_ns"], 22);
        assert_eq!(lane["commits"]["last"]["wire_ns"], 56);
        assert_eq!(lane["commits"]["last"]["start_ns"], 60);
        assert!(issue.lane(3, &[20, 30, 25], &commits, &[]).is_err());
        assert!(issue.lane(3, &[19, 25], &commits, &[]).is_err());
        let empty = issue.lane(4, &[20, 30], &Commits::default(), &[])?;
        assert!(empty["commits"]["first"].is_null());
        Ok(())
    }

    #[test]
    fn supervisory_receipts_are_bound_to_the_actual_lane_and_gap() -> AnyhowResult<()> {
        let config = Coordinate {
            period_ms: 100,
            devices: 1,
            events: 1,
        };
        let mut source = Source::new(config, 1);
        source.sent[11] = 100;
        source.sent[12] = 200;
        let mut raw = Vec::new();
        for at in [180u64, 110, 170] {
            raw.extend_from_slice(&at.to_le_bytes());
        }
        raw.extend_from_slice(&12u32.to_le_bytes());
        raw.extend_from_slice(&[0, 0x68, 4, 1, 0, 16, 0]);
        source.supervisory(config, &raw, 0)?;
        let ack = source.acks[11].context("no receipt")?;
        assert_eq!((ack.receive_sequence, ack.last_sleep_end_ns), (8, 170));
        for (i, v) in [
            (28, 1),
            (33, 26),
            (33, 17),
            (0, 201),
            (0, 99),
            (16, 190),
            (24, 11),
        ] {
            let mut changed = raw.clone();
            changed[i] = v;
            assert!(source.supervisory(config, &changed, 0).is_err());
        }
        Ok(())
    }
}
