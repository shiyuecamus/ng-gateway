//! Independent monotonic read/write boundaries for the full MMS change.
//! TCP chunks, TPKTs and complete COTP data units have different boundaries.
use super::monitor::{field, invoke_id, mms, only, Arrival, HealthRead};
use crate::verify::evidence::bounded_bytes;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, ops::RangeInclusive, path::Path, str};

const LIMIT: u64 = 1024 * 1024;
const MEMBERS: usize = 250;

struct Transfer {
    bytes: Vec<u8>,
    ends: Vec<(usize, u64)>,
}

impl Transfer {
    fn decode(mut input: &[u8], start: u64, end: u64) -> AnyhowResult<Self> {
        let mut previous = start;
        let mut bytes = Vec::new();
        let mut ends = Vec::new();
        while !input.is_empty() {
            let (header, rest) = input
                .split_first_chunk::<12>()
                .context("Truncated relay clock")?;
            let at = u64::from_le_bytes(header[..8].try_into()?);
            let size = u32::from_le_bytes(header[8..].try_into()?) as usize;
            ensure!(
                size != 0 && at >= previous && at <= end,
                "Invalid relay interval"
            );
            let (chunk, tail) = rest.split_at_checked(size).context("Short relay chunk")?;
            bytes.extend_from_slice(chunk);
            ends.push((bytes.len(), at));
            previous = at;
            input = tail;
        }
        ensure!(!ends.is_empty(), "Empty relay observation");
        Ok(Self { bytes, ends })
    }

    /// Position is the one-based ordinal of the byte in the stream.
    fn at(&self, position: usize) -> AnyhowResult<u64> {
        self.ends
            .get(self.ends.partition_point(|&(end, _)| end < position))
            .map(|&(_, at)| at)
            .context("Missing relay boundary")
    }

    fn check_forward(&self, writes: &Self) -> AnyhowResult<()> {
        ensure!(
            self.bytes == writes.bytes,
            "Relay changed or lost downstream bytes"
        );
        for &(end, at) in &writes.ends {
            ensure!(self.at(end)? <= at, "Relay write preceded read");
        }
        Ok(())
    }
}

/// This fixed dataset requests data references. Validate the independent
/// station's full coordinate set, including reports split over several TPDUs.
fn members(payload: &[u8], lane: usize, block: usize, seen: &mut [bool]) -> AnyhowResult<usize> {
    let prefix = format!("Bench{lane}LD0/GGIO1$MX$Block");
    let mut count = 0;
    for (index, header) in payload.windows(2).enumerate() {
        if header[0] != 0x8a {
            continue;
        }
        let content = &payload[index + 2..];
        let Some(suffix) = content
            .get(..usize::from(header[1]))
            .and_then(|s| s.strip_prefix(prefix.as_bytes()))
        else {
            continue;
        };
        let (object, field) = str::from_utf8(suffix)?
            .split_once("$s")
            .context("Bad MMS data reference")?;
        let object: usize = object.parse()?;
        let field: usize = field.parse()?;
        ensure!(
            (1..=seen.len().div_ceil(4)).contains(&object) && (1..=4).contains(&field),
            "Data reference outside station"
        );
        let offset = (object - 1) * 4 + field - 1;
        ensure!(
            offset / MEMBERS + 1 == block && offset < seen.len() && !seen[offset],
            "Duplicate or misplaced report member"
        );
        seen[offset] = true;
        count += 1;
    }
    ensure!(count != 0, "No independently identifiable report members");
    Ok(count)
}

/// Match the driver's socket offsets to the independent station, never
/// to the order in which Tokio happens to poll multiple connections.
struct Receiver {
    preparation_reads: u64,
    preparation_units: u64,
    stream_start: u64,
    reads: Vec<(u64, u64)>,
    units: Vec<(u64, u64)>,
}

