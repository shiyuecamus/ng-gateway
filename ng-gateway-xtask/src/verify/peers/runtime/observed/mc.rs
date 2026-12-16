//! Review only the MC browser fixture's documented word and bit operations.
//! The independent process owns all framing, device memory and responses.
use crate::verify::evidence::{decode, records};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

// The native kernel journey configures maxBytesPerFrame for both directions.
const MAX_FRAME_BYTES: usize = 256;
const BATCH_READ: u16 = 0x0401;
const BATCH_WRITE: u16 = 0x1401;
const ONE_E_RANGE: u16 = 0xc051;
const SLMP_RANGE: u16 = 0xc056;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Listener {
    port: u16,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct End {
    d100: u16,
    d120: u16,
    d121: u16,
    lt0: String,
    active_connections: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Exchange {
    family: String,
    command: u16,
    subcommand: u16,
    request_hex: String,
    response_hex: String,
    status: u16,
    implementation: String,
}

impl Exchange {
    fn contents(bytes: &[u8]) -> AnyhowResult<&[u8]> {
        let [0, 0xff, 0xff, 3, 0, lo, hi, body @ ..] = bytes else {
            anyhow::bail!("Wrong MC route")
        };
        ensure!(
            usize::from(u16::from_le_bytes([*lo, *hi])) == body.len(),
            "Truncated or extended MC command or reply"
        );
        Ok(body)
    }

    /// Match each 4E reply to its own request. A different socket may reuse the serial.
    fn check(&self) -> AnyhowResult<()> {
        ensure!(
            self.request_hex.len() <= 2 * MAX_FRAME_BYTES
                && self.response_hex.len() <= 2 * MAX_FRAME_BYTES,
            "Oversized MC exchange"
        );
        let request = hex::decode(&self.request_hex)?;
        let response = hex::decode(&self.response_hex)?;
        let (end_code, implementation) = match self.family.as_str() {
            "1e" => {
                let (&operation, _) = request.split_first().context("No A-compatible request")?;
                ensure!(
                    operation <= 3
                        && request.len() == if operation >= 2 { 14 } else { 12 }
                        && self.command
                            == if operation >= 2 {
                                BATCH_WRITE
                            } else {
                                BATCH_READ
                            }
                        && self.subcommand == u16::from(operation & 1 == 0)
                        && response.first() == Some(&(operation | 0x80)),
                    "Mismatched 1E reply"
                );
                let status = match response.get(1..) {
                    Some([0, ..]) => 0,
                    Some([0x5b, 0x51]) => ONE_E_RANGE,
                    _ => anyhow::bail!("Different 1E error"),
                };
                (status, "manual-1e")
            }
            "3e" | "4e" => {
                let route = if self.family == "4e" {
                    ensure!(
                        request.starts_with(&[0x54, 0])
                            && response.starts_with(&[0xd4, 0])
                            && request
                                .get(2..6)
                                .is_some_and(|id| Some(id) == response.get(2..6)),
                        "Foreign 4E serial"
                    );
                    6
                } else {
                    ensure!(
                        request.starts_with(&[0x50, 0]) && response.starts_with(&[0xd0, 0]),
                        "Wrong 3E header"
                    );
                    2
                };
                let request = Self::contents(&request[route..])?;
                let response = Self::contents(&response[route..])?;
                let command = 2; // The first word is the monitoring timer.
                ensure!(
                    request.len() >= command + 4
                        && response.len() >= 2
                        && request.get(command..command + 2)
                            == Some(self.command.to_le_bytes().as_slice())
                        && request.get(command + 2..command + 4)
                            == Some(self.subcommand.to_le_bytes().as_slice()),
                    "Unbound MC route or command"
                );
                (
                    u16::from_le_bytes([response[0], response[1]]),
                    "virtualmelsecr",
                )
            }
            _ => anyhow::bail!("Unknown MC family"),
        };
        ensure!(
            self.implementation == implementation && self.status == end_code,
            "Substituted MC implementation or status"
        );
        Ok(())
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Memory {
    port: u16,
    family: String,
    addressing: u16,
    words: u64,
    bits: u64,
    refused: u64,
    closed: u64,
    writes: Vec<Exchange>,
    terminal: Option<End>,
}

impl Memory {
    fn observe(&mut self, event: Exchange) -> AnyhowResult<()> {
        event.check()?;
        if self.family.is_empty() {
            self.family = event.family.clone();
            self.addressing = event.subcommand & !1;
        }
        ensure!(
            self.family == event.family && self.addressing == event.subcommand & !1,
            "Changed frame family or addressing"
        );
        let range = if event.family == "1e" {
            ONE_E_RANGE
        } else {
            SLMP_RANGE
        };
        match (event.command, event.subcommand & 1, event.status) {
            (BATCH_READ, 0, 0) => self.words += 1,
            (BATCH_READ, 1, 0) => self.bits += 1,
            (BATCH_READ, 0, status) if status == range => self.refused += 1,
            (BATCH_WRITE, 0, _) if self.writes.len() < 3 => self.writes.push(event),
            _ => anyhow::bail!("Unexpected MC operation, refusal or repeated write"),
        }
        Ok(())
    }
}

pub(super) fn capture(path: &Path) -> AnyhowResult<Value> {
    let mut memory = Memory::default();
    records(path, |line, text| {
        let (kind, row) = text.split_once(' ').context("Missing MC event type")?;
        ensure!(memory.terminal.is_none(), "MC event after retirement");
        match kind {
            "READY" if line == 1 => memory.port = decode::<Listener>(row.as_bytes())?.port,
            "EVENT" => memory.observe(decode(row.as_bytes())?)?,
            "CLOSED" => {
                let result = decode::<Value>(row.as_bytes())?;
                ensure!(
                    result["reason"].as_str().is_some_and(|s| !s.is_empty()),
                    "Unrecorded MC disconnect"
                );
                memory.closed += 1;
            }
            "FINAL" => memory.terminal = Some(decode(row.as_bytes())?),
            _ => anyhow::bail!("Unregistered MC service event"),
        }
        Ok(())
    })?;
    ensure!(memory.terminal.is_some(), "Missing MC shutdown");
    Ok(serde_json::to_value(memory)?)
}

pub(super) fn verify(args: &[&str], title: &str, payload: &Value) -> AnyhowResult<()> {
    let ["--frame", family, "--port", port] = args else {
        anyhow::bail!("Wrong MC selection")
    };
    let state = Memory::deserialize(payload)?;
    let end = state.terminal.as_ref().context("No final MC memory")?;
    let addressing = if title.starts_with("MC iQR/4e ") {
        2
    } else {
        0
    };
    ensure!(
        state.family == *family
            && state.port > 0
            && port.parse::<u16>()? == state.port
            && state.addressing == addressing
            && state.words > 0
            && state.bits > 0
            && state.refused > 0
            && state.writes.len() == 3
            && state.closed > 0
            && end.active_connections == 0
            && end.d100 == 15,
        "Missing MC reads, exact writes, refusal or connection retirement"
    );
    let range = if *family == "1e" {
        ONE_E_RANGE
    } else {
        SLMP_RANGE
    };
    // The three independent word-write observations are D100=10, D100=15,
    // and the rejected D9999=1. A replayed successful response cannot cover the refusal.
    for (row, (value, status)) in state.writes.iter().zip([(10, 0), (15, 0), (1, range)]) {
        row.check()?;
        let head = match (*family, addressing, status == 0) {
            ("1e", 0, true) => "6400000020440100",
            ("1e", 0, false) => "0f27000020440100",
            ("3e" | "4e", 0, true) => "640000a80100",
            ("3e" | "4e", 0, false) => "0f2700a80100",
            ("4e", 2, true) => "64000000a8000100",
            ("4e", 2, false) => "0f270000a8000100",
            _ => anyhow::bail!("Unexpected MC write format"),
        };
        ensure!(
            row.command == BATCH_WRITE
                && row.family == *family
                && row.status == status
                && row.subcommand == addressing
                && row.request_hex.ends_with(&format!("{head}{value:02x}00")),
            "Different MC write address, value or outcome"
        );
    }
    Ok(())
}
