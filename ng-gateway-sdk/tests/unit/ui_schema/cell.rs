//! Real XLSX decoding and canonical row validation, with no native driver or Gateway.

use super::{
    workbook::TemplateReadLimits, ControlRestriction, DriverEntityTemplate, DriverSchemas, Field,
    FlattenEntity, Json, Node, RowValidation, RuleValue, Rules, ScaledMaximum, TemplateMetadata,
    UiDataType, UiText, ValidationCode,
};
use crate::{error::DriverError, sdk::SDK_BOOT_CONTRACT};
use calamine::{Data, Reader, Xlsx};
use rust_xlsxwriter::{Format, Workbook};
use serde_json::json;
use std::{
    collections::BTreeSet,
    error::Error,
    io::{Cursor, Read, Write},
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

#[test]
fn explicit_native_restrictions_reject_unsupported_rows_without_reinterpreting_empty_schemas(
) -> TestResult {
    let legacy = json!({"channel":[],"device":[],"point":[],"action":[]});
    let generic: DriverSchemas = serde_json::from_value(legacy.clone())?;
    assert_eq!(serde_json::to_value(&generic)?, legacy);
    let read_only = DriverSchemas {
        control_restriction: Some(ControlRestriction::ReadOnly),
        ..Default::default()
    };
    let points = DriverSchemas {
        control_restriction: Some(ControlRestriction::PointsOnly),
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(&read_only)?["control_restriction"],
        "read_only"
    );
    assert_eq!(
        serde_json::to_value(&points)?["control_restriction"],
        "points_only"
    );
    let limits = TemplateReadLimits::default();
    for entity in [
        FlattenEntity::Point,
        FlattenEntity::DevicePoints,
        FlattenEntity::Action,
    ] {
        let mut book = Workbook::new();
        let sheet = book.add_worksheet();
        let expected = if entity == FlattenEntity::Action {
            sheet.write_row(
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
            sheet.write_row(1, 0, ["Write", "write", "Target", "target", "UInt16"])?;
            sheet.write_boolean(1, 5, true)?;
            1
        } else {
            let offset = if entity == FlattenEntity::DevicePoints {
                2
            } else {
                0
            };
            if offset > 0 {
                sheet.write_row(0, 0, ["Device Name", "Device Type"])?;
            }
            sheet.write_row(
                0,
                offset,
                ["Name", "Key", "Type", "Data Type", "Access Mode"],
            )?;
            for (i, access) in ["Read", "Write", "Read/Write", "1", "2"]
                .into_iter()
                .enumerate()
            {
                let row = u32::try_from(i + 1)?;
                if offset > 0 {
                    sheet.write_row(row, 0, ["Meter", "fixture"])?;
                }
                let key = format!("value_{i}");
                sheet.write_row(
                    row,
                    offset,
                    ["Reading", &key, "Telemetry", "UInt16", access],
                )?;
            }
            5
        };
        DriverEntityTemplate::append_meta_sheet(
            &mut book,
            &TemplateMetadata {
                driver_type: "fixture".into(),
                driver_version: None,
                boot_contract: SDK_BOOT_CONTRACT.into(),
                entity: entity.to_string(),
                locale: "en-US".into(),
            },
        )?;
        let raw = book.save_to_buffer()?;
        for driver in [&generic, &points, &read_only] {
            let parsed =
                driver.parse_template(Cursor::new(&raw), "fixture", entity, &limits, || Ok(()));
            if entity == FlattenEntity::Action && driver.control_restriction.is_some() {
                assert!(
                    matches!(parsed,Err(DriverError::CapabilityNotSupported{capability_id}) if capability_id=="action")
                );
                continue;
            }
            let data = parsed?;
            assert_eq!(data.rows.len(), expected);
            let report = data.template.validate_and_normalize_rows(
                data.rows,
                "en-US",
                &limits,
                || Ok(()),
            )?;
            if driver.control_restriction == Some(ControlRestriction::ReadOnly) {
                assert_eq!(report.rows.len(), 1);
                assert_eq!(report.rows[0].row_index, 2);
                assert_eq!(
                    report.errors.iter().map(|e| e.row).collect::<BTreeSet<_>>(),
                    BTreeSet::from([3, 4, 5, 6])
                );
            } else {
                assert_eq!(report.rows.len(), expected, "{entity} {:?}", report.errors);
                assert!(report.errors.is_empty());
            }
        }
    }
    Ok(())
}

/// Actual driver fields are optional; invalid nonempty input must still fail validation.
fn schemas(data_type: UiDataType) -> DriverSchemas {
    DriverSchemas {
        point: vec![Node::Field(Box::new(Field {
            path: "value".into(),
            label: crate::ui_text!(en = "Custom Value", zh = "自定义值"),
            data_type,
            default_value: None,
            order: None,
            ui: None,
            rules: None,
            when: None,
        }))],
        ..Default::default()
    }
}

/// Independently author a real scalar or formatted date, rather than call the mapper directly.
#[derive(Debug, Clone, Copy)]
enum Cell<'a> {
    Number(f64),
    Text(&'a str),
    Bool(bool),
    Empty,
    Date(f64),
}

fn workbook(schemas: &DriverSchemas, locale: &str, cells: &[Cell<'_>]) -> TestResult<Vec<u8>> {
    let template = schemas.build_template(FlattenEntity::Point, locale);
    let mut book = template.build_template_workbook(locale)?;
    let sheet = book.worksheet_from_index(0)?;
    for (index, column) in template.columns.iter().enumerate() {
        let index = u16::try_from(index)?;
        for (offset, cell) in cells.iter().enumerate() {
            let row = u32::try_from(offset + 1)?;
            match column.key.as_str() {
                "name" | "key" => {
                    sheet.write_string(row, index, format!("row-{row}"))?;
                }
                "type" => {
                    sheet.write_number(row, index, 1)?;
                }
                "data_type" => {
                    sheet.write_number(row, index, 4)?;
                }
                "access_mode" => {
                    sheet.write_number(row, index, 0)?;
                }
                "driver_config.value" => match cell {
                    Cell::Number(value) => {
                        sheet.write_number(row, index, *value)?;
                    }
                    Cell::Text(value) => {
                        sheet.write_string(row, index, *value)?;
                    }
                    Cell::Bool(value) => {
                        sheet.write_boolean(row, index, *value)?;
                    }
                    Cell::Date(value) => {
                        sheet.write_number_with_format(
                            row,
                            index,
                            *value,
                            &Format::new().set_num_format("yyyy-mm-dd hh:mm:ss"),
                        )?;
                    }
                    Cell::Empty => {}
                },
                _ => {}
            }
        }
    }
    DriverEntityTemplate::append_meta_sheet(
        &mut book,
        &TemplateMetadata {
            driver_type: "cell-fixture".into(),
            driver_version: None,
            boot_contract: SDK_BOOT_CONTRACT.into(),
            entity: "point".into(),
            locale: locale.into(),
        },
    )?;
    Ok(book.save_to_buffer()?)
}

fn validation(
    data_type: UiDataType,
    locale: &str,
    cells: &[Cell<'_>],
) -> TestResult<RowValidation> {
    let schemas = schemas(data_type);
    let bytes = workbook(&schemas, locale, cells)?;
    let parsed = schemas.parse_template(
        Cursor::new(bytes),
        "cell-fixture",
        FlattenEntity::Point,
        &TemplateReadLimits::default(),
        || Ok(()),
    )?;
    assert_eq!(parsed.rows.len(), cells.len());
    Ok(parsed.template.validate_and_normalize_rows(
        parsed.rows,
        locale,
        &TemplateReadLimits::default(),
        || Ok(()),
    )?)
}

#[test]
fn fractional_and_out_of_range_integer_xlsx_cells_are_not_truncated_or_saturated() -> TestResult {
    for locale in ["en-US", "zh-CN"] {
        for cell in [
            Cell::Number(1.5),
            Cell::Number(-1.25),
            Cell::Number(9_223_372_036_854_775_808.0),
            Cell::Number(-9_223_372_036_854_777_856.0),
        ] {
            let validation = validation(UiDataType::Integer, locale, &[cell])?;
            assert!(
                validation.rows.is_empty(),
                "accepted {cell:?}: {:?}",
                validation.rows
            );
            assert_eq!(validation.error_count, 1);
            assert!(matches!(
                validation.errors[0].code,
                ValidationCode::TypeMismatch
            ));
            assert_eq!(validation.errors[0].row, 2);
            assert_eq!(validation.errors[0].field, "driver_config.value");
        }
    }
    Ok(())
}

#[test]
fn optional_nonempty_invalid_scalar_text_is_a_type_error_instead_of_a_missing_value() -> TestResult
{
    for data_type in [UiDataType::Integer, UiDataType::Float, UiDataType::Boolean] {
        for locale in ["en-US", "zh-CN"] {
            for value in ["invalid", "null", "NaN", "inf", "-inf"] {
                let validation = validation(data_type.clone(), locale, &[Cell::Text(value)])?;
                assert!(
                    validation.rows.is_empty(),
                    "accepted {data_type:?}/{value}: {:?}",
                    validation.rows
                );
                assert_eq!(validation.error_count, 1);
                assert!(matches!(
                    validation.errors[0].code,
                    ValidationCode::TypeMismatch
                ));
            }
        }
    }
    Ok(())
}

#[test]
fn legitimate_scalar_coercions_and_optional_empty_cells_keep_their_values() -> TestResult {
    for (data_type, cases) in [
        (
            UiDataType::Integer,
            vec![
                (Cell::Number(0.0), Json::from(0)),
                (Cell::Number(-3.0), Json::from(-3)),
                (Cell::Number(i64::MIN as f64), Json::from(i64::MIN)),
                (Cell::Text("9223372036854775807"), Json::from(i64::MAX)),
                (Cell::Bool(true), Json::from(1)),
            ],
        ),
        (
            UiDataType::Float,
            vec![
                (Cell::Number(-1.25), Json::from(-1.25)),
                (Cell::Text(" 3.125 "), Json::from(3.125)),
                (Cell::Bool(false), Json::from(0.0)),
            ],
        ),
        (
            UiDataType::Boolean,
            vec![
                (Cell::Number(2.0), Json::Bool(true)),
                (Cell::Number(-1.0), Json::Bool(true)),
                (Cell::Number(0.0), Json::Bool(false)),
                (Cell::Text(" YES "), Json::Bool(true)),
                (Cell::Text("否"), Json::Bool(false)),
            ],
        ),
    ] {
        for locale in ["en-US", "zh-CN"] {
            for (cell, expected) in &cases {
                let validation = validation(data_type.clone(), locale, &[*cell])?;
                assert!(
                    validation.errors.is_empty(),
                    "{data_type:?}/{cell:?}: {:?}",
                    validation.errors
                );
                assert_eq!(validation.rows.len(), 1);
                assert_eq!(
                    DriverEntityTemplate::get_value_by_path(
                        &validation.rows[0].values,
                        "driver_config.value"
                    ),
                    Some(expected)
                );
            }
            for cell in [Cell::Empty, Cell::Text(" \t ")] {
                let validation = validation(data_type.clone(), locale, &[cell])?;
                assert!(validation.errors.is_empty());
                assert_eq!(validation.rows.len(), 1);
                assert!(DriverEntityTemplate::get_value_by_path(
                    &validation.rows[0].values,
                    "driver_config.value"
                )
                .is_none());
            }
        }
    }
    Ok(())
}

#[test]
fn any_nonfinite_text_and_large_unsigned_integer_do_not_turn_into_null_or_rounded_float(
) -> TestResult {
    for locale in ["en-US", "zh-CN"] {
        for (value, expected) in [
            ("NaN", Json::String("NaN".into())),
            ("inf", Json::String("inf".into())),
            ("18446744073709551615", Json::from(u64::MAX)),
            (
                "-9223372036854775809",
                Json::String("-9223372036854775809".into()),
            ),
            (
                "18446744073709551616",
                Json::String("18446744073709551616".into()),
            ),
            ("null", Json::Null),
        ] {
            let validation = validation(UiDataType::Any, locale, &[Cell::Text(value)])?;
            assert!(validation.errors.is_empty());
            assert_eq!(validation.rows.len(), 1);
            assert_eq!(
                DriverEntityTemplate::get_value_by_path(
                    &validation.rows[0].values,
                    "driver_config.value"
                ),
                Some(&expected),
                "{value}"
            );
        }
    }
    Ok(())
}

#[test]
fn formatted_excel_dates_preserve_the_original_serial_text_for_string_and_any_fields() -> TestResult
{
    for data_type in [UiDataType::String, UiDataType::Any] {
        let schema = schemas(data_type.clone());
        let bytes = workbook(&schema, "en-US", &[Cell::Date(46024.5)])?;
        let mut independent = Xlsx::new(Cursor::new(bytes))?;
        let name = independent.sheet_names().first().ok_or("no sheet")?.clone();
        let range = independent.worksheet_range(&name)?;
        assert!(range
            .rows()
            .nth(1)
            .ok_or("missing row")?
            .iter()
            .any(|value| matches!(value, Data::DateTime(_))));
        let validation = validation(data_type, "en-US", &[Cell::Date(46024.5)])?;
        assert!(validation.errors.is_empty());
        assert_eq!(
            DriverEntityTemplate::get_value_by_path(
                &validation.rows[0].values,
                "driver_config.value"
            ),
            Some(&Json::String("46024.5".into()))
        );
    }
    Ok(())
}

/// Repackage an independently authored fixture with one deliberate OOXML edit.
fn edit_part(
    bytes: Vec<u8>,
    part: &str,
    edit: impl FnOnce(String) -> TestResult<String>,
) -> TestResult<Vec<u8>> {
    let mut input = ZipArchive::new(Cursor::new(bytes))?;
    let mut output = ZipWriter::new(Cursor::new(Vec::new()));
    let mut edit = Some(edit);
    for index in 0..input.len() {
        let mut entry = input.by_index(index)?;
        let name = entry.name()?.into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        if name == part {
            bytes = edit.take().ok_or("duplicate fixture part")?(String::from_utf8(bytes)?)?
                .into_bytes();
        }
        output.start_file(
            name,
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )?;
        output.write_all(&bytes)?;
    }
    assert!(edit.is_none(), "missing fixture part");
    Ok(output.finish()?.into_inner())
}

#[test]
fn native_excel_errors_nonfinite_numbers_and_wrong_scalar_dates_report_the_physical_cell(
) -> TestResult {
    for data_type in [
        UiDataType::Integer,
        UiDataType::Float,
        UiDataType::Boolean,
        UiDataType::String,
        UiDataType::Any,
    ] {
        let schemas = schemas(data_type);
        for (replacement, error_cell) in [("#DIV/0!", true), ("NaN", false), ("1e9999", false)] {
            let bytes = workbook(&schemas, "en-US", &[Cell::Empty, Cell::Number(12345.75)])?;
            let bytes = edit_part(bytes, "xl/worksheets/sheet1.xml", |mut xml| {
                let value = xml.find("<v>12345.75</v>").ok_or("missing fixture value")?;
                if error_cell {
                    let start = xml[..value].rfind("<c ").ok_or("missing fixture cell")?;
                    let end = start + xml[start..].find('>').ok_or("missing cell header")?;
                    xml.insert_str(end, " t=\"e\"");
                }
                Ok(xml.replace("<v>12345.75</v>", &format!("<v>{replacement}</v>")))
            })?;
            let error = schemas
                .parse_template(
                    Cursor::new(bytes),
                    "cell-fixture",
                    FlattenEntity::Point,
                    &TemplateReadLimits::default(),
                    || Ok(()),
                )
                .err()
                .ok_or("invalid native cell was accepted")?;
            assert!(
                matches!(error,DriverError::ValidationError(ref message) if message.contains("row 3") && message.contains("driver_config.value")),
                "{error:?}"
            );
        }
    }
    for data_type in [UiDataType::Integer, UiDataType::Float, UiDataType::Boolean] {
        let schemas = schemas(data_type);
        let error = schemas
            .parse_template(
                Cursor::new(workbook(&schemas, "en-US", &[Cell::Date(46024.5)])?),
                "cell-fixture",
                FlattenEntity::Point,
                &TemplateReadLimits::default(),
                || Ok(()),
            )
            .err()
            .ok_or("date in numeric/Boolean column was accepted")?;
        assert!(
            matches!(error,DriverError::ValidationError(ref message) if message.contains("row 2") && message.contains("date/duration"))
        );
    }
    Ok(())
}

#[test]
fn date_1904_epoch_is_not_reinterpreted_when_preserving_the_existing_serial_text() -> TestResult {
    let schemas = schemas(UiDataType::String);
    let bytes = edit_part(
        workbook(&schemas, "en-US", &[Cell::Date(46024.5)])?,
        "xl/workbook.xml",
        |xml| {
            assert!(xml.contains("<workbookPr "));
            assert!(!xml.contains("date1904="));
            Ok(xml.replace("<workbookPr ", "<workbookPr date1904=\"1\" "))
        },
    )?;
    let reader = Xlsx::new(Cursor::new(bytes.clone()))?;
    assert!(reader.has_1904_epoch());
    let parsed = schemas.parse_template(
        Cursor::new(bytes),
        "cell-fixture",
        FlattenEntity::Point,
        &TemplateReadLimits::default(),
        || Ok(()),
    )?;
    assert_eq!(
        DriverEntityTemplate::get_value_by_path(&parsed.rows[0].values, "driver_config.value"),
        Some(&Json::String("46024.5".into()))
    );
    Ok(())
}

#[test]
fn generated_colliding_headers_roundtrip_distinct_fields_and_old_ambiguous_headers_are_rejected(
) -> TestResult {
    for locale in ["en-US", "zh-CN"] {
        let field = |path: &str| {
            Node::Field(Box::new(Field {
                path: path.into(),
                label: crate::ui_text!(en = "Shared", zh = "共用"),
                data_type: UiDataType::String,
                default_value: None,
                order: None,
                ui: None,
                rules: None,
                when: None,
            }))
        };
        let schemas = DriverSchemas {
            device: vec![field("device")],
            point: vec![field("point")],
            ..Default::default()
        };
        let template = schemas.build_template(FlattenEntity::DevicePoints, locale);
        assert_eq!(template.ambiguous_headers.len(), 1);
        let ambiguous = template.ambiguous_headers[0].clone();
        let mut labels = BTreeSet::new();
        for column in &template.columns {
            assert!(labels.insert(&column.label));
        }
        let mut book = template.build_template_workbook(locale)?;
        let sheet = book.worksheet_from_index(0)?;
        for (index, column) in template.columns.iter().enumerate() {
            if matches!(
                column.key.as_str(),
                "device_name"
                    | "name"
                    | "key"
                    | "device_driver_config.device"
                    | "driver_config.point"
            ) {
                sheet.write_string(1, u16::try_from(index)?, &column.key)?;
            }
        }
        DriverEntityTemplate::append_meta_sheet(
            &mut book,
            &TemplateMetadata {
                driver_type: "collision-fixture".into(),
                driver_version: None,
                boot_contract: SDK_BOOT_CONTRACT.into(),
                entity: "device-points".into(),
                locale: locale.into(),
            },
        )?;
        let parsed = schemas.parse_template(
            Cursor::new(book.save_to_buffer()?),
            "collision-fixture",
            FlattenEntity::DevicePoints,
            &Default::default(),
            || Ok(()),
        )?;
        assert_eq!(
            DriverEntityTemplate::get_value_by_path(
                &parsed.rows[0].values,
                "device_driver_config.device"
            ),
            Some(&Json::String("device_driver_config.device".into()))
        );
        assert_eq!(
            DriverEntityTemplate::get_value_by_path(&parsed.rows[0].values, "driver_config.point"),
            Some(&Json::String("driver_config.point".into()))
        );
        // A mixed old/new workbook must fail explicitly, not silently omit the old column.
        let index = template
            .columns
            .iter()
            .position(|column| column.key == "driver_config.point")
            .ok_or("missing collision column")?;
        book.worksheet_from_index(0)?
            .write_string(0, u16::try_from(index)?, &ambiguous)?;
        let error = schemas
            .parse_template(
                Cursor::new(book.save_to_buffer()?),
                "collision-fixture",
                FlattenEntity::DevicePoints,
                &Default::default(),
                || Ok(()),
            )
            .err()
            .ok_or("old ambiguous header was accepted")?;
        assert!(
            matches!(error,DriverError::ValidationError(message) if message.contains("ambiguous import header"))
        );
    }
    Ok(())
}

#[test]
fn exported_integer_validation_uses_the_unsigned_limit_and_relative_width() -> TestResult {
    let field = |path: &str, maximum: f64, scaled_maximum| {
        Node::Field(Box::new(Field {
            path: path.into(),
            label: UiText::Simple { value: path.into() },
            data_type: UiDataType::Integer,
            default_value: None,
            order: None,
            ui: None,
            rules: Some(Rules {
                min: Some(RuleValue::Value(0.0)),
                max: Some(RuleValue::Value(maximum)),
                scaled_maximum,
                ..Default::default()
            }),
            when: None,
        }))
    };
    let schema = DriverSchemas {
        action: vec![
            field("width", 8.0, None),
            field(
                "digits",
                16.0,
                Some(ScaledMaximum {
                    field: "width".into(),
                    multiplier: 2,
                }),
            ),
            field("on", f64::from(u32::MAX), None),
        ],
        ..Default::default()
    };
    for locale in ["en-US", "zh-CN"] {
        let template = schema.build_template(FlattenEntity::Action, locale);
        let width = template
            .columns
            .iter()
            .position(|c| c.key == "driver_config.width")
            .ok_or("width")?;
        let letter = char::from(b'A' + u8::try_from(width)?);
        let bytes = template.build_template_workbook(locale)?.save_to_buffer()?;
        let mut zip = ZipArchive::new(Cursor::new(bytes))?;
        let mut xml = String::new();
        zip.by_name("xl/worksheets/sheet1.xml")?
            .read_to_string(&mut xml)?;
        assert!(xml.contains("<formula2>4294967295</formula2>"));
        assert!(xml.contains(&format!("<formula2>MIN(16,${letter}2*2)</formula2>")));
    }
    Ok(())
}
