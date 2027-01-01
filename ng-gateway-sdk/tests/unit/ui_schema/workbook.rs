use super::{commissioning::Table, preflight, Purpose, TemplateReadLimits};
use crate::{
    error::DriverError,
    ui_schema::{
        DriverEntityTemplate, DriverSchemas, Field, FlattenEntity, Node, RuleValue, Rules,
        TemplateMetadata, UiDataType, Union, UnionCase,
    },
};
use calamine::{Data, Reader, Xlsx};
use ng_gateway_models::commissioning::Protocol;
use rust_xlsxwriter::Formula;
use std::{
    error::Error,
    io::{Cursor, Write},
    mem,
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn archive(entries: &[(&str, &[u8])]) -> TestResult<Vec<u8>> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        writer.start_file(
            *name,
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )?;
        writer.write_all(bytes)?;
    }
    Ok(writer.finish()?.into_inner())
}

fn accepts(bytes: &[u8], limits: &TemplateReadLimits) -> Result<(), DriverError> {
    preflight(
        &mut Cursor::new(bytes),
        limits,
        Purpose::Template,
        &mut || Ok(()),
    )
}

fn limit_is(error: Result<(), DriverError>, expected: &str) {
    assert!(
        matches!(error, Err(DriverError::ResourceExhausted { resource }) if resource == expected)
    );
}

#[test]
fn exact_file_entry_expansion_and_xml_limits_admit_boundary_then_refuse_and_recover() -> TestResult
{
    let bytes = archive(&[("a.xml", b"<root><cell>abc</cell></root>")])?;
    let mut limits = TemplateReadLimits {
        max_file_bytes: bytes.len(),
        max_entries: 1,
        max_entry_bytes: 29,
        max_expanded_bytes: 29,
        max_xml_nodes: 2,
        max_xml_depth: 2,
        ..Default::default()
    };
    // Derive the exact content length from this independent input, never from the parser.
    limits.max_entry_bytes = b"<root><cell>abc</cell></root>".len() as u64;
    limits.max_expanded_bytes = limits.max_entry_bytes;
    accepts(&bytes, &limits)?;
    let mut small = limits;
    small.max_file_bytes -= 1;
    limit_is(accepts(&bytes, &small), "workbook file bytes");
    let mut small = limits;
    small.max_expanded_bytes += 1;
    small.max_entry_bytes -= 1;
    limit_is(accepts(&bytes, &small), "workbook entry bytes");
    let mut small = limits;
    small.max_entry_bytes += 1;
    small.max_expanded_bytes -= 1;
    // Keep a valid policy while making the aggregate boundary smaller than two entries.
    small.max_entry_bytes = small.max_expanded_bytes;
    assert!(accepts(&bytes, &small).is_err());
    let mut small = limits;
    small.max_xml_nodes = 1;
    limit_is(accepts(&bytes, &small), "workbook XML nodes");
    let mut small = limits;
    small.max_xml_depth = 1;
    limit_is(accepts(&bytes, &small), "workbook XML depth");
    let two = archive(&[("a.xml", b"<a/>"), ("b.xml", b"<b/>")])?;
    let one_entry = TemplateReadLimits {
        max_entries: 1,
        ..Default::default()
    };
    limit_is(accepts(&two, &one_entry), "workbook archive entries");
    accepts(&bytes, &limits)?;
    Ok(())
}

#[test]
fn raw_duplicate_alias_unsafe_path_nested_archive_and_invalid_xml_are_rejected() -> TestResult {
    let limits = TemplateReadLimits::default();
    for entries in [
        vec![("../outside.xml", b"<r/>".as_slice())],
        vec![("/absolute.xml", b"<r/>".as_slice())],
        vec![("dir\\file.xml", b"<r/>".as_slice())],
        vec![("C:drive.xml", b"<r/>".as_slice())],
        vec![("a.xml", b"<r/>".as_slice()), ("A.xml", b"<r/>".as_slice())],
        vec![("nested.bin", b"PK\x03\x04body".as_slice())],
        vec![("a.xml", b"<!DOCTYPE r [<!ENTITY e 'text'>]><r/>".as_slice())],
        vec![("a.xml", b"<r>\xff</r>".as_slice())],
        vec![("a.xml", b"<r/>suffix".as_slice())],
        vec![("a.xml", b"<r/><second/>".as_slice())],
        vec![("a.xml", b"<r><unclosed>".as_slice())],
    ] {
        assert!(
            accepts(&archive(&entries)?, &limits).is_err(),
            "{entries:?}"
        );
    }
    // Rename equal-length local and central names in a valid stored archive. The
    // official ZipArchive view coalesces these; its raw central visitor must refuse.
    let mut duplicate = archive(&[("entry-a.xml", b"<a/>"), ("entry-b.xml", b"<b/>")])?;
    let from = b"entry-b.xml";
    for offset in 0..=duplicate.len() - from.len() {
        if &duplicate[offset..offset + from.len()] == from {
            duplicate[offset..offset + from.len()].copy_from_slice(b"entry-a.xml");
        }
    }
    assert!(
        matches!(accepts(&duplicate, &limits), Err(DriverError::ValidationError(message)) if message.contains("duplicate"))
    );
    accepts(&archive(&[("valid.xml", b"<valid/>")])?, &limits)?;
    Ok(())
}

