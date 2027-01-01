//! Independent linear health-read witness for MMS. This fixture accepts one
//! short-form Read service and no other application exchanges.
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn expected_read(domain: &str, variable: &str) -> AnyhowResult<Vec<u8>> {
    let mut service = Vec::new();
    for name in [domain, variable] {
        service.extend([0x1a, u8::try_from(name.len())?]);
        service.extend_from_slice(name.as_bytes());
    }
    for tag in [0xa1, 0xa0, 0x30, 0xa0, 0xa1, 0xa4] {
        ensure!(service.len() < 128, "Long form in fixed read fixture");
        let mut parent = Vec::with_capacity(2 + service.len());
        parent.extend([tag, u8::try_from(service.len())?]);
        parent.extend(service);
        service = parent;
    }
    Ok(service)
}

pub(super) fn field<'a>(bytes: &mut &'a [u8], tag: u8) -> AnyhowResult<&'a [u8]> {
    let (head, mut rest) = bytes.split_first_chunk::<2>().context("Short BER header")?;
    ensure!(
        head[0] == tag,
        "Expected tag {tag:#x}, received {:#x}",
        head[0]
    );
    let length = match head[1] {
        n @ 0..=127 => usize::from(n),
        n @ 0x81..=0x83 => {
            let (size, data) = rest
                .split_at_checked(usize::from(n & 127))
                .context("Truncated BER length")?;
            rest = data;
            size.iter().fold(0usize, |a, b| (a << 8) | usize::from(*b))
        }
        _ => anyhow::bail!("Unsupported length in the fixed station response"),
    };
    let (content, tail) = rest
        .split_at_checked(length)
        .context("Incomplete presentation or MMS field")?;
    *bytes = tail;
    Ok(content)
}

pub(super) fn only(mut input: &[u8], tag: u8) -> AnyhowResult<&[u8]> {
    let content = field(&mut input, tag)?;
    ensure!(input.is_empty(), "Extra bytes after tag {tag:#x}");
    Ok(content)
}

pub(super) fn mms(input: &[u8]) -> AnyhowResult<&[u8]> {
    let presentation = input
        .strip_prefix(&[1, 0, 1, 0])
        .context("Missing session data transfer")?;
    let mut list = only(only(presentation, 0x61)?, 0x30)?;
    ensure!(field(&mut list, 2)? == [3], "Wrong MMS context");
    only(list, 0xa0)
}

pub(super) fn invoke_id(input: &mut &[u8]) -> AnyhowResult<u32> {
    let id = field(input, 2)?;
    ensure!(
        (1..=4).contains(&id.len())
            && id[0] & 0x80 == 0
            && (id[0] != 0 || id.get(1).is_some_and(|b| b & 0x80 != 0)),
        "Invalid health invoke ID"
    );
    Ok(id
        .iter()
        .fold(0u32, |value, &byte| (value << 8) | u32::from(byte)))
}

fn invoke(packet: &[u8], service: &[u8]) -> AnyhowResult<u32> {
    ensure!(
        packet.starts_with(&[3, 0])
            && packet.get(4..7) == Some(&[2, 240, 128])
            && usize::from(u16::from_be_bytes([packet[2], packet[3]])) == packet.len(),
        "Not a complete data transfer"
    );
    let mut request = only(mms(&packet[7..])?, 0xa0)?;
    let id = invoke_id(&mut request)?;
    ensure!(
        request == service,
        "Unexpected upstream application service"
    );
    Ok(id)
}

pub(super) struct HealthRead {
    pub invoke: u32,
    pub block: usize,
    pub at: u64,
}

pub(super) struct Sweep {
    pub proof: Value,
    pub reads: Vec<HealthRead>,
}

pub(super) fn audit(input: &[u8], lane: usize, width: usize, since: u64) -> AnyhowResult<Sweep> {
    ensure!(
        width > 0 && width <= 4000 && width.is_multiple_of(250),
        "Invalid MMS station width"
    );
    let group = width / 250;
    let services = (1..=group)
        .map(|id| expected_read(&format!("Bench{lane}LD0"), &format!("LLN0$RP$Events{id}")))
        .collect::<AnyhowResult<Vec<_>>>()?;
    let mut remaining = input;
    let mut checks = 0;
    let mut last = 0;
    let mut last_request = since;
    let mut previous = since;
    let mut intervals = Vec::new();
    let mut reads = Vec::new();
    while !remaining.is_empty() {
        let (timestamp, frame) = remaining
            .split_first_chunk::<8>()
            .context("Partial audit timestamp")?;
        let at = u64::from_le_bytes(*timestamp);
        let length = u16::from_be_bytes(frame.get(2..4).context("Short TPKT")?.try_into()?);
        let (packet, body) = frame
            .split_at_checked(usize::from(length))
            .context("Partial upstream TPKT")?;
        let id = invoke(packet, &services[checks % group])?;
        ensure!(
            id > last && at >= last_request,
            "Unexpected MMS invoke replay or clock reversal"
        );
        if checks % group == 0 {
            let dt = at - previous;
            // The supervisor schedules health checks every 30s. Allow 100ms
            // of timestamp jitter at the relay, never an extra sweep.
            ensure!(dt >= 29_900_000_000, "Extra or early MMS source read");
            intervals.push(dt);
            previous = at;
        }
        last = id;
        last_request = at;
        reads.push(HealthRead {
            invoke: id,
            block: checks % group + 1,
            at,
        });
        checks += 1;
        remaining = body;
    }
    ensure!(checks % group == 0, "Incomplete MMS health cycle");
    Ok(Sweep {
        reads,
        proof: json!({"wire_bytes":input.len()-checks*8,"requests":checks,"intervals_ns":intervals,
        "raw_sha256":hex::encode(Sha256::digest(input))}),
    })
}

