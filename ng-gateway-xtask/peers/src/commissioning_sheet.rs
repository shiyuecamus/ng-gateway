//! External workbook producer. Neither headers nor example addresses come from a gateway library.

use anyhow::{bail, Result as AnyhowResult};
use rust_xlsxwriter::{Formula, Workbook, Worksheet};
use serde_json::json;
use std::io::{self, Write};

/// Emit one of the independently specified, fixed-size commissioning challenges.
pub(crate) fn write(mode: Option<&str>) -> AnyhowResult<()> {
    if let Some(entity) = mode.and_then(|s| s.strip_prefix("edit-")) {
        return management(entity);
    }
    let mut workbook = Workbook::new();
    let sheet = workbook.add_worksheet_with_constant_memory()?;
    for (column, key) in [
        "kind",
        "device",
        "name",
        "key",
        "data_type",
        "unit",
        "access_mode",
        "address",
        "configuration",
    ]
    .into_iter()
    .enumerate()
    {
        sheet.write_string(0, u16::try_from(column)?, key)?;
    }
    let sequence = mode
        .and_then(|s| s.strip_prefix("group-"))
        .and_then(|n| n.parse::<u32>().ok())
        .filter(|i| *i < 10);
    match mode {
        Some("method") => {
            sheet.set_name("NG.opcua.v1")?;
            let owner = "nsu=urn:ng:a4:physical-device;s=PumpA";
            let method = "nsu=urn:ng:a4:physical-device;s=PumpA.Reset";
            let binding=json!({
                "kind":"opcua_method","signature":{
                    "server_uri":"urn:example:bench","object_id":owner,"method_id":method,"declaration":owner,
                    "inputs":[],"outputs":[],"types":[],"defaults":[]
                },"effect":{"kind":"nodes","nodes":["nsu=urn:ng:a4:physical-device;s=Second"]},"output_limit":2048
            }).to_string();
            sheet.write_row(
                1,
                0,
                [
                    "method",
                    owner,
                    "Reset pump",
                    "reset",
                    "",
                    "",
                    "1",
                    method,
                    &binding,
                ],
            )?;
        }
        Some(name)
            if sequence.is_some()
                || matches!(name, "station" | "large" | "formula" | "invalid-last") =>
        {
            sheet.set_name("NG.iec104.v1")?;
            let count = if name == "large" {
                100_000
            } else if sequence.is_some() {
                10_000
            } else {
                3
            };
            for ordinal in 1..=count {
                let number = sequence.unwrap_or_default() * 10_000 + ordinal;
                let label = format!("Breaker {number}");
                let key = format!("breaker_{number}");
                sheet.write_row(ordinal, 0, ["point", "4660", &label, &key, "0", "", "0"])?;
                if name == "formula" && ordinal == count {
                    sheet.write_formula(ordinal, 7, Formula::new("=1+2").set_result("3"))?;
                } else {
                    let address = if name == "invalid-last" && ordinal == count {
                        16_777_216
                    } else {
                        number
                    };
                    sheet.write_number(ordinal, 7, address)?;
                }
                sheet.write_number(ordinal, 8, 1)?;
            }
        }
        _ => bail!("Missing or unknown commissioning sheet scenario"),
    }
    let bytes = workbook.save_to_buffer()?;
    io::stdout().lock().write_all(&bytes)?;
    Ok(())
}

fn device_header(rows: &mut Worksheet) -> AnyhowResult<()> {
    rows.set_name("Device Points")?;
    rows.write_row(
        0,
        0,
        [
            "Device Name",
            "Device Type",
            "Slave ID",
            "Name",
            "Key",
            "Type",
            "Data Type",
            "Access Mode",
            "Function Code",
            "Address",
            "Quantity",
        ],
    )?;

    Ok(())
}