#[test]
fn bad_crc_truncation_and_metadata_counts_refuse_without_replacing_the_parser() -> TestResult {
    let original = archive(&[("crc.xml", b"<r>unique-crc-data</r>")])?;
    let mut bad = original.clone();
    let offset = bad
        .windows(b"unique-crc-data".len())
        .position(|v| v == b"unique-crc-data")
        .ok_or("stored CRC fixture payload missing")?;
    bad[offset] = b'U';
    assert!(accepts(&bad, &TemplateReadLimits::default()).is_err());
    assert!(accepts(
        &original[..original.len() - 10],
        &TemplateReadLimits::default()
    )
    .is_err());
    let strings = archive(&[(
        "xl/sharedStrings.xml",
        b"<sst uniqueCount='2'><si><t>a</t></si><si><t>b</t></si></sst>",
    )])?;
    let limits = TemplateReadLimits {
        max_shared_strings: 1,
        ..Default::default()
    };
    limit_is(accepts(&strings, &limits), "workbook shared strings");
    let styles = archive(&[(
        "xl/styles.xml",
        b"<styleSheet><cellXfs count='2'><xf/><xf/></cellXfs></styleSheet>",
    )])?;
    let limits = TemplateReadLimits {
        max_styles: 1,
        ..Default::default()
    };
    limit_is(accepts(&styles, &limits), "workbook styles");
    accepts(&original, &TemplateReadLimits::default())?;
    Ok(())
}

fn workbook(data_rows: &[(u32, &str, &str)]) -> TestResult<Vec<u8>> {
    let template = DriverSchemas::default().build_template(FlattenEntity::Device, "en-US");
    let mut book = template.build_template_workbook("en-US")?;
    let sheet = book.worksheet_from_index(0)?;
    for (row, name, kind) in data_rows {
        sheet.write_string(*row, 0, *name)?;
        sheet.write_string(*row, 1, *kind)?;
    }
    DriverEntityTemplate::append_meta_sheet(
        &mut book,
        &TemplateMetadata {
            driver_type: "fixture".into(),
            driver_version: None,
            boot_contract: "boot".into(),
            entity: "device".into(),
            locale: "en-US".into(),
        },
    )?;
    Ok(book.save_to_buffer()?)
}

#[test]
fn reader_dense_limit_preserves_the_workbook_resource_error() -> TestResult {
    let mut book = rust_xlsxwriter::Workbook::new();
    let sheet = book.add_worksheet();
    sheet.set_name("Sparse")?;
    sheet.write_number(0, 0, 1)?;
    sheet.write_number(100_000, 999, 2)?;
    let mut reader = Xlsx::new(Cursor::new(book.save_to_buffer()?))?;
    // Let the reader enforce its own ceiling after the application bounds have passed.
    let limits = TemplateReadLimits {
        max_columns: 1_000,
        max_cells: 100_001_000,
        ..Default::default()
    };
    assert!(limits.max_cells > calamine::MAX_CELLS);
    let result = super::range(&mut reader, "Sparse", &limits, &mut || Ok(()));
    assert!(
        matches!(result, Err(DriverError::ResourceExhausted { resource }) if resource == "workbook dense cells")
    );
    Ok(())
}