impl Receiver {
    fn decode(input: &[u8]) -> AnyhowResult<Self> {
        let rows = input
            .strip_prefix(b"NGRCB002")
            .context("Invalid MMS receipt magic")?;
        let (marks, tail) = rows.as_chunks::<17>();
        ensure!(
            tail.is_empty() && (5..=4096).contains(&marks.len()),
            "Incomplete MMS offset trace"
        );
        let mut receiver = Self {
            preparation_reads: 0,
            preparation_units: 0,
            stream_start: 0,
            reads: Vec::new(),
            units: Vec::new(),
        };
        let (mut clock, mut read, mut assembled) = (0, 0, 0);
        for (index, row) in marks.iter().enumerate() {
            let pos = u64::from_le_bytes(row[1..9].try_into()?);
            let at = u64::from_le_bytes(row[9..].try_into()?);
            ensure!(at > 0 && at >= clock, "Reversed MMS receipt clock");
            clock = at;
            match (index, row[0]) {
                (0, 3) if pos > 0 => receiver.preparation_reads = pos,
                (1, 4) if pos > 0 => receiver.preparation_units = pos,
                (2, 5)
                    if pos >= receiver.preparation_reads
                        && pos.div_ceil(8192) <= receiver.preparation_reads
                        && pos / 7 >= receiver.preparation_units =>
                {
                    receiver.stream_start = pos;
                    read = pos;
                }
                (3.., 1) if pos > read && pos - read <= 8192 => {
                    read = pos;
                    receiver.reads.push((pos, at));
                }
                (3.., 2) if pos > assembled && pos <= read => {
                    assembled = pos;
                    receiver.units.push((pos, at));
                }
                _ => anyhow::bail!("Unexpected staged socket or TSDU position"),
            }
        }
        ensure!(
            !receiver.reads.is_empty() && !receiver.units.is_empty(),
            "Missing MMS reassembly"
        );
        Ok(receiver)
    }

    fn open(dir: &Path, port: u16, lane: usize, start: u64) -> AnyhowResult<(Self, Vec<Value>)> {
        let prefix = format!("mms-{port}-");
        let mut sessions = Vec::new();
        let mut traces = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(epoch) = name
                .to_str()
                .and_then(|s| s.strip_prefix(&prefix))
                .and_then(|s| s.strip_suffix(".rx"))
            else {
                continue;
            };
            let epoch = epoch.parse::<u64>()?;
            ensure!(sessions.len() < 2, "Extra MMS connection");
            let bytes = bounded_bytes(&entry.path(), 8 + 4096 * 17)?;
            let receiver = Self::decode(&bytes)?;
            sessions.push((
                receiver.reads[0].1,
                epoch,
                receiver,
                hex::encode(Sha256::digest(&bytes)),
            ));
        }
        sessions.sort_by_key(|s| s.0);
        ensure!(
            sessions.len() == 1 + usize::from(lane == 0)
                && sessions[0].0 <= start
                && sessions
                    .get(1)
                    .is_none_or(|s| s.0 > start && s.1 > sessions[0].1),
            "Missing or ambiguous MMS session for lane {lane}"
        );
        for (_, epoch, rx, digest) in &sessions {
            traces.push(json!({"port":port,"session_epoch":epoch,"sha256":digest,
                "preparation_reads":rx.preparation_reads,"preparation_tsdus":rx.preparation_units,
                "preparation_bytes":rx.stream_start,"reads":rx.reads.len(),"tsdus":rx.units.len()}));
        }
        Ok((sessions.remove(0).2, traces))
    }

    fn span(&self, first: u64, last: u64) -> AnyhowResult<[u64; 3]> {
        let arrival = |n| {
            self.reads
                .get(self.reads.partition_point(|&(end, _)| end < n))
                .map(|&(_, t)| t)
                .context("Missing Host socket receipt")
        };
        let index = self
            .units
            .binary_search_by_key(&last, |row| row.0)
            .map_err(|_| anyhow::anyhow!("MMS reassembly did not end at relay offset {last}"))?;
        ensure!(
            first > self.stream_start
                && first <= last
                && index > 0
                && self.units[index - 1].0 == first - 1,
            "Unbound MMS TSDU start"
        );
        Ok([arrival(first)?, arrival(last)?, self.units[index].1])
    }
}

/// An association may run a previously scheduled health sweep while
/// another station is still settling. Match only a successful response
/// to the exact, independently witnessed request on this connection.
pub(super) struct Wave<'a> {
    pub recording: RangeInclusive<u64>,
    pub dispatched: u64,
    pub start: u64,
    pub end: u64,
    pub health: &'a [HealthRead],
}

