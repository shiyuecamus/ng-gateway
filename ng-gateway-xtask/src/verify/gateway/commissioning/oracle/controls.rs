//! Independent reconstruction of setpoints and application confirmations from
//! the public station implementation. Nothing in this module issues controls.

use super::{quantiles, time, word, Coordinate, Directory, Mode, CHANNELS, MS, SERIES, TOTAL};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Window {
    channel: i32,
    device: i32,
    target: i32,
    records: Vec<Record>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    operation: Uuid,
    idempotency: Uuid,
    fingerprint: String,
    input: u32,
    before: u32,
    turn: u64,
    polls: u32,
    due_ns: u64,
    start_ns: u64,
    issued_ns: u64,
    terminal_ns: u64,
    feedback_ns: u64,
}

/// Each watermark locates a command frame between two successive data frames
/// on station zero. This also resolves ties of the monotonic clock.
#[derive(Clone, Copy)]
struct Wire {
    at: u64,
    watermark: usize,
    sent: bool,
}

/// Link sequence checking includes both control replies and spontaneous data.
#[derive(Default)]
pub(super) struct Controls {
    frames: Vec<Wire>,
    cursor: usize,
    sent: usize,
    received: usize,
    last_time: u64,
    pub(super) facts: Value,
}

impl Controls {
    pub(super) fn count(&self) -> usize {
        self.frames.len() / 3
    }

    pub(super) fn data(&mut self, count: usize, stamp: u64) -> AnyhowResult<(usize, usize)> {
        while let Some(row) = self
            .frames
            .get(self.cursor)
            .filter(|f| f.watermark == count)
        {
            ensure!(
                self.last_time <= row.at && row.at <= stamp,
                "Control watermark escaped its wire interval"
            );
            self.sent += usize::from(row.sent);
            self.received += usize::from(!row.sent);
            self.cursor += 1;
        }
        self.last_time = stamp;
        Ok((count + self.sent, self.received))
    }

    pub(super) fn finish(&self) -> AnyhowResult<()> {
        ensure!(
            self.cursor == self.frames.len(),
            "Control after final telemetry frame"
        );
        Ok(())
    }

    pub(super) fn read(
        config: Coordinate,
        mode: Mode,
        client: &Value,
        dir: &Directory,
        trace: &[u8],
    ) -> AnyhowResult<Self> {
        if mode != Mode::Control {
            ensure!(
                trace.is_empty() && client["controls"].is_null(),
                "Unexpected station control"
            );
            return Ok(Self::default());
        }
        let period = config.period_ms * MS;
        let first = 5000 / config.period_ms;
        let rounds = 20000 / config.period_ms - 1;
        let origin = client["origin_ns"].as_u64().context("No clock")?;
        let observation = serde_json::from_value::<Window>(client["controls"].clone())?;
        let pos = dir
            .positions
            .get(&(observation.channel, observation.device, observation.target))
            .context("Control has no installed sample")?;
        ensure!(
            pos.index(config) == 0
                && client["writable"] == observation.target
                && observation.records.len() == rounds as usize
                && trace.len() == rounds as usize * 96,
            "Wrong control target, count or wire volume"
        );
        let mut seen = BTreeSet::new();
        let mut link = Self::default();
        let mut offset = Vec::new();
        let mut wire = Vec::new();
        let mut echo = Vec::new();
        let mut terminal = Vec::new();
        let mut http = Vec::new();
        let mut feedback = Vec::new();
        let mut previous = origin;
        let mut acknowledged = 0_usize;
        for (index, (event, frames)) in observation
            .records
            .iter()
            .zip(trace.as_chunks::<96>().0)
            .enumerate()
        {
            let turn = first + index as u64;
            let due = origin + period * turn + period / 2;
            let deadline = origin + period * (turn + 1);
            ensure!(
                event.turn == turn
                    && event.due_ns == due
                    && event.start_ns >= due
                    && event.start_ns < deadline
                    && previous <= event.start_ns
                    && event.start_ns <= event.issued_ns
                    && event.issued_ns <= event.terminal_ns
                    && event.terminal_ns <= event.feedback_ns
                    && event.feedback_ns >= deadline
                    && event.feedback_ns < deadline + period / 2
                    && event.polls > 0
                    && event.input == ((turn + 1) * 127 % 32749) as u32
                    && event.before == (turn * 127 % 32749) as u32
                    && !event.operation.is_nil()
                    && !event.idempotency.is_nil()
                    && seen.insert(event.operation)
                    && seen.insert(event.idempotency)
                    && event.fingerprint.len() == 64
                    && event.fingerprint.bytes().all(|b| b.is_ascii_hexdigit()),
                "Invalid or late control receipt at round {turn}"
            );
            let mut stamps = [0; 3];
            for (step, frame) in frames.as_chunks::<32>().0.iter().enumerate() {
                let at = time(&frame[..8])?;
                let mark = u32::from_le_bytes(frame[8..12].try_into()?) as usize;
                let bytes = &frame[14..];
                let ns = usize::from(word(&bytes[2..4])?);
                let nr = usize::from(word(&bytes[4..6])?);
                let wanted = event.input.to_le_bytes();
                let cause = [6, 7, 10][step];
                ensure!(
                    frame[12] == 0
                        && frame[13] == u8::from(step > 0)
                        && mark < TOTAL / SERIES / CHANNELS
                        && bytes[..2] == [0x68, 16]
                        && bytes[6..]
                            == [49, 1, cause, 0, 100, 0, 0xe9, 0xfd, 0, wanted[0], wanted[1], 0]
                        && at >= event.start_ns
                        && at <= event.terminal_ns
                        && at < deadline
                        && link
                            .frames
                            .last()
                            .is_none_or(|old| old.at <= at && old.watermark <= mark),
                    "Wrong station, phase, scaled input or physical time at {turn}/{step}"
                );
                if step == 0 {
                    ensure!(
                        ns == index * 2
                            && nr.is_multiple_of(2)
                            && nr >= acknowledged
                            && nr <= (mark + index * 2) * 2,
                        "Unexpected request sequence at round {turn}"
                    );
                    acknowledged = nr;
                } else {
                    ensure!(
                        ns == (mark + index * 2 + step - 1) * 2 && nr == (index + 1) * 2,
                        "Unexpected confirmation sequence at round {turn}"
                    );
                }
                link.frames.push(Wire {
                    at,
                    watermark: mark,
                    sent: step > 0,
                });
                stamps[step] = at;
            }
            previous = event.feedback_ns;
            offset.push(event.start_ns - due);
            http.push(event.issued_ns - event.start_ns);
            wire.push(stamps[0] - event.start_ns);
            echo.push(stamps[2] - stamps[0]);
            terminal.push(event.terminal_ns - event.start_ns);
            feedback.push(event.feedback_ns - event.start_ns);
        }
        link.facts = json!({"operations":rounds,"wire_frames":link.frames.len(),
            "client_start_lateness_ns":quantiles(offset),"http_receipt_ns":quantiles(http),
            "client_to_peer_ns":quantiles(wire),"peer_activation_to_termination_ns":quantiles(echo),
            "client_to_protocol_result_ns":quantiles(terminal),"client_to_verified_feedback_ns":quantiles(feedback),
            "scope":"HTTP client observed deadlines, independent non-actuating peer, fresh scheduled production reading, not physical causation"});
        Ok(link)
    }
}
#[cfg(test)]
mod tests {
    use super::{super::Position, *};
    use std::collections::HashMap;