#[test]
fn sparse_dense_and_cell_bytes_are_checked_before_range_and_physical_rows_survive_gaps(
) -> TestResult {
    let schema = DriverSchemas::default();
    let bytes = workbook(&[(1, "first", "meter"), (4, "last", "")])?;
    let parsed = schema.parse_template(
        Cursor::new(bytes),
        "fixture",
        FlattenEntity::Device,
        &TemplateReadLimits::default(),
        || Ok(()),
    )?;
    assert_eq!(
        parsed
            .rows
            .iter()
            .map(|row| row.row_index)
            .collect::<Vec<_>>(),
        [2, 5]
    );
    let validation = parsed.template.validate_and_normalize_rows(
        parsed.rows,
        "en-US",
        &TemplateReadLimits::default(),
        || Ok(()),
    )?;
    let (valid, errors) = (validation.rows, validation.errors);
    assert_eq!(valid.len(), 1);
    assert!(errors.iter().all(|error| error.row == 5));
    let sparse = workbook(&[(99_999, "sparse", "meter")])?;
    let limits = TemplateReadLimits {
        max_cells: 128,
        ..Default::default()
    };
    let error = schema.parse_template(
        Cursor::new(sparse),
        "fixture",
        FlattenEntity::Device,
        &limits,
        || Ok(()),
    );
    assert!(
        matches!(error, Err(DriverError::ResourceExhausted { resource }) if resource == "workbook dense cells")
    );
    let long = workbook(&[(1, "abcdef", "meter")])?;
    let limits = TemplateReadLimits {
        max_cell_bytes: 5,
        ..Default::default()
    };
    assert!(schema
        .parse_template(
            Cursor::new(long),
            "fixture",
            FlattenEntity::Device,
            &limits,
            || Ok(())
        )
        .is_err());
    let escaped = workbook(&[(1, "&lt;", "meter")])?;
    let parsed = schema.parse_template(
        Cursor::new(escaped),
        "fixture",
        FlattenEntity::Device,
        &TemplateReadLimits::default(),
        || Ok(()),
    )?;
    assert_eq!(parsed.rows[0].values["device_name"], "&lt;");
    Ok(())
}

#[test]
fn callback_cancellation_is_observed_during_the_actual_workbook_consumer() -> TestResult {
    let bytes = archive(&[("a.xml", b"<r><x/><y/><z/></r>")])?;
    let mut calls = 0;
    let result = preflight(
        &mut Cursor::new(bytes),
        &TemplateReadLimits::default(),
        Purpose::Template,
        &mut || {
            calls += 1;
            if calls >= 5 {
                Err(DriverError::ServiceUnavailable)
            } else {
                Ok(())
            }
        },
    );
    assert!(matches!(result, Err(DriverError::ServiceUnavailable)));
    assert_eq!(calls, 5);
    Ok(())
}

#[test]
fn real_invalid_workbook_keeps_exact_totals_but_only_bounded_field_diagnostics() -> TestResult {
    let rows: Vec<_> = (1..=1000).map(|row| (row, "nonempty", "")).collect();
    let bytes = workbook(&rows)?;
    let schema = DriverSchemas::default();
    let limits = TemplateReadLimits::default();
    let parsed = schema.parse_template(
        Cursor::new(bytes),
        "fixture",
        FlattenEntity::Device,
        &limits,
        || Ok(()),
    )?;
    let result = parsed.template.validate_and_normalize_rows(
        parsed.rows.clone(),
        "en-US",
        &limits,
        || Ok(()),
    )?;
    assert_eq!(result.summary.total, 1000);
    assert_eq!(result.summary.invalid, 1000);
    assert_eq!(result.summary.valid, 0);
    assert_eq!(result.error_count, 1000);
    assert_eq!(result.errors.len(), limits.max_errors);
    assert!(
        result
            .errors
            .iter()
            .map(|error| mem::size_of_val(error)
                + error.field.capacity()
                + error.message.capacity())
            .sum::<usize>()
            <= limits.max_error_bytes
    );
    assert_eq!(
        result.errors.first().ok_or("missing first diagnostic")?.row,
        2
    );
    let bytes_only = TemplateReadLimits {
        max_error_bytes: 2048,
        ..limits
    };
    let limited = parsed.template.validate_and_normalize_rows(
        parsed.rows,
        "en-US",
        &bytes_only,
        || Ok(()),
    )?;
    assert!(limited.errors.len() < limits.max_errors);
    assert_eq!(limited.error_count, 1000);
    assert_eq!(limited.summary.invalid, 1000);
    let good = schema.parse_template(
        Cursor::new(workbook(&[(1, "corrected", "meter")])?),
        "fixture",
        FlattenEntity::Device,
        &limits,
        || Ok(()),
    )?;
    let recovered =
        good.template
            .validate_and_normalize_rows(good.rows, "en-US", &limits, || Ok(()))?;
    assert_eq!(recovered.summary.valid, 1);
    assert_eq!(recovered.error_count, 0);
    Ok(())
}