fn check_health(pdu: &[u8], lane: usize, expected: &HealthRead, at: u64) -> AnyhowResult<()> {
    let mut response = only(pdu, 0xa1)?;
    let id = invoke_id(&mut response)?;
    ensure!(
        id == expected.invoke && at >= expected.at,
        "Unmatched health response {id}"
    );
    let mut rcb = only(only(only(response, 0xa4)?, 0xa1)?, 0xa2)?;
    let block = expected.block;
    ensure!(
        field(&mut rcb, 0x8a)? == format!("Report{block}").as_bytes(),
        "Wrong health report ID"
    );
    let enabled = field(&mut rcb, 0x83)?;
    ensure!(
        enabled.len() == 1 && enabled[0] != 0 && field(&mut rcb, 0x83)?.len() == 1,
        "Health read lacks enabled unbuffered RCB"
    );
    ensure!(
        field(&mut rcb, 0x8a)? == format!("Bench{lane}LD0/LLN0$Signals{block}").as_bytes(),
        "Wrong health dataset"
    );
    ensure!(
        field(&mut rcb, 0x86)? == [1],
        "Changed configuration revision in health read"
    );
    // OptFlds, BufTm, SqNum, TrgOps, IntgPd and GI, followed by optional Owner.
    for tag in [0x84, 0x86, 0x86, 0x84, 0x86, 0x83] {
        ensure!(!field(&mut rcb, tag)?.is_empty(), "Empty RCB field");
    }
    if !rcb.is_empty() {
        only(rcb, 0x89)?;
    }
    Ok(())
}