    /// Exact reference APDUs, independent of the measured station encoder.
    fn fixture() -> (Coordinate, Directory, Value, Vec<u8>) {
        let config = Coordinate {
            period_ms: 1000,
            events: CHANNELS,
            devices: 10,
        };
        let directory = Directory {
            positions: HashMap::from([(
                (4, 5, 6),
                Position {
                    lane: 0,
                    station: 0,
                    offset: 0,
                },
            )]),
        };
        let origin = 1_000_000_000_u64;
        let mut records = Vec::new();
        let mut wire = Vec::new();
        for step in 0..19_u16 {
            let n = step + 5;
            let due = origin + u64::from(n) * 1_000_000_000 + 500_000_000;
            let input = (n + 1) * 127;
            records.push(json!({"turn":n,"due_ns":due,"start_ns":due+10,
                "issued_ns":due+20,"terminal_ns":due+80,"feedback_ns":due+501_000_000,
                "polls":3,"before":n*127,"input":input,"operation":Uuid::new_v4(),
                "idempotency":Uuid::new_v4(),"fingerprint":"0a".repeat(32)}));
            let watermark = (n + 1) * 200;
            for (i, cause) in [6, 7, 10].into_iter().enumerate() {
                wire.extend((due + 40 + i as u64).to_le_bytes());
                wire.extend(u32::from(watermark).to_le_bytes());
                wire.extend([0, u8::from(i > 0), 0x68, 16]);
                let counters = match i {
                    0 => (step, watermark + step * 2),
                    1 => (watermark + step * 2, step + 1),
                    _ => (watermark + step * 2 + 1, step + 1),
                };
                wire.extend((counters.0 * 2).to_le_bytes());
                wire.extend((counters.1 * 2).to_le_bytes());
                wire.extend([49, 1, cause, 0, 100, 0, 233, 253, 0]);
                wire.extend(input.to_le_bytes());
                wire.push(0);
            }
        }
        (
            config,
            directory,
            json!({"origin_ns":origin,"writable":6,
            "controls":{"channel":4,"device":5,"target":6,"records":records}}),
            wire,
        )
    }

    #[test]
    fn complete_receipts_cannot_hide_physical_or_feedback_divergence() -> AnyhowResult<()> {
        let (config, dir, client, wire) = fixture();
        let read = |document: &Value, bytes: &[u8]| {
            Controls::read(config, Mode::Control, document, &dir, bytes)
        };
        let mut ok = read(&client, &wire)?;
        assert_eq!(ok.count(), 19);
        assert!(ok.finish().is_err());
        for index in 0..5000 {
            let stamp = 1_000_000_000 + index as u64 / 200 * 1_000_000_000;
            let sequence = ok.data(index, stamp)?;
            if index == 1200 {
                assert_eq!(sequence, (1202, 1));
            }
        }
        ok.finish()?;
        assert!(Controls::read(config, Mode::Off, &client, &dir, &wire).is_err());
        assert!(read(&client, &wire[..wire.len() - 32]).is_err());
        for position in [12, 13, 16, 20, 22, 24, 26, 29, 31, 32 + 16, 64 + 22] {
            let mut incorrect = wire.clone();
            incorrect[position] ^= 1;
            assert!(
                read(&client, &incorrect).is_err(),
                "accepted corrupted byte {position}"
            );
        }
        for (field, value) in [
            ("feedback_ns", json!(1)),
            ("before", json!(0)),
            (
                "operation",
                client["controls"]["records"][1]["operation"].clone(),
            ),
            ("input", json!(600)),
            ("terminal_ns", json!(1)),
        ] {
            let mut altered = client.clone();
            altered["controls"]["records"][0][field] = value;
            assert!(
                read(&altered, &wire).is_err(),
                "accepted substitute {field}"
            );
        }
        Ok(())
    }
}
