//! External workbook producer. Neither headers nor example addresses come from a gateway library.

use anyhow::{bail, Result as AnyhowResult};
use rust_xlsxwriter::{Formula, Workbook, Worksheet};
use serde_json::json;
use std::io::{self, Write};

/// Emit one of the independently specified, fixed-size commissioning challenges.
pub(crate) fn write(mode: Option<&str>) -> AnyhowResult<()> {
    if let Some(case) = mode.and_then(|s| s.strip_prefix("action-")) {
        return action_rules(case);
    }
    if let Some(case) = mode.and_then(|s| s.strip_prefix("point-")) {
        return point_rules(case);
    }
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
    finish(&mut book, "device-points", "modbus")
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
    io::stdout()
        .lock()
        .write_all(&finish(&mut book, meta, "modbus")?)?;
    Ok(())
}

fn finish(book: &mut Workbook, meta: &str, driver: &str) -> AnyhowResult<Vec<u8>> {
    let headers = book.add_worksheet().set_name("__meta__")?;
    headers.set_hidden(true);
    for (index, pair) in [
        ["key", "value"],
        ["driver_type", driver],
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

/// Independent, fixed template rows for physical units, output modes and widths.
/// A review and its preview receive identical bytes, including boundary whitespace.
fn point_rules(case: &str) -> AnyhowResult<()> {
    let mut book = Workbook::new();
    let rows = book.add_worksheet_with_constant_memory()?;
    rows.write_row(0, 0, ["Name", "Key", "Type", "Data Type", "Access Mode"])?;
    let key = format!("check_{}", case.replace('-', "_"));
    let driver = if case.starts_with("bcd-") {
        rows.write_row(
            0,
            5,
            [
                "Data Identifier (DI)",
                "Numeric BCD width (bytes)",
                "Numeric BCD decimal places",
                "Numeric BCD sign bit",
                "Native BCD unit (1 for dimensionless)",
            ],
        )?;
        let unit = match case {
            "bcd-width" | "bcd-valid" => "kWh".to_string(),
            "bcd-short" => "表".repeat(21),
            "bcd-long" => "表".repeat(22),
            "bcd-space" => " kWh ".to_string(),
            _ => bail!("unknown BCD case"),
        };
        rows.write_row(
            1,
            0,
            [
                case,
                &key,
                "Telemetry",
                "Float64",
                "Read",
                "00000200",
                "1",
                if case == "bcd-width" { "3" } else { "2" },
                "Unsigned",
                &unit,
            ],
        )?;
        "dlt645"
    } else {
        rows.write_row(
            0,
            5,
            [
                "Object Group",
                "Index",
                "Output Control Mode",
                "CROB Count",
                "CROB On Time (ms)",
                "CROB Off Time (ms)",
            ],
        )?;
        let (ty, access, group, control, count) = match case {
            "bo-read" => ("Boolean", "Read", "Binary Output", "", ""),
            "bo-write" => (
                "UInt8",
                "Write",
                "Binary Output",
                "Select Before Operate",
                "1",
            ),
            "bo-mixed" => (
                "UInt8",
                "Read/Write",
                "Binary Output",
                "Select Before Operate",
                "",
            ),
            "bo-zero" => (
                "UInt8",
                "Write",
                "Binary Output",
                "Select Before Operate",
                "0",
            ),
            "bo-high" => (
                "UInt8",
                "Write",
                "Binary Output",
                "Select Before Operate",
                "255",
            ),
            "bo-over" => (
                "UInt8",
                "Write",
                "Binary Output",
                "Select Before Operate",
                "256",
            ),
            "octets" => ("String", "Read", "Octet String", "", ""),
            "octets-number" => ("UInt16", "Read", "Octet String", "", ""),
            "frozen" => ("UInt32", "Read", "Frozen Counter", "", ""),
            "frozen-text" => ("String", "Read", "Frozen Counter", "", ""),
            _ => bail!("unknown DNP3 point case"),
        };
        rows.write_row(
            1,
            0,
            [
                case,
                &key,
                "Telemetry",
                ty,
                access,
                group,
                "17",
                control,
                count,
            ],
        )?;
        if !count.is_empty() {
            rows.write_row(1, 9, ["1357", "2468"])?;
        }
        "dnp3"
    };
    io::stdout()
        .lock()
        .write_all(&finish(&mut book, "point", driver)?)?;
    Ok(())
}

/// Independent action rows, including cases valid in isolation but not in one command.
fn action_rules(case: &str) -> AnyhowResult<()> {
    let mut book = Workbook::new();
    let rows = book.add_worksheet_with_constant_memory()?;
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
        ],
    )?;
    let command = format!("cmd_{}", case.replace('-', "_"));
    let driver = if case.starts_with("meter-") {
        rows.write_row(
            0,
            6,
            [
                "Function Code",
                "Data Identifier (DI)",
                "Numeric BCD width (bytes)",
                "Numeric BCD decimal places",
                "Numeric BCD sign bit",
                "Native BCD unit (1 for dimensionless)",
            ],
        )?;
        let (function, kind) = match case {
            "meter-write" | "meter-width" => ("Write Data", "Float64"),
            "meter-freeze" => ("Freeze", "String"),
            "meter-freeze-bool" => ("Freeze", "Boolean"),
            "meter-clear" => ("Clear Meter", "Boolean"),
            "meter-clear-text" => ("Clear Meter", "String"),
            _ => bail!("unknown meter action"),
        };
        rows.write_row(1, 0, [case, &command, "Value", "value", kind])?;
        rows.write_boolean(1, 5, true)?;
        rows.write_string(1, 6, function)?;
        if function == "Write Data" {
            rows.write_row(
                1,
                7,
                [
                    "00000300",
                    "1",
                    if case == "meter-width" { "3" } else { "2" },
                    "Unsigned",
                    "kWh",
                ],
            )?;
        }
        "dlt645"
    } else {
        rows.write_row(
            0,
            6,
            [
                "Command Type",
                "Index",
                "Output Control Mode",
                "CROB Count",
                "CROB On Time (ms)",
                "CROB Off Time (ms)",
            ],
        )?;
        let (kind, operation, index, on) = match case {
            "relay" | "relay-mix" | "relay-pair" | "relay-duplicate" => {
                ("UInt8", "CROB", "5", "4294967295")
            }
            "relay-over" => ("UInt8", "CROB", "5", "4294967296"),
            "relay-wrong" => ("Boolean", "CROB", "5", "122"),
            "restart" => ("Boolean", "Warm Restart", "0", ""),
            "restart-address" => ("Boolean", "Warm Restart", "1", ""),
            "restart-wrong" => ("UInt8", "Cold Restart", "0", ""),
            "analog" => ("Int32", "Analog Output Command", "5", ""),
            _ => bail!("unknown DNP3 action"),
        };
        rows.write_row(1, 0, [case, &command, "First", "first", kind])?;
        rows.write_boolean(1, 5, true)?;
        rows.write_row(1, 6, [operation, index])?;
        if operation == "CROB" {
            rows.write_row(1, 8, ["Direct Operate", "1", on, "0"])?;
        } else if operation == "Analog Output Command" {
            rows.write_string(1, 8, "Direct Operate")?;
        }
        if matches!(case, "relay-mix" | "relay-duplicate" | "relay-pair") {
            rows.write_row(2, 0, [case, &command, "Second", "second", "UInt8"])?;
            rows.write_boolean(2, 5, true)?;
            rows.write_row(
                2,
                6,
                [
                    "CROB",
                    if case == "relay-duplicate" { "5" } else { "6" },
                    if case == "relay-mix" {
                        "Select Before Operate"
                    } else {
                        "Direct Operate"
                    },
                    "1",
                    "45",
                    "0",
                ],
            )?;
        }
        "dnp3"
    };
    io::stdout()
        .lock()
        .write_all(&finish(&mut book, "action", driver)?)?;
    Ok(())
}