#[test]
fn remaining_resource_dimensions_refuse_at_their_actual_consumer_and_recover() -> TestResult {
    let bytes = workbook(&[(1, "first", "meter"), (2, "second", "meter")])?;
    let schema = DriverSchemas::default();
    let parse = |limits: &TemplateReadLimits| {
        schema.parse_template(
            Cursor::new(&bytes),
            "fixture",
            FlattenEntity::Device,
            limits,
            || Ok(()),
        )
    };
    let exact = TemplateReadLimits {
        max_rows: 3,
        max_columns: 2,
        max_cells: 6,
        ..Default::default()
    };
    assert_eq!(parse(&exact)?.rows.len(), 2);
    for (limits, resource) in [
        (
            TemplateReadLimits {
                max_rows: 2,
                ..exact
            },
            "workbook rows",
        ),
        (
            TemplateReadLimits {
                max_columns: 1,
                ..exact
            },
            "workbook template columns",
        ),
        (
            TemplateReadLimits {
                max_cells: 5,
                ..exact
            },
            "workbook dense cells",
        ),
        (
            TemplateReadLimits {
                max_mapped_bytes: 1,
                ..exact
            },
            "workbook mapped bytes",
        ),
        (
            TemplateReadLimits {
                max_validation_work: 1,
                ..exact
            },
            "workbook row validation work",
        ),
    ] {
        assert!(
            matches!(parse(&limits), Err(DriverError::ResourceExhausted { resource: actual }) if actual == resource),
            "{resource}"
        );
    }
    let cell_bytes = 6 * mem::size_of::<Data>()
        + "Device Name".len()
        + "Device Type".len()
        + "firstmetersecondmeter".len();
    let exact_bytes = TemplateReadLimits {
        max_cell_bytes: 64,
        max_cell_data_bytes: cell_bytes,
        ..Default::default()
    };
    assert_eq!(parse(&exact_bytes)?.rows.len(), 2);
    let small = TemplateReadLimits {
        max_cell_data_bytes: cell_bytes - 1,
        ..exact_bytes
    };
    assert!(
        matches!(parse(&small), Err(DriverError::ResourceExhausted { resource }) if resource == "workbook cell data bytes")
    );

    let reader = Xlsx::new(Cursor::new(&bytes))?;
    let sheets = reader.sheet_names().len();
    let limits = TemplateReadLimits {
        max_sheets: sheets,
        ..Default::default()
    };
    accepts(&bytes, &limits)?;
    let small = TemplateReadLimits {
        max_sheets: sheets - 1,
        ..limits
    };
    limit_is(accepts(&bytes, &small), "workbook sheets");
    let zip = ZipArchive::new(Cursor::new(&bytes))?;
    let (mut shared_bytes, mut style_bytes) = (0, 0);
    for index in 0..zip.len() {
        let entry = zip.by_index_data(index)?;
        if entry.name_raw() == b"xl/sharedStrings.xml" {
            shared_bytes = entry.size();
        }
        if entry.name_raw() == b"xl/styles.xml" {
            style_bytes = entry.size();
        }
    }
    assert!(shared_bytes > 1 && style_bytes > 1);
    let limits = TemplateReadLimits {
        max_shared_string_bytes: shared_bytes,
        max_style_bytes: style_bytes,
        ..Default::default()
    };
    accepts(&bytes, &limits)?;
    let small = TemplateReadLimits {
        max_shared_string_bytes: shared_bytes - 1,
        ..limits
    };
    limit_is(accepts(&bytes, &small), "workbook shared-string bytes");
    let small = TemplateReadLimits {
        max_style_bytes: style_bytes - 1,
        ..limits
    };
    limit_is(accepts(&bytes, &small), "workbook style bytes");

    let token = archive(&[("a.xml", b"<root>abcdef</root>")])?;
    accepts(
        &token,
        &TemplateReadLimits {
            max_xml_token_bytes: 6,
            ..Default::default()
        },
    )?;
    limit_is(
        accepts(
            &token,
            &TemplateReadLimits {
                max_xml_token_bytes: 5,
                ..Default::default()
            },
        ),
        "workbook XML token bytes",
    );
    let text = format!("<r>{}</r>", "a".repeat(4096));
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    writer.start_file(
        "ratio.xml",
        SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
    )?;
    writer.write_all(text.as_bytes())?;
    let compressed = writer.finish()?.into_inner();
    let zip = ZipArchive::new(Cursor::new(&compressed))?;
    let entry = zip.by_index_data(0)?;
    let ratio = entry.size().div_ceil(entry.compressed_size());
    assert!(ratio > 1);
    accepts(
        &compressed,
        &TemplateReadLimits {
            max_compression_ratio: ratio,
            ..Default::default()
        },
    )?;
    limit_is(
        accepts(
            &compressed,
            &TemplateReadLimits {
                max_compression_ratio: ratio - 1,
                ..Default::default()
            },
        ),
        "workbook compression ratio",
    );
    assert_eq!(parse(&TemplateReadLimits::default())?.rows.len(), 2);
    Ok(())
}