/// One independently observed station-to-relay TPKT. These are userspace read
/// times, not the kernel receive time or the instant the gateway handled data.
#[derive(serde::Serialize)]
pub(super) struct Arrival {
    pub first_read_ns: u64,
    pub frame_complete_ns: u64,
    block: usize,
    tpkt_bytes: usize,
    sha256: String,
}

impl Arrival {
    pub(super) fn verify(
        input: &[u8],
        lane: usize,
        blocks: usize,
        applied: u64,
        committed: u64,
    ) -> AnyhowResult<Self> {
        let (first, rest) = input
            .split_first_chunk::<8>()
            .context("Missing first read time")?;
        let (last, frame) = rest
            .split_first_chunk::<8>()
            .context("Missing frame completion time")?;
        let first_read_ns = u64::from_le_bytes(*first);
        let frame_complete_ns = u64::from_le_bytes(*last);
        ensure!(applied<=first_read_ns && first_read_ns<=frame_complete_ns && frame_complete_ns<=committed,
            "Inconsistent inbound report times for lane {lane}: {applied}/{first_read_ns}/{frame_complete_ns}/{committed}");
        let header = frame
            .first_chunk::<7>()
            .context("Missing report TPKT header")?;
        ensure!(
            header.starts_with(&[3, 0])
                && header[4..6] == [2, 240]
                && usize::from(u16::from_be_bytes([header[2], header[3]])) == frame.len(),
            "Incomplete report TPKT"
        );
        Ok(Self {
            first_read_ns,
            frame_complete_ns,
            block: Self::report_prefix(&frame[7..], lane, blocks)?,
            tpkt_bytes: frame.len(),
            sha256: hex::encode(Sha256::digest(input)),
        })
    }

    pub(super) fn report_block(pdu: &[u8], lane: usize, blocks: usize) -> AnyhowResult<usize> {
        let mut report = only(only(pdu, 0xa3)?, 0xa0)?;
        let name = only(field(&mut report, 0xa1)?, 0x80)?;
        ensure!(name == b"RPT", "Unrelated MMS unconfirmed service");
        let mut fields = only(report, 0xa0)?;
        let id = field(&mut fields, 0x8a)?;
        let block = Self::report_prefix(pdu, lane, blocks)?;
        ensure!(
            id == format!("Report{block}").as_bytes(),
            "Wrong report identity"
        );
        Ok(block)
    }