pub(super) fn inspect(
    dir: &Path,
    lane: usize,
    port: u16,
    width: usize,
    wave: Wave<'_>,
    commits: RangeInclusive<u64>,
    first: &[u8],
) -> AnyhowResult<Value> {
    let Wave {
        recording,
        dispatched,
        start,
        end,
        health,
    } = wave;
    ensure!(
        *recording.start() <= dispatched
            && dispatched <= start
            && start <= end
            && end <= *recording.end()
            && health.iter().all(|read| recording.contains(&read.at)),
        "Unbound MMS recording window"
    );
    // A request issued before arming may complete inside the wave. Consume
    // the entire activation-to-seal exchange once, including both sides.
    let mut pending = health.iter();
    let mut responses = Vec::new();
    let read = bounded_bytes(&dir.join(format!("station-{lane}-0.inbound")), LIMIT)?;
    let written = bounded_bytes(&dir.join(format!("station-{lane}-0.forward")), LIMIT)?;
    let reads = Transfer::decode(&read, *recording.start(), *recording.end())?;
    let writes = Transfer::decode(&written, *recording.start(), *recording.end())?;
    reads.check_forward(&writes)?;
    let (receiver, sessions) = Receiver::open(dir, port, lane, start)?;
    let origin = u64::from_le_bytes(
        bounded_bytes(&dir.join(format!("station-{lane}-0.offset")), 8)?
            .as_slice()
            .try_into()?,
    );
    ensure!(
        origin.checked_add(reads.bytes.len() as u64).is_some(),
        "Relay origin overflow"
    );
    let mut cursor = 0;
    let mut begin = 0;
    let mut packets = 0;
    let mut payload = Vec::new();
    let mut seen = vec![false; width];
    let mut reports = Vec::new();
    while cursor < reads.bytes.len() {
        let rest = &reads.bytes[cursor..];
        let header = rest.first_chunk::<7>().context("Partial TPKT")?;
        let size = usize::from(u16::from_be_bytes([header[2], header[3]]));
        ensure!(
            header.starts_with(&[3, 0]) && header[4..6] == [2, 240] && size > 7,
            "Invalid MMS COTP data"
        );
        let packet = rest.get(..size).context("Truncated TPKT")?;
        payload.extend_from_slice(&packet[7..]);
        cursor += size;
        packets += 1;
        if header[6] & 0x80 == 0 {
            continue;
        }
        let pdu = mms(&payload).with_context(|| {
            format!(
                "MMS envelope at byte {begin}, {packets} TPKTs, {} complete reports",
                reports.len()
            )
        })?;
        let at = reads.at(begin + 1)?;
        let in_wave = (dispatched..=end).contains(&at);
        if pdu.first() == Some(&0xa3) && !in_wave {
            // Earlier and later registered bursts cannot fill holes in this wave.
            ensure!(
                at > end || writes.at(cursor)? < dispatched,
                "Previous report crossed the full-change boundary"
            );
            Arrival::report_block(pdu, lane, width / MEMBERS)?;
            payload.clear();
            begin = cursor;
            packets = 0;
            continue;
        }
        let [host_first, host_last, tsdu] =
            receiver.span(origin + begin as u64 + 1, origin + cursor as u64)?;
        ensure!(
            at <= host_first && reads.at(cursor)? <= host_last && (!in_wave || tsdu <= end),
            "Host and independent relay disagree on the MMS receipt interval"
        );
        if pdu.first() == Some(&0xa1) {
            let request = pending
                .next()
                .context("Unrequested health response in full change")?;
            check_health(pdu, lane, request, at).with_context(|| {
                format!(
                    "Health response at byte {begin}, block {}, invoke {}",
                    request.block, request.invoke
                )
            })?;
            responses.push(
                json!({"invoke":request.invoke,"block":request.block,"request_ns":request.at,"during_full_change":in_wave,
                "read_ns":reads.at(cursor)?,"write_ns":writes.at(cursor)?,"host_tsdu_ns":tsdu}),
            );
            payload.clear();
            begin = cursor;
            packets = 0;
            continue;
        }
        ensure!(
            pdu.first() == Some(&0xa3),
            "Unexpected MMS service at {begin}"
        );
        ensure!(
            tsdu <= *commits.end() && (!reports.is_empty() || tsdu <= *commits.start()),
            "MMS report completed after the corresponding host commit"
        );
        ensure!(at >= start, "Report arrived before the source change");
        if reports.is_empty() {
            // The latch records the first TPKT, not the end of the reassembled TSDU.
            let first_size = usize::from(u16::from_be_bytes([
                reads.bytes[begin + 2],
                reads.bytes[begin + 3],
            ]));
            ensure!(
                first.get(16..) == reads.bytes.get(begin..begin + first_size)
                    && first.get(..8) == Some(reads.at(begin + 1)?.to_le_bytes().as_slice())
                    && first.get(8..16)
                        == Some(reads.at(begin + first_size)?.to_le_bytes().as_slice()),
                "First report witness disagrees with relay stream"
            );
        }
        let block = Arrival::report_block(pdu, lane, width / MEMBERS).with_context(|| {
            format!("Report at byte {begin}, {} complete reports", reports.len())
        })?;
        let count = members(&payload, lane, block, &mut seen)?;
        reports.push(json!({
            "host_first_read_ns":host_first,"host_last_read_ns":host_last,
            "host_tsdu_ns":tsdu,"stream_end":origin+cursor as u64,
            "block":block,"members":count,"tpkt_count":packets,"wire_bytes":cursor-begin,
            "read_start_ns":reads.at(begin+1)?,"read_end_ns":reads.at(cursor)?,
            "write_start_ns":writes.at(begin+1)?,"write_end_ns":writes.at(cursor)?,
        }));
        payload.clear();
        begin = cursor;
        packets = 0;
    }
    ensure!(
        payload.is_empty() && seen.iter().all(|item| *item),
        "Incomplete full report transfer"
    );
    ensure!(
        pending.next().is_none(),
        "Missing health response during the full change"
    );
    Ok(
        json!({"reports":reports,"health_responses":responses,"host_connections":sessions,"stream_origin":origin,
        "read_chunks":reads.ends.len(),"write_chunks":writes.ends.len(),
        "read_sha256":hex::encode(Sha256::digest(&read)),"write_sha256":hex::encode(Sha256::digest(&written))}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn chunk(at: u64, bytes: &[u8]) -> Vec<u8> {
        [
            at.to_le_bytes().as_slice(),
            &(bytes.len() as u32).to_le_bytes(),
            bytes,
        ]
        .concat()
    }

    fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        if body.len() < 128 {
            out.push(body.len() as u8);
        } else {
            out.push(0x82);
            out.extend_from_slice(
                &u16::try_from(body.len())
                    .expect("fixed test packet")
                    .to_be_bytes(),
            );
        }
        out.extend_from_slice(body);
        out
    }

    fn packet(pdu: &[u8]) -> AnyhowResult<Vec<u8>> {
        let presentation = tlv(0x61, &tlv(0x30, &[tlv(2, &[3]), tlv(0xa0, pdu)].concat()));
        let mut frame = vec![3, 0, 0, 0, 2, 240, 128, 1, 0, 1, 0];
        frame.extend(presentation);
        let length = u16::try_from(frame.len())?;
        frame[2..4].copy_from_slice(&length.to_be_bytes());
        Ok(frame)
    }

    fn report(block: usize) -> AnyhowResult<Vec<u8>> {
        let mut fields = tlv(0x8a, format!("Report{block}").as_bytes());
        fields.extend(tlv(0x84, &[6, 0x70, 0]));
        fields.extend(tlv(
            0x8a,
            format!("Bench6LD0/LLN0$Signals{block}").as_bytes(),
        ));
        for offset in (block - 1) * 250..block * 250 {
            let reference = format!(
                "Bench6LD0/GGIO1$MX$Block{}$s{}",
                offset / 4 + 1,
                offset % 4 + 1
            );
            fields.extend(tlv(0x8a, reference.as_bytes()));
        }
        packet(&tlv(
            0xa3,
            &tlv(
                0xa0,
                &[tlv(0xa1, &tlv(0x80, b"RPT")), tlv(0xa0, &fields)].concat(),
            ),
        ))
    }

    fn health() -> AnyhowResult<Vec<u8>> {
        let mut fields = tlv(0x8a, b"Report2");
        fields.extend(tlv(0x83, &[0xff]));
        fields.extend(tlv(0x83, &[0]));
        fields.extend(tlv(0x8a, b"Bench6LD0/LLN0$Signals2"));
        for tag in [0x86, 0x84, 0x86, 0x86, 0x84, 0x86, 0x83] {
            fields.extend(tlv(tag, &[1]));
        }
        for tag in [0xa2, 0xa1, 0xa4] {
            fields = tlv(tag, &fields);
        }
        packet(&tlv(0xa1, &[tlv(2, &[5, 1]), fields].concat()))
    }

    /// Build both legs and host byte offsets independently of the decoder.
    fn transcript(
        frames: &[&[u8]],
        first_index: usize,
        reads: &[HealthRead],
    ) -> AnyhowResult<Value> {
        let owned = tempfile::tempdir()?;
        let dir = owned.path();
        let mut inbound = Vec::new();
        let mut forward = Vec::new();
        let mut first = Vec::new();
        let mut host = b"NGRCB002".to_vec();
        let mut mark = |kind: u8, pos: u64, at: u64| {
            host.push(kind);
            host.extend_from_slice(&pos.to_le_bytes());
            host.extend_from_slice(&at.to_le_bytes());
        };
        mark(3, 1, 10);
        mark(4, 1, 10);
        mark(5, 10, 10);
        mark(1, 20, 20);
        mark(2, 20, 21);
        let mut stream = 20_u64;
        for (index, frame) in frames.iter().enumerate() {
            let at = 210 + index as u64 * 10;
            inbound.extend(chunk(at, frame));
            forward.extend(chunk(at + 1, frame));
            for part in frame.chunks(4096) {
                stream += part.len() as u64;
                mark(1, stream, at + 2);
            }
            mark(2, stream, at + 3);
            if index == first_index {
                first.extend_from_slice(&at.to_le_bytes());
                first.extend_from_slice(&at.to_le_bytes());
                first.extend_from_slice(frame);
            }
        }
        fs::write(dir.join("station-6-0.offset"), 20_u64.to_le_bytes())?;
        fs::write(dir.join("station-6-0.inbound"), inbound)?;
        fs::write(dir.join("station-6-0.forward"), forward)?;
        fs::write(dir.join("mms-18000-1.rx"), host)?;
        Arrival::verify(&first, 6, 2, 200, 250)?;
        inspect(
            dir,
            6,
            18000,
            500,
            Wave {
                recording: 100..=310,
                dispatched: 195,
                start: 200,
                end: 300,
                health: reads,
            },
            250..=290,
            &first,
        )
    }

    #[test]
    fn confirmed_response_before_or_between_reports_never_supplies_first_report() -> AnyhowResult<()>
    {
        let first = report(1)?;
        let second = report(2)?;
        let reply = health()?;
        let expected = [HealthRead {
            invoke: 1281,
            block: 2,
            at: 205,
        }];
        let between = transcript(&[&first, &reply, &second], 0, &expected)?;
        assert_eq!(between["reports"][0]["read_start_ns"], 210);
        let before = transcript(&[&reply, &first, &second], 1, &expected)?;
        let in_flight = [HealthRead {
            at: 190,
            ..expected[0]
        }];
        transcript(&[&reply, &first, &second], 1, &in_flight)?;
        let too_late = [HealthRead {
            at: 211,
            ..expected[0]
        }];
        assert!(transcript(&[&reply, &first, &second], 1, &too_late).is_err());
        assert_eq!(before["reports"][0]["read_start_ns"], 220);
        assert_eq!(before["health_responses"][0]["invoke"], 1281);
        assert!(transcript(&[&reply, &first, &second], 0, &expected).is_err());
        assert!(transcript(&[&reply, &first, &second], 1, &[]).is_err());
        assert!(transcript(&[&first, &second], 0, &expected).is_err());
        assert!(transcript(&[&reply, &first, &reply, &second], 1, &expected).is_err());
        assert!(transcript(&[&reply, &first, &second], 2, &expected).is_err());
        assert!(transcript(&[&reply, &second], 1, &expected).is_err());
        let mut impostor = reply;
        let tag = impostor
            .windows(4)
            .position(|v| v == [2, 2, 5, 1])
            .context("missing invocation")?;
        impostor[tag + 3] = 2;
        assert!(transcript(&[&impostor, &first, &second], 1, &expected).is_err());
        Ok(())
    }

    #[test]
    fn health_reads_bind_the_invoke_id_enabled_block_dataset_and_clock() -> AnyhowResult<()> {
        let tlv = |tag, value: &[u8]| {
            assert!(value.len() < 128);
            [[tag, value.len() as u8].as_slice(), value].concat()
        };
        let mut body = tlv(0x8a, b"Report2");
        body.extend(tlv(0x83, &[0xff]));
        body.extend(tlv(0x83, &[0]));
        body.extend(tlv(0x8a, b"Bench6LD0/LLN0$Signals2"));
        for tag in [0x86, 0x84, 0x86, 0x86, 0x84, 0x86, 0x83] {
            body.extend(tlv(tag, &[1]));
        }
        for tag in [0xa2, 0xa1, 0xa4] {
            body = tlv(tag, &body);
        }
        let mut data = tlv(0xa1, &[tlv(2, &[5, 1]), body].concat());
        data = tlv(0x61, &tlv(0x30, &[tlv(2, &[3]), tlv(0xa0, &data)].concat()));
        let mut packet = vec![1, 0, 1, 0];
        packet.extend_from_slice(&data);
        let response = mms(&packet)?;
        let expected = HealthRead {
            invoke: 1281,
            block: 2,
            at: 200,
        };
        check_health(response, 6, &expected, 201)?;
        assert!(check_health(response, 6, &expected, 199).is_err());
        assert!(check_health(response, 7, &expected, 201).is_err());
        assert!(check_health(
            response,
            6,
            &HealthRead {
                block: 1,
                ..expected
            },
            201
        )
        .is_err());
        assert!(check_health(
            response,
            6,
            &HealthRead {
                invoke: 1282,
                ..expected
            },
            201
        )
        .is_err());
        let mut wrong = response.to_vec();
        wrong[0] = 0xa3;
        assert!(check_health(&wrong, 6, &expected, 201).is_err());
        let mut disabled = response.to_vec();
        let flag = disabled
            .iter()
            .position(|&x| x == 0xff)
            .context("test RptEna")?;
        disabled[flag] = 0;
        assert!(check_health(&disabled, 6, &expected, 201).is_err());
        for n in 0..packet.len() {
            assert!(mms(&packet[..n]).is_err());
        }
        packet.push(0);
        assert!(mms(&packet).is_err());
        Ok(())
    }

    #[test]
    fn host_read_ahead_is_distinct_from_completing_a_report() -> AnyhowResult<()> {
        let mut rows = b"NGRCB002".to_vec();
        for (kind, offset, at) in [
            (3, 1, 7),
            (4, 1, 8),
            (5, 10, 9),
            (1, 25u64, 10u64),
            (2, 20, 12),
            (1, 200, 19),
            (2, 70, 22),
            (2, 200, 26),
        ] {
            rows.push(kind);
            rows.extend_from_slice(&offset.to_le_bytes());
            rows.extend_from_slice(&at.to_le_bytes());
        }
        let rx = Receiver::decode(&rows)?;
        assert_eq!(rx.span(21, 70)?, [10, 19, 22]);
        assert_eq!(rx.span(71, 200)?, [19, 19, 26]);
        assert!(rx.span(21, 200).is_err());
        assert!(rx.span(72, 200).is_err());
        assert!(rx.span(21, 69).is_err());
        let mut wrong = rows.clone();
        wrong[8] = 1;
        assert!(Receiver::decode(&wrong).is_err());
        let mut excess = b"NGRCB002".to_vec();
        excess.extend_from_slice(&rows[8..8 + 3 * 17]);
        for i in 1..=4092_u64 {
            excess.push(1);
            excess.extend_from_slice(&(10 + i).to_le_bytes());
            excess.extend_from_slice(&(10 + i).to_le_bytes());
        }
        excess.push(2);
        excess.extend_from_slice(&4102_u64.to_le_bytes());
        excess.extend_from_slice(&4103_u64.to_le_bytes());
        assert!(Receiver::decode(&excess).is_ok());
        excess.push(1);
        excess.extend_from_slice(&4103_u64.to_le_bytes());
        excess.extend_from_slice(&4104_u64.to_le_bytes());
        assert!(Receiver::decode(&excess).is_err());
        assert!(Receiver::decode(&rows[..rows.len() - 1]).is_err());
        let at = rows.len() - 16;
        rows[at..at + 8].copy_from_slice(&201u64.to_le_bytes());
        assert!(Receiver::decode(&rows).is_err());
        Ok(())
    }

    #[test]
    fn forwarding_receipts_bind_partial_writes_to_complete_original_bytes() -> AnyhowResult<()> {
        let input = [chunk(10, b"ab"), chunk(15, b"cdef")].concat();
        let frames = [chunk(11, b"a"), chunk(16, b"bcde"), chunk(19, b"f")].concat();
        let reads = Transfer::decode(&input, 10, 19)?;
        let writes = Transfer::decode(&frames, 10, 19)?;
        reads.check_forward(&writes)?;
        assert_eq!(reads.at(2)?, 10);
        assert_eq!(writes.at(2)?, 16);
        for wrong in [
            chunk(14, b"abcdef"),
            chunk(19, b"abcdEf"),
            chunk(19, b"abc"),
        ] {
            assert!(reads
                .check_forward(&Transfer::decode(&wrong, 10, 19)?)
                .is_err());
        }
        assert!(Transfer::decode(&input[..input.len() - 1], 10, 19).is_err());
        assert!(Transfer::decode(&frames, 10, 18).is_err());
        Ok(())
    }

    #[test]
    fn member_reference_cannot_move_across_the_block_boundary() -> AnyhowResult<()> {
        let name = b"Bench3LD0/GGIO1$MX$Block63$s3";
        let data = [[0x8a, name.len() as u8].as_slice(), name].concat();
        let mut seen = [false; 1000];
        assert!(members(&data, 3, 1, &mut seen).is_err());
        assert!(members(&data, 2, 2, &mut seen).is_err());
        assert_eq!(members(&data, 3, 2, &mut seen)?, 1);
        assert!(seen[250]);
        assert!(members(&data, 3, 2, &mut seen).is_err());
        Ok(())
    }
}
