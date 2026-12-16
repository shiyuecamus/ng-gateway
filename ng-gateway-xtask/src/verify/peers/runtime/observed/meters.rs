//! Reconcile the registered meter journeys against the original service responses.
//! These readers have no wire encoder and never generate a reply.
use crate::verify::evidence::{decode, records};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, path::Path};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ready {
    port: u16,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Meter {
    profile: String,
    fault: String,
    reads: usize,
    writes: u64,
    active: u32,
    requests: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Water {
    port: u16,
    terminal: Meter,
}

pub(super) fn water(path: &Path) -> AnyhowResult<Value> {
    let (mut ready, mut terminal) = (None, None);
    records(path, |line, text| {
        match line {
            1 => ready = Some(decode::<Ready>(text.as_bytes())?.port),
            2 => terminal = Some(decode(text.as_bytes())?),
            _ => anyhow::bail!("Extra CJ/T188 service result"),
        }
        Ok(())
    })?;
    Ok(serde_json::to_value(Water {
        port: ready.context("Missing meter launch")?,
        terminal: terminal.context("Missing CJ/T188 shutdown")?,
    })?)
}

pub(super) fn read_water(args: &[&str], payload: &Value) -> AnyhowResult<()> {
    let ["--profile", selected] = args else {
        anyhow::bail!("No CJ/T188 profile")
    };
    let Water {
        port,
        terminal: meter,
    } = Water::deserialize(payload)?;
    // The independent fixture retains the first 32 original requests.
    ensure!(
        port > 0
            && meter.profile == *selected
            && meter.fault == "normal"
            && meter.active == 0
            && meter.reads > 0
            && meter.writes == 0
            && meter.requests.len() == meter.reads.min(32),
        "Wrong or unretired CJ/T188 observations"
    );
    let prefix = match *selected {
        "standard2004" | "yiduWaterV12" => "6810010000000000000103901f",
        "standard2018" => "68100100000000000001031f90",
        _ => anyhow::bail!("Unknown water meter profile"),
    };
    for request in &meter.requests {
        let mut frame = [0u8; 16];
        hex::decode_to_slice(request, &mut frame)?;
        ensure!(
            request.starts_with(prefix)
                && frame[15] == 0x16
                && frame[14] == frame[..14].iter().copied().fold(0u8, u8::wrapping_add),
            "Wrong profile, address or checksum in CJ/T188 request"
        );
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Action {
    control: u8,
    data_bytes: u8,
    acknowledged: bool,
    applied: bool,
    fault: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    di: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pattern: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Final {
    reads: u64,
    writes: u32,
    active_connections: u32,
    controls: BTreeMap<String, u32>,
    values: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Record {
    Ready {
        port: u16,
        version: u16,
    },
    Read {
        di: u32,
        value: String,
    },
    Continuation {
        di: u32,
        #[serde(deserialize_with = "Option::deserialize")]
        sequence: Option<u8>,
    },
    Write {
        di: u32,
        value: String,
    },
    Rejected {
        di: u32,
        control: u8,
    },
    Freeze(Action),
    ClearMaximum(Action),
    ClearMeter(Action),
    ClearEvents(Action),
    ConnectionClosed {
        active_connections: u32,
    },
    Final(Final),
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Electric {
    port: u16,
    edition: u16,
    complete: u64,
    sequenced: u64,
    rejected_reads: u64,
    rejected_writes: u64,
    last_close: Option<u32>,
    writes: Vec<String>,
    actions: Vec<(String, Action)>,
    terminal: Option<Final>,
}

impl Electric {
    fn identifier(&self) -> AnyhowResult<u32> {
        match self.edition {
            1997 => Ok(0x9010),
            2007 => Ok(0x100),
            _ => anyhow::bail!("Unexpected DL/T645 edition"),
        }
    }

    fn action(&mut self, role: &str, action: Action) -> AnyhowResult<()> {
        ensure!(self.actions.len() < 5, "Repeated meter control");
        self.actions.push((role.to_owned(), action));
        Ok(())
    }
}

/// Pair the two parts while the uncompressed stream still belongs to this child.
pub(super) fn electric(path: &Path) -> AnyhowResult<Value> {
    let mut proof = Electric::default();
    let mut cleared = false;
    let mut pending = None;
    records(path, |line, text| {
        let record = decode::<Record>(text.as_bytes())?;
        if line == 1 {
            let Record::Ready { port, version } = record else {
                anyhow::bail!("No DL/T645 launch")
            };
            proof.port = port;
            proof.edition = version;
            return Ok(());
        }
        let id = proof.identifier()?;
        ensure!(
            proof.terminal.is_none()
                && (pending.is_none() || matches!(record, Record::Continuation { .. })),
            "Overlapping, incomplete or post-terminal meter response"
        );
        match record {
            Record::Read { di, value } => {
                let expected = if cleared {
                    "00000000"
                } else {
                    proof.writes.last().map_or("34120000", String::as_str)
                };
                ensure!(
                    di == id && value == expected,
                    "Read value precedes its write or belongs to another meter"
                );
                pending = Some(di);
            }
            Record::Continuation { di, sequence } => {
                ensure!(
                    pending.take() == Some(di) && sequence == (proof.edition == 2007).then_some(1),
                    "Unowned or misnumbered follow-up read"
                );
                proof.complete += 1;
                proof.sequenced += u64::from(sequence.is_some());
            }
            Record::Rejected { di, control } => {
                let (rejected, read, write) = if proof.edition == 2007 {
                    (u32::MAX, 0x11, 0x14)
                } else {
                    (0xffff, 1, 4)
                };
                ensure!(
                    di == rejected && (control == read || control == write),
                    "Unregistered meter rejection"
                );
                if control == read {
                    proof.rejected_reads += 1;
                } else {
                    proof.rejected_writes += 1;
                }
            }
            Record::Write { di, value } => {
                ensure!(
                    di == id && proof.complete > 0 && !cleared && proof.writes.len() < 2,
                    "Wrong or repeated meter write"
                );
                proof.writes.push(value);
            }
            Record::Freeze(row) => proof.action("freeze", row)?,
            Record::ClearMaximum(row) => proof.action("clearMaximum", row)?,
            Record::ClearMeter(row) => {
                proof.action("clearMeter", row)?;
                cleared = true;
            }
            Record::ClearEvents(row) => proof.action("clearEvents", row)?,
            Record::ConnectionClosed { active_connections } => {
                proof.last_close = Some(active_connections)
            }
            Record::Final(row) => proof.terminal = Some(row),
            Record::Ready { .. } => anyhow::bail!("Repeated meter launch"),
        }
        Ok(())
    })?;
    ensure!(
        pending.is_none() && proof.terminal.is_some(),
        "Unfinished DL/T645 stream"
    );
    Ok(serde_json::to_value(proof)?)
}

pub(super) fn read_electric(args: &[&str], payload: &Value) -> AnyhowResult<()> {
    let ["--version", version, "--port", port, "--control-fault", fault] = args else {
        anyhow::bail!("Missing DL/T645 scenario")
    };
    let proof = Electric::deserialize(payload)?;
    let terminal = proof.terminal.as_ref().context("Missing meter terminal")?;
    let id = proof.identifier()?;
    let confirmed = match (proof.edition, *fault) {
        (1997, "normal") | (2007, "silent") => false,
        (2007, "normal") => true,
        _ => anyhow::bail!("Unregistered DL/T645 control outcome"),
    };
    ensure!(
        proof.edition == version.parse::<u16>()?
            && proof.port > 0
            && proof.port == port.parse::<u16>()?
            && proof.complete > 0
            && terminal.reads == proof.complete
            && proof.sequenced
                == if proof.edition == 2007 {
                    proof.complete
                } else {
                    0
                }
            && proof.rejected_reads > 0
            && proof.rejected_writes == 1
            && proof.last_close == Some(0)
            && terminal.active_connections == 0
            && proof.writes == ["00100000", "00150000"]
            && terminal.writes == 2
            && terminal.values.len() == 1
            && terminal
                .values
                .get(&id.to_string())
                .is_some_and(|s| s == if confirmed { "00000000" } else { "00150000" }),
        "Different DL/T645 continuation, physical writes, last value or retirement"
    );
    let expected: &[(&str, u8, u8, Option<u32>)] = if confirmed {
        &[
            ("freeze", 0x16, 4, None),
            ("clearMaximum", 0x19, 8, None),
            ("clearEvents", 0x1b, 12, Some(0x030001ff)),
            ("clearEvents", 0x1b, 12, Some(u32::MAX)),
            ("clearMeter", 0x1a, 8, None),
        ]
    } else if proof.edition == 1997 {
        &[("clearMaximum", 0x10, 0, None)]
    } else {
        &[("clearMaximum", 0x19, 8, None)]
    };
    ensure!(
        proof.actions.len() == expected.len(),
        "Missing or repeated meter control"
    );
    let mut counts = BTreeMap::new();
    for ((actual, row), &(name, control, bytes, di)) in proof.actions.iter().zip(expected) {
        ensure!(
            actual == name
                && row.control == control
                && row.data_bytes == bytes
                && row.di == di
                && row.pattern.as_deref() == (name == "freeze").then_some("99999999")
                && row.fault == *fault
                && row.applied
                && row.acknowledged == confirmed,
            "Wrong control, applied state or acknowledgement for {name}"
        );
        *counts.entry(name.to_owned()).or_insert(0u32) += 1;
    }
    ensure!(
        terminal.controls == counts,
        "Control effects disagree with terminal memory"
    );
    Ok(())
}