#[test]
fn real_union_workbook_resolves_its_folded_driver_config_discriminator() -> TestResult {
    let schema = DriverSchemas {
        device: vec![Node::Union(Union {
            order: None,
            discriminator: "kind".into(),
            mapping: vec![UnionCase {
                case_value: serde_json::json!("register"),
                children: vec![Node::Field(Box::new(Field {
                    path: "address".into(),
                    label: crate::ui_text!("Address"),
                    data_type: UiDataType::String,
                    default_value: None,
                    order: None,
                    ui: None,
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: None,
                }))],
            }],
        })],
        ..Default::default()
    };
    let template = schema.build_template(FlattenEntity::Device, "en-US");
    let mut book = template.build_template_workbook("en-US")?;
    let sheet = book.worksheet_from_index(0)?;
    for (index, column) in template.columns.iter().enumerate() {
        let value = match column.key.as_str() {
            "device_name" => "meter",
            "device_type" => "typed",
            "driver_config.kind" => "register",
            "driver_config.address" => "DB1.W0",
            _ => return Err("unexpected union fixture column".into()),
        };
        sheet.write_string(1, u16::try_from(index)?, value)?;
    }
    DriverEntityTemplate::append_meta_sheet(
        &mut book,
        &TemplateMetadata {
            driver_type: "fixture".into(),
            driver_version: None,
            boot_contract: "boot".into(),
            entity: "device".into(),
            locale: "en-US".into(),
        },
    )?;
    let limits = TemplateReadLimits::default();
    let parsed = schema.parse_template(
        Cursor::new(book.save_to_buffer()?),
        "fixture",
        FlattenEntity::Device,
        &limits,
        || Ok(()),
    )?;
    assert_eq!(parsed.rows[0].values["driver_config"]["kind"], "register");
    let validation =
        parsed
            .template
            .validate_and_normalize_rows(parsed.rows, "en-US", &limits, || Ok(()))?;
    assert_eq!(validation.summary.valid, 1);
    assert_eq!(validation.error_count, 0);
    Ok(())
}

#[test]
fn commissioning_template_is_literal_ordered_and_rejects_omitted_coordinates() -> TestResult {
    let limits = TemplateReadLimits::default();
    let mut book = Table::template(Protocol::Iec104)?;
    let row = [
        "point", "4660", "Status", "status", "0", "", "0", "65543", "1",
    ];
    let page = book.worksheet_from_index(0)?;
    page.write_row(1, 0, row)?;
    let original = book.save_to_buffer()?;
    let valid = Table::read(original.clone(), Protocol::Iec104, &limits, || Ok(()))?;
    assert_eq!(valid.row_count(), 1);
    let (bytes, content) = valid.into_parts();
    assert_eq!(bytes, original);
    assert_eq!(content[0].fields, row);
    assert!(matches!(
        Table::read(original.clone(), Protocol::OpcUa, &limits, || Ok(())),
        Err(DriverError::ValidationError(_))
    ));
    let reduced = TemplateReadLimits {
        max_mapped_bytes: 16,
        ..limits
    };
    limit_is(
        Table::read(original.clone(), Protocol::Iec104, &reduced, || Ok(())).map(drop),
        "workbook mapped bytes",
    );
    let mut stale = Table::template(Protocol::Iec104)?;
    let page = stale.worksheet_from_index(0)?;
    page.write_row(2, 0, row)?;
    assert!(matches!(
        Table::read(
            stale.save_to_buffer()?,
            Protocol::Iec104,
            &limits,
            || Ok(())
        ),
        Err(DriverError::ValidationError(_))
    ));
    let page = book.worksheet_from_index(0)?;
    page.write_formula(1, 7, Formula::new("=1+2").set_result("3"))?;
    assert!(matches!(
        Table::read(book.save_to_buffer()?, Protocol::Iec104, &limits, || Ok(())),
        Err(DriverError::ValidationError(_))
    ));
    let mut stopped = 0;
    let result = Table::read(original, Protocol::Iec104, &limits, || {
        stopped += 1;
        if stopped > 12 {
            Err(DriverError::ServiceUnavailable)
        } else {
            Ok(())
        }
    });
    assert!(matches!(result, Err(DriverError::ServiceUnavailable)));
    assert_eq!(stopped, 13);
    Ok(())
}