    // A first TPKT can end before the full BER body. Cross-check this
    // independent prefix witness against the complete PDU in report_block.
    fn report_prefix(payload: &[u8], lane: usize, blocks: usize) -> AnyhowResult<usize> {
        // The registered unconfirmed InformationReport encodes RPT, followed
        // by the report id and the named data set, before any public samples.
        let prefix = &payload[..payload.len().min(185)];
        let signature = b"\xa1\x05\x80\x03RPT\xa0";
        let at = prefix
            .windows(signature.len())
            .position(|w| w == signature)
            .context("First inbound TPKT was not an MMS report")?;
        let fields = &prefix[at + signature.len()..];
        let mut matched = None;
        for block in 1..=blocks {
            let id = format!("Report{block}");
            let dataset = format!("Bench{lane}LD0/LLN0$Signals{block}");
            let has_string = |s: &str| {
                fields.windows(s.len() + 2).any(|word| {
                    word[0] == 0x8a && usize::from(word[1]) == s.len() && &word[2..] == s.as_bytes()
                })
            };
            if has_string(&id) && has_string(&dataset) {
                ensure!(matched.replace(block).is_none(), "Ambiguous first report");
            }
        }
        matched.context("Wrong RCB or station in inbound report")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_report_belongs_to_this_station_and_precedes_its_first_commit() -> AnyhowResult<()> {
        let mut frame = vec![3, 0, 0, 0, 2, 240, 0x80, 0xa3, 0x31, 0xa0, 0x2f];
        frame.extend_from_slice(b"\xa1\x05\x80\x03RPT\xa0\x26\x8a\x07Report1");
        let set = b"Bench0LD0/LLN0$Signals1";
        frame.extend_from_slice(&[0x8a, u8::try_from(set.len())?]);
        frame.extend_from_slice(set);
        let size = u16::try_from(frame.len())?;
        frame[2..4].copy_from_slice(&size.to_be_bytes());
        let mut row = 15u64.to_le_bytes().to_vec();
        row.extend_from_slice(&16u64.to_le_bytes());
        row.extend_from_slice(&frame);
        let arrival = Arrival::verify(&row, 0, 4, 14, 17)?;
        assert_eq!(
            (
                arrival.first_read_ns,
                arrival.frame_complete_ns,
                arrival.block
            ),
            (15, 16, 1)
        );
        for (lane, start, end) in [(1, 14, 17), (0, 16, 17), (0, 14, 15)] {
            assert!(Arrival::verify(&row, lane, 4, start, end).is_err());
        }
        row.pop();
        assert!(Arrival::verify(&row, 0, 4, 14, 17).is_err());
        Ok(())
    }

    /// Wrap the fixed libiec61850 MMS original in a context-3 data transfer.
    fn transfer(pdu: &[u8]) -> AnyhowResult<Vec<u8>> {
        let n = u8::try_from(pdu.len())?;
        ensure!(n < 110, "fixture is not short form");
        let mut packet = vec![
            3,
            0,
            0,
            n + 20,
            2,
            240,
            128,
            1,
            0,
            1,
            0,
            0x61,
            n + 7,
            0x30,
            n + 5,
            2,
            1,
            3,
            0xa0,
            n,
        ];
        packet.extend_from_slice(pdu);
        Ok(packet)
    }

    #[test]
    fn independent_captured_service_and_unexpected_station_are_distinguishable() -> AnyhowResult<()>
    {
        // Captured by libiec61850 in tests/fixtures/mms_peer_vectors.txt.
        let known=hex::decode("a02e020103a429a127a0253023a021a11f1a1053616d706c65494544446576696365311a0b4c4c4e30245354244d6f64")?;
        let packet = transfer(&known)?;
        assert_eq!(
            invoke(&packet, &expected_read("SampleIEDDevice1", "LLN0$ST$Mod")?)?,
            3
        );
        assert!(invoke(&packet, &expected_read("SampleIEDDevice2", "LLN0$ST$Mod")?).is_err());
        for offset in [3, 7, 13, 17, 20, 21, 22, 23, 24] {
            let mut changed = packet.clone();
            changed[offset] = 0;
            assert!(invoke(&changed, &expected_read("SampleIEDDevice1", "LLN0$ST$Mod")?).is_err());
        }
        Ok(())
    }

    #[test]
    fn extra_sweeps_wrong_members_old_invocations_and_short_reads_fail_closed() -> AnyhowResult<()>
    {
        // One fixed, single-variable confirmed Read on Bench0LD0/LLN0$RP$Events1.
        let original=hex::decode("0300003402f080a02b020101a426a124a0223020a01ea11c1a0942656e6368304c44301a0f4c4c4e30245250244576656e747331")?;
        assert_eq!(original.len(), 52);
        let framed = transfer(&original[7..])?;
        let packet = |at: u64, invoke, member| {
            let mut bytes = at.to_le_bytes().to_vec();
            bytes.extend_from_slice(&framed);
            bytes[8 + 24] = invoke;
            bytes[8 + framed.len() - 1] = b'0' + member;
            bytes
        };
        let start = 1_000_000_000;
        let mut valid = packet(start + 30_000_000_000, 1, 1);
        assert_eq!(audit(&valid, 0, 250, start)?.proof["requests"], 1);
        assert!(audit(&valid, 1, 250, start).is_err());
        assert!(audit(&valid, 0, 500, start).is_err());
        assert!(audit(&valid[..valid.len() - 1], 0, 250, start).is_err());
        assert!(audit(&valid, 0, 250, start + 200_000_000).is_err());
        let issued = start + 60_000_000_000;
        for other in [
            packet(issued, 1, 1),
            packet(issued, 2, 2),
            packet(issued - 1_000_000_000, 2, 1),
        ] {
            let mut invalid = valid.clone();
            invalid.extend(other);
            assert!(audit(&invalid, 0, 250, start).is_err());
        }
        valid.extend(packet(issued, 2, 1));
        assert_eq!(audit(&valid, 0, 250, start)?.proof["requests"], 2);
        Ok(())
    }
}
