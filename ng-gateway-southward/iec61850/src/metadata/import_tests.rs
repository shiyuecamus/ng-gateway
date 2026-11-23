//! Original pure IEC metadata and read-configuration import; no native factory or protocol work.

use super::build_metadata;
use crate::config::PointConfig;
use ng_gateway_sdk::{
    sdk::SDK_BOOT_CONTRACT,
    ui_schema::{
        workbook::TemplateReadLimits, DriverSchemas, FlattenEntity, ParsedDriverTemplate,
        TemplateMetadata, UiDataType,
    },
};
use rust_xlsxwriter::Workbook;
use serde_json::{json, Value};
use std::{error::Error, io::Cursor};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Author only a read point, optionally carrying a stale value in an inactive case column.
fn read_workbook(
    schemas: &DriverSchemas,
    locale: &str,
    inactive_value: Option<&str>,
) -> TestResult<Vec<u8>> {
    let template = schemas.build_template(FlattenEntity::Point, locale);
    let mut book = Workbook::new();
    let sheet = book.add_worksheet();
    for (index, column) in template.columns.iter().enumerate() {
        let index = u16::try_from(index)?;
        sheet.write_string(0, index, &column.label)?;
        match column.key.as_str() {
            "name" => {
                sheet.write_string(1, index, "IEC read import")?;
            }
            "key" => {
                sheet.write_string(1, index, "iec-read")?;
            }
            "type" => {
                sheet.write_number(1, index, 1)?;
            }
            "data_type" => {
                sheet.write_number(1, index, 10)?;
            }
            "access_mode" => {
                sheet.write_number(1, index, 0)?;
            }
            "driver_config.kind" => {
                let value = match &column.data_type {
                    UiDataType::Enum { .. } => column
                        .enum_items_localized
                        .as_ref()
                        .and_then(|items| items.iter().find(|(key, _)| key == &json!("read")))
                        .map(|(_, label)| label.as_str())
                        .ok_or("missing current localized read label")?,
                    _ => "read",
                };
                sheet.write_string(1, index, value)?;
            }
            "driver_config.configuration.objectReference" => {
                sheet.write_string(1, index, "LD0/MMXU1.A.phsA.cVal.mag.f")?;
            }
            "driver_config.configuration.functionalConstraint" => {
                if column.union_condition.as_ref().map(|gate| &gate.case_value)
                    == Some(&json!("read"))
                {
                    sheet.write_string(1, index, "MX")?;
                } else if let Some(value) = inactive_value {
                    sheet.write_string(1, index, value)?;
                }
            }
            "driver_config.configuration.valuePath" => {
                sheet.write_string(1, index, "[]")?;
            }
            _ => {}
        }
    }
    let meta = book.add_worksheet().set_name("__meta__")?;
    meta.set_hidden(true);
    meta.write_string(0, 0, "key")?;
    meta.write_string(0, 1, "value")?;
    let metadata = TemplateMetadata {
        driver_type: "iec61850".into(),
        driver_version: None,
        boot_contract: SDK_BOOT_CONTRACT.into(),
        entity: "point".into(),
        locale: locale.into(),
    };
    let metadata = serde_json::to_value(metadata)?;
    let mut row = 1;
    for (key, value) in metadata.as_object().ok_or("missing metadata")? {
        if value.is_null() {
            continue;
        }
        meta.write_string(row, 0, key)?;
        meta.write_string(row, 1, value.as_str().ok_or("non-string metadata")?)?;
        row += 1;
    }
    Ok(book.save_to_buffer()?)
}

fn parsed(
    schemas: &DriverSchemas,
    locale: &str,
    inactive: Option<&str>,
) -> TestResult<ParsedDriverTemplate> {
    Ok(schemas.parse_template(
        Cursor::new(read_workbook(schemas, locale, inactive)?),
        "iec61850",
        FlattenEntity::Point,
        &TemplateReadLimits::default(),
        || Ok(()),
    )?)
}

#[test]
fn original_read_functional_constraint_survives_inactive_case_validation() -> TestResult {
    let schemas = build_metadata();
    for locale in ["en-US", "zh-CN"] {
        let parsed = parsed(&schemas, locale, None)?;
        assert_eq!(
            parsed.rows[0].values["driver_config"]["configuration"]["functionalConstraint"],
            "MX"
        );
        let validation = parsed.template.validate_and_normalize_rows(
            parsed.rows,
            locale,
            &TemplateReadLimits::default(),
            || Ok(()),
        )?;
        assert!(validation.errors.is_empty(), "{:?}", validation.errors);
        assert_eq!(validation.rows.len(), 1);
        let configuration = validation.rows[0]
            .values
            .get("driver_config")
            .ok_or("missing driver config")?;
        assert_eq!(configuration["configuration"]["functionalConstraint"], "MX");
        let point: PointConfig = serde_json::from_value(configuration.clone())?;
        let PointConfig::Read(read) = point else {
            return Err("original read purpose changed".into());
        };
        assert_eq!(read.functional_constraint, "MX");
        assert_eq!(read.object_reference, "LD0/MMXU1.A.phsA.cVal.mag.f");
        read.validate()?;
    }
    Ok(())
}

#[test]
fn stale_inactive_case_cell_cannot_overwrite_the_original_read_selection() -> TestResult {
    let schemas = build_metadata();
    for locale in ["en-US", "zh-CN"] {
        let parsed = parsed(&schemas, locale, Some("INACTIVE"))?;
        assert_eq!(
            parsed.rows[0].values["driver_config"]["configuration"]["functionalConstraint"],
            Value::String("MX".into())
        );
        let validation = parsed.template.validate_and_normalize_rows(
            parsed.rows,
            locale,
            &TemplateReadLimits::default(),
            || Ok(()),
        )?;
        assert!(validation.errors.is_empty());
        assert_eq!(
            validation.rows[0].values["driver_config"]["configuration"]["functionalConstraint"],
            "MX"
        );
    }
    Ok(())
}