/// Identical 1000-register devices for the two registered schedules. Input
/// is fixed by the private verifier. Register words remain unsigned.
pub(crate) fn polling(lane: usize, units: u32) -> AnyhowResult<Vec<u8>> {
    if lane >= 10 || !matches!(units, 1 | 10) {
        bail!("Unregistered polling input");
    }
    let mut book = Workbook::new();
    let rows = book.add_worksheet_with_constant_memory()?;
    device_header(rows)?;
    for unit in 0..units {
        let station = format!("RTU_{lane}_{unit}");
        let number = (unit + 1).to_string();
        for address in 0..1000 {
            let key = format!("p_{lane}_{unit}_{}", address + 1);
            rows.write_row(
                unit * 1000 + address + 1,
                0,
                [
                    &station,
                    "libmodbus",
                    &number,
                    &key,
                    &key,
                    "Telemetry",
                    "UInt16",
                    "Read",
                    "Read Holding Registers",
                    &address.to_string(),
                    "1",
                ],
            )?;
        }
    }
    finish(&mut book, "device-points")
}

/// Only the fixed Modbus template cells used in the public edit workflow.
/// This author has no dependency on the host's schema or DTO code.
fn management(entity: &str) -> AnyhowResult<()> {
    let mut book = Workbook::new();
    let rows = book.add_worksheet_with_constant_memory()?;
    let meta = match entity {
        "device" => {
            rows.write_row(0, 0, ["Device Name", "Device Type", "Slave ID"])?;
            rows.write_row(1, 0, ["Panel B", "libmodbus", "2"])?;
            "device"
        }
        "point" => {
            rows.write_row(
                0,
                0,
                [
                    "Name",
                    "Key",
                    "Type",
                    "Data Type",
                    "Access Mode",
                    "Function Code",
                    "Address",
                    "Quantity",
                ],
            )?;
            rows.write_row(
                1,
                0,
                [
                    "Pressure",
                    "pressure",
                    "Telemetry",
                    "UInt16",
                    "Read",
                    "Read Holding Registers",
                    "32",
                    "1",
                ],
            )?;
            "point"
        }
        "action" => {
            rows.write_row(
                0,
                0,
                [
                    "Action Name",
                    "Command",
                    "Param Name",
                    "Param Key",
                    "Param Data Type",
                    "Required",
                    "Function Code",
                    "Address",
                    "Quantity",
                ],
            )?;
            for (index, key) in ["left", "right"].into_iter().enumerate() {
                let row = u32::try_from(index + 1)?;
                rows.write_row(row, 0, ["Align", "align", key, key, "UInt16"])?;
                rows.write_boolean(row, 5, true)?;
                rows.write_string(row, 6, "Write Single Register")?;
                rows.write_number(row, 7, 96 + row)?;
                rows.write_number(row, 8, 1)?;
            }
            "action"
        }
        "device-points" | "inconsistent" => {
            device_header(rows)?;
            for index in 0..3 {
                let station = if entity == "inconsistent" && index == 2 {
                    "2"
                } else {
                    "1"
                };
                rows.write_row(
                    index + 1,
                    0,
                    [
                        "Panel A",
                        "libmodbus",
                        station,
                        &format!("Register {index}"),
                        &format!("p_{index}"),
                        "Telemetry",
                        "UInt16",
                        "Read",
                        "Read Holding Registers",
                        &index.to_string(),
                        "1",
                    ],
                )?;
            }
            "device-points"
        }
        _ => bail!("unsupported edit workbook"),
    };
    io::stdout().lock().write_all(&finish(&mut book, meta)?)?;
    Ok(())
}

fn finish(book: &mut Workbook, meta: &str) -> AnyhowResult<Vec<u8>> {
    let headers = book.add_worksheet().set_name("__meta__")?;
    headers.set_hidden(true);
    for (index, pair) in [
        ["key", "value"],
        ["driver_type", "modbus"],
        ["boot_contract", "boot"],
        ["entity", meta],
        ["locale", "en-US"],
    ]
    .into_iter()
    .enumerate()
    {
        headers.write_row(u32::try_from(index)?, 0, pair)?;
    }
    Ok(book.save_to_buffer()?)
}
