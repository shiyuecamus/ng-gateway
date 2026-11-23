//! Real XLSX branch ownership, selector ordering and exact native tag semantics.

use super::{
    workbook::TemplateReadLimits, DriverEntityTemplate, DriverSchemas, EnumItem, Field,
    FlattenEntity, Json, Node, TemplateMetadata, UiDataType, UiText, Union, UnionCase,
    ValidationCode,
};
use crate::sdk::SDK_BOOT_CONTRACT;
use rust_xlsxwriter::Workbook;
use std::{error::Error, io::Cursor};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn field(path: &str, kind: UiDataType) -> Node {
    Node::Field(Box::new(Field {
        path: path.into(),
        label: UiText::Simple { value: path.into() },
        data_type: kind,
        default_value: None,
        order: None,
        ui: None,
        rules: None,
        when: None,
    }))
}

fn schema() -> DriverSchemas {
    let tag = field(
        "kind",
        UiDataType::Enum {
            items: vec![
                EnumItem {
                    key: Json::from("a"),
                    label: crate::ui_text!(en = "Case A", zh = "分支甲"),
                },
                EnumItem {
                    key: Json::from("b"),
                    label: crate::ui_text!(en = "Case B", zh = "分支乙"),
                },
            ],
        },
    );
    let union = Node::Union(Union {
        order: None,
        discriminator: "kind".into(),
        mapping: vec![
            UnionCase {
                case_value: Json::from("a"),
                children: vec![
                    field("shared", UiDataType::Integer),
                    field("only_a", UiDataType::Integer),
                ],
            },
            UnionCase {
                case_value: Json::from("b"),
                children: vec![
                    field("shared", UiDataType::String),
                    field("only_b", UiDataType::String),
                ],
            },
        ],
    });
    // The typed field may occur after the union declaration.
    DriverSchemas {
        point: vec![union, tag],
        ..Default::default()
    }
}

fn book(
    schemas: &DriverSchemas,
    locale: &str,
    tag: Option<&str>,
    reverse: bool,
) -> TestResult<Vec<u8>> {
    let template = schemas.build_template(FlattenEntity::Point, locale);
    let mut columns = template.columns.iter().collect::<Vec<_>>();
    if reverse {
        columns.reverse();
    }
    let mut book = Workbook::new();
    let sheet = book.add_worksheet();
    for (index, column) in columns.into_iter().enumerate() {
        let index = u16::try_from(index)?;
        sheet.write_string(0, index, &column.label)?;
        match column.key.as_str() {
            "name" | "key" => {
                sheet.write_string(1, index, "union-point")?;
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
                if let Some(tag) = tag {
                    sheet.write_string(1, index, tag)?;
                }
            }
            "driver_config.inner" => {
                sheet.write_number(1, index, 0)?;
            }
            "driver_config.shared" => {
                if column
                    .union_condition
                    .as_ref()
                    .is_some_and(|gate| gate.case_value == "a")
                {
                    sheet.write_number(1, index, 7)?;
                } else {
                    sheet.write_string(1, index, "stale-inactive")?;
                }
            }
            "driver_config.only_a" => {
                sheet.write_number(1, index, 11)?;
            }
            "driver_config.only_b" => {
                sheet.write_string(1, index, "stale-inactive")?;
            }
            "driver_config.nested" => {
                sheet.write_number(1, index, 23)?;
            }
            _ => {}
        }
    }
    DriverEntityTemplate::append_meta_sheet(
        &mut book,
        &TemplateMetadata {
            driver_type: "union-fixture".into(),
            driver_version: None,
            boot_contract: SDK_BOOT_CONTRACT.into(),
            entity: "point".into(),
            locale: locale.into(),
        },
    )?;
    Ok(book.save_to_buffer()?)
}

#[test]
fn typed_selector_is_unique_and_active_common_property_survives_reordered_headers() -> TestResult {
    let schemas = schema();
    for (locale, tag) in [("en-US", " Case A "), ("zh-CN", " 分支甲 ")] {
        let template = schemas.build_template(FlattenEntity::Point, locale);
        assert_eq!(
            template
                .columns
                .iter()
                .filter(|column| column.key == "driver_config.kind")
                .count(),
            1
        );
        for reverse in [false, true] {
            let parsed = schemas.parse_template(
                Cursor::new(book(&schemas, locale, Some(tag), reverse)?),
                "union-fixture",
                FlattenEntity::Point,
                &Default::default(),
                || Ok(()),
            )?;
            assert_eq!(parsed.rows[0].values["driver_config"]["shared"], 7);
            assert!(parsed.rows[0].values["driver_config"]
                .get("only_b")
                .is_none());
            let result = parsed.template.validate_and_normalize_rows(
                parsed.rows,
                locale,
                &Default::default(),
                || Ok(()),
            )?;
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!(result.rows[0].values["driver_config"]["shared"], 7);
            assert_eq!(result.rows[0].values["driver_config"]["kind"], "a");
        }
    }
    Ok(())
}

#[test]
fn nested_selector_is_required_only_in_its_original_active_ancestry_and_zero_is_a_tag() -> TestResult
{
    let mut schemas = schema();
    let Node::Union(outer) = &mut schemas.point[0] else {
        return Err("fixture union missing".into());
    };
    outer.mapping[0].children.push(Node::Union(Union {
        order: None,
        discriminator: "inner".into(),
        mapping: vec![
            UnionCase {
                case_value: Json::from(0),
                children: vec![field("nested", UiDataType::Integer)],
            },
            UnionCase {
                case_value: Json::from(1),
                children: Vec::new(),
            },
        ],
    }));
    for (tag, has_nested) in [("a", true), ("b", false)] {
        let parsed = schemas.parse_template(
            Cursor::new(book(&schemas, "en-US", Some(tag), true)?),
            "union-fixture",
            FlattenEntity::Point,
            &Default::default(),
            || Ok(()),
        )?;
        let result = parsed.template.validate_and_normalize_rows(
            parsed.rows,
            "en-US",
            &Default::default(),
            || Ok(()),
        )?;
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.rows.len(), 1);
        let value = &result.rows[0].values["driver_config"];
        assert_eq!(value.get("nested").is_some(), has_nested);
        assert_eq!(value.get("inner").is_some(), has_nested);
        if has_nested {
            assert_eq!(value["inner"], 0);
            assert_eq!(value["nested"], 23);
        }
    }
    Ok(())
}

#[test]
fn missing_and_unknown_active_tags_are_errors_without_accepting_a_partial_row() -> TestResult {
    let schemas = schema();
    for (tag, expected) in [
        (None, ValidationCode::DiscriminatorMissing),
        (Some("unknown"), ValidationCode::TypeMismatch),
    ] {
        let parsed = schemas.parse_template(
            Cursor::new(book(&schemas, "en-US", tag, false)?),
            "union-fixture",
            FlattenEntity::Point,
            &TemplateReadLimits::default(),
            || Ok(()),
        )?;
        let result = parsed.template.validate_and_normalize_rows(
            parsed.rows,
            "en-US",
            &Default::default(),
            || Ok(()),
        )?;
        assert!(result.rows.is_empty());
        assert!(result
            .errors
            .iter()
            .any(|error| error.field == "driver_config.kind"
                && std::mem::discriminant(&error.code) == std::mem::discriminant(&expected)));
    }
    Ok(())
}
