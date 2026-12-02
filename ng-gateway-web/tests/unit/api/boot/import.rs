//! Production commit validation with real workbook bytes and real domain converters.
//! No Gateway, authority, collection, Session or native-bus path is started here.

use super::{super::device::fixture, validate_for_commit};

use crate::{response::error::WebError, DriverTemplateReads};
use actix_web::{
    http::{header, StatusCode},
    middleware::from_fn,
    test as http_test, web, App, ResponseError,
};
use calamine::{Data, Reader, Xlsx};
use ng_gateway_domain::{
    domain::{action::NewAction, device::NewDevice, point::NewPoint},
    enums::common::DataType,
    lifecycle::ApplicationReadiness,
};
use ng_gateway_models::value::data_type::DataType as ModelDataType;
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use ng_gateway_sdk::{
    sdk::SDK_BOOT_CONTRACT,
    ui_schema::{
        workbook::TemplateReadLimits, DriverSchemas, Field, FlattenColumn, FlattenEntity,
        FromValidatedRow, Node, ParsedDriverTemplate, RowMappingContext, TemplateMetadata,
        UiDataType,
    },
};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use rust_xlsxwriter::{Workbook, Worksheet};
use serde_json::Value;
use std::{error::Error, io::Cursor};

use fixture::{web_owner, Fixture, OwnedSystem, Seed};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn metadata(entity: FlattenEntity, locale: &str) -> TemplateMetadata {
    TemplateMetadata {
        driver_type: "import-fixture".into(),
        driver_version: Some("1.0.0".into()),
        boot_contract: SDK_BOOT_CONTRACT.into(),
        entity: entity.to_string(),
        locale: locale.into(),
    }
}

/// Independently author typed cells and the documented metadata worksheet.
pub(super) fn workbook(
    entity: FlattenEntity,
    locale: &str,
    bad_rows: &[bool],
) -> TestResult<Vec<u8>> {
    author_workbook(
        &DriverSchemas::default(),
        entity,
        locale,
        bad_rows,
        |_, _, _, _| Ok(false),
    )
}

/// One independent XLSX author supplies both the original fixtures and typed business cases.
fn author_workbook<F>(
    schemas: &DriverSchemas,
    entity: FlattenEntity,
    locale: &str,
    bad_rows: &[bool],
    mut write: F,
) -> TestResult<Vec<u8>>
where
    F: FnMut(&mut Worksheet, u32, u16, &FlattenColumn) -> TestResult<bool>,
{
    let template = schemas.build_template(entity, locale);
    let mut book = Workbook::new();
    let sheet = book.add_worksheet();
    for (index, column) in template.columns.iter().enumerate() {
        let index = u16::try_from(index)?;
        sheet.write_string(0, index, &column.label)?;
        for (offset, bad) in bad_rows.iter().copied().enumerate() {
            let row = u32::try_from(offset + 1)?;
            if write(sheet, row, index, column)? {
                continue;
            }
            let required_name =
                matches!(column.key.as_str(), "device_name" | "name" | "action_name");
            if bad && required_name {
                continue;
            }
            match &column.data_type {
                UiDataType::Enum { items } => {
                    let item = items.first().ok_or("empty enum fixture")?;
                    match &item.key {
                        Value::Number(value) => {
                            sheet.write_number(
                                row,
                                index,
                                value.as_f64().ok_or("numeric enum")?,
                            )?;
                        }
                        Value::String(value) => {
                            sheet.write_string(row, index, value)?;
                        }
                        _ => return Err("unexpected enum fixture type".into()),
                    }
                }
                UiDataType::String => {
                    sheet.write_string(row, index, format!("{}-{row}", column.key))?;
                }
                UiDataType::Boolean => {
                    sheet.write_boolean(row, index, false)?;
                }
                UiDataType::Integer => {
                    sheet.write_number(row, index, 2)?;
                }
                UiDataType::Float => {
                    sheet.write_number(row, index, 1.25)?;
                }
                UiDataType::Any => {}
            }
        }
    }
    let sheet = book.add_worksheet().set_name("__meta__")?;
    sheet.set_hidden(true);
    sheet.write_string(0, 0, "key")?;
    sheet.write_string(0, 1, "value")?;
    let fields = serde_json::to_value(metadata(entity, locale))?;
    for (row, (key, value)) in fields
        .as_object()
        .ok_or("metadata object")?
        .iter()
        .enumerate()
    {
        let row = u32::try_from(row + 1)?;
        sheet.write_string(row, 0, key)?;
        sheet.write_string(row, 1, value.as_str().ok_or("metadata string")?)?;
    }
    Ok(book.save_to_buffer()?)
}

fn parsed(
    entity: FlattenEntity,
    locale: &str,
    bad_last_row: bool,
) -> TestResult<ParsedDriverTemplate> {
    Ok(DriverSchemas::default().parse_template(
        Cursor::new(workbook(entity, locale, &[false, bad_last_row])?),
        "import-fixture",
        entity,
        &TemplateReadLimits::default(),
        || Ok(()),
    )?)
}

#[test]
fn invalid_last_row_rejects_the_whole_workbook_and_a_corrected_retry_maps_every_row() -> TestResult
{
    for entity in [
        FlattenEntity::Device,
        FlattenEntity::Point,
        FlattenEntity::Action,
        FlattenEntity::DevicePoints,
    ] {
        for locale in ["en-US", "zh-CN"] {
            let bad = parsed(entity, locale, true)?;
            let validation = bad.template.validate_and_normalize_rows(
                bad.rows.clone(),
                locale,
                &TemplateReadLimits::default(),
                || Ok(()),
            )?;
            let (preview_rows, errors) = (validation.rows, validation.errors);
            assert_eq!(preview_rows.len(), 1, "{entity}/{locale}");
            assert!(!errors.is_empty());
            assert!(errors.iter().all(|error| error.row == 3));
            let error = match validate_for_commit(
                &bad.template,
                bad.rows,
                locale,
                &TemplateReadLimits::default(),
                &mut || Ok(()),
            ) {
                Ok(_) => return Err("invalid workbook produced a commit batch".into()),
                Err(error) => error,
            };
            assert!(matches!(error, WebError::UnprocessableEntity(_)));
            assert_eq!(error.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
            let message = error.to_string();
            assert!(message.contains("1 of 2 rows are invalid"), "{message}");
            assert!(message.contains("row 3, field"), "{message}");

            let good = parsed(entity, locale, false)?;
            let (rows, errors, warnings) = validate_for_commit(
                &good.template,
                good.rows,
                locale,
                &TemplateReadLimits::default(),
                &mut || Ok(()),
            )?;
            assert_eq!(rows.len(), 2);
            assert!(errors.is_empty());
            assert_eq!(warnings, 0);
            let context = RowMappingContext {
                entity_id: 37,
                driver_type: "import-fixture".into(),
                locale: locale.into(),
            };
            for row in rows {
                match entity {
                    FlattenEntity::Device => {
                        let model = NewDevice::from_validated_row(&row, &context)?;
                        assert_eq!(model.channel_id, 37);
                    }
                    FlattenEntity::Point => {
                        let model = NewPoint::from_validated_row(&row, &context)?;
                        assert_eq!(model.device_id, 37);
                        assert_eq!(model.min_value, Some(1.25));
                        assert!(!model.transform_negate);
                    }
                    FlattenEntity::Action => {
                        let model = NewAction::from_validated_row(&row, &context)?;
                        assert_eq!(model.device_id, 37);
                        assert_eq!(model.inputs.0.len(), 1);
                    }
                    FlattenEntity::DevicePoints => {
                        assert_eq!(
                            NewDevice::from_validated_row(&row, &context)?.channel_id,
                            37
                        );
                        assert_eq!(NewPoint::from_validated_row(&row, &context)?.device_id, 37);
                    }
                }
            }
        }
    }
    Ok(())
}

#[test]
fn independently_read_exported_templates_preserve_columns_and_exact_metadata() -> TestResult {
    for entity in [
        FlattenEntity::Device,
        FlattenEntity::Point,
        FlattenEntity::Action,
        FlattenEntity::DevicePoints,
    ] {
        for locale in ["en-US", "zh-CN"] {
            let template = DriverSchemas::default().build_template(entity, locale);
            let meta = metadata(entity, locale);
            let bytes = template.write_with_meta_to_buffer(&meta)?;
            // The independent calamine reader checks the actual XLSX writer output.
            let mut reader = Xlsx::new(Cursor::new(bytes))?;
            let data_name = reader
                .sheet_names()
                .first()
                .ok_or("missing data sheet")?
                .clone();
            assert_ne!(data_name, "__meta__");
            let data = reader.worksheet_range(&data_name)?;
            let header = data.rows().next().ok_or("missing header")?;
            assert_eq!(header.len(), template.columns.len());
            for (cell, column) in header.iter().zip(&template.columns) {
                assert_eq!(cell, &Data::String(column.label.clone()));
            }
            let metadata_rows = reader.worksheet_range("__meta__")?;
            let actual: serde_json::Map<String, Value> = metadata_rows
                .rows()
                .skip(1)
                .map(|row| (row[0].to_string(), Value::String(row[1].to_string())))
                .collect();
            assert_eq!(
                actual.get("boot_contract"),
                Some(&Value::from(SDK_BOOT_CONTRACT))
            );
            assert_eq!(
                actual.get("driver_type"),
                Some(&Value::from("import-fixture"))
            );
            assert_eq!(actual.get("entity"), Some(&Value::from(entity.to_string())));
            assert_eq!(actual.get("locale"), Some(&Value::from(locale)));
        }
    }
    Ok(())
}

fn multipart(bytes: &[u8]) -> Vec<u8> {
    let mut body = b"--import-fixture\r\nContent-Disposition: form-data; name=\"file\"; filename=\"input.xlsx\"\r\nContent-Type: application/vnd.openxmlformats-officedocument.spreadsheetml.sheet\r\n\r\n".to_vec();
    body.extend_from_slice(bytes);
    body.extend_from_slice(b"\r\n--import-fixture--\r\n");
    body
}

/// The isolated Actix service starts after its installed catalog is ready.
struct PreviewReady;

impl ApplicationReadiness for PreviewReady {
    fn is_ready(&self) -> bool {
        true
    }
}

fn template_reads(
    repository: &SqliteRepository,
    original: &ByteBudget,
) -> TestResult<web::Data<DriverTemplateReads>> {
    let readiness =
        Shared::try_new(original, || PreviewReady)?.map(|ready| ready as &dyn ApplicationReadiness);
    Ok(web::Data::new(DriverTemplateReads {
        reader: repository.driver_template_reader(),
        readiness,
    }))
}

/// Original production routes, extractors, handlers, SQLite rows and output reader.
/// Authentication/authorization and positive configuration publication remain separate gates.
#[test]
fn original_preview_and_download_handlers_use_real_isolated_sqlite_and_recover() -> TestResult {
    OwnedSystem::new().block_on(async {
        let fixture = Fixture::new().await?;
        fixture.seed(Seed::new(7, "existing device")).await?;
        sea_orm::sqlx::query(
            "UPDATE driver SET driver_type='import-fixture', metadata=? WHERE id=1",
        )
        .bind(serde_json::to_string(&DriverSchemas::default())?)
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
        let (repository, reader_pool) =
            InstalledSqlite::open_at_with_pool(fixture.installed.path()).await?;
        let changes_before: i64 = sea_orm::sqlx::query_scalar("SELECT total_changes()")
            .fetch_one(reader_pool.get_sqlite_connection_pool())
            .await?;
        let owner = web_owner()?;
        let templates = template_reads(&repository, owner.allocation_budget())?;
        let mut policy = super::resource_tests::policy();
        policy.capacity_bytes = 4 * 1024 * 1024;
        policy.max_export_bytes = 1024 * 1024;
        policy.limits.max_file_bytes = 1024 * 1024;
        let imports =
            crate::api::boot::import::transport::Service::new(policy, owner.allocation_budget())?;
        let app = http_test::init_service(
            App::new()
                .app_data(web::Data::new(imports))
                .app_data(templates)
                .app_data(owner.clone())
                .wrap(from_fn(crate::ingress::capture_arrival))
                .service(
                    web::scope("/api/channel").configure(super::super::channel::configure_routes),
                )
                .service(
                    web::scope("/api/device").configure(super::super::device::configure_routes),
                )
                .service(
                    web::scope("/api/driver").configure(super::super::driver::configure_routes),
                ),
        )
        .await;

        for (entity, preview_uri) in [
            (
                FlattenEntity::Device,
                "/api/channel/1/import-device-preview",
            ),
            (
                FlattenEntity::DevicePoints,
                "/api/channel/1/import-device-points-preview",
            ),
            (FlattenEntity::Point, "/api/device/7/import-point-preview"),
            (FlattenEntity::Action, "/api/device/7/import-action-preview"),
        ] {
            for locale in ["en-US", "zh-CN"] {
                for bad in [true, false] {
                    let request = http_test::TestRequest::post()
                        .uri(preview_uri)
                        .insert_header(("X-Gateway-Contract", SDK_BOOT_CONTRACT))
                        .insert_header((
                            header::CONTENT_TYPE,
                            "multipart/form-data; boundary=import-fixture",
                        ))
                        .set_payload(multipart(&workbook(entity, locale, &[false, bad])?))
                        .to_request();
                    let response = http_test::call_service(&app, request).await;
                    assert_eq!(response.status(), StatusCode::OK, "{entity}/{locale}");
                    let response: Value = http_test::read_body_json(response).await;
                    let preview = response.get("data").ok_or("missing preview data")?;
                    assert_eq!(preview["totalRows"], 2);
                    assert_eq!(preview["valid"], if bad { 1 } else { 2 });
                    assert_eq!(preview["invalid"], if bad { 1 } else { 0 });
                    let errors = preview["errors"]
                        .as_array()
                        .ok_or("missing preview errors")?;
                    if bad {
                        assert!(!errors.is_empty());
                        assert!(errors.iter().all(|error| error["row"] == 3));
                    } else {
                        assert!(errors.is_empty());
                    }
                }

                let request = http_test::TestRequest::get()
                    .uri(&format!("/api/driver/template/1/{entity}?locale={locale}"))
                    .insert_header(("X-Gateway-Contract", SDK_BOOT_CONTRACT))
                    .to_request();
                let response = http_test::call_service(&app, request).await;
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    response
                        .headers()
                        .get(header::CONTENT_TYPE)
                        .ok_or("missing XLSX mime")?,
                    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                );
                assert!(response
                    .headers()
                    .get(header::CONTENT_DISPOSITION)
                    .ok_or("missing attachment")?
                    .to_str()?
                    .ends_with("_template.xlsx\""));
                let bytes = http_test::read_body(response).await;
                let mut reader = Xlsx::new(Cursor::new(bytes))?;
                let data_name = reader
                    .sheet_names()
                    .first()
                    .ok_or("missing data sheet")?
                    .clone();
                let data = reader.worksheet_range(&data_name)?;
                let expected = DriverSchemas::default().build_template(entity, locale);
                let header = data.rows().next().ok_or("missing exported header")?;
                assert_eq!(header.len(), expected.columns.len());
                for (cell, column) in header.iter().zip(expected.columns) {
                    assert_eq!(cell, &Data::String(column.label));
                }
                let meta = reader.worksheet_range("__meta__")?;
                let fields: serde_json::Map<String, Value> = meta
                    .rows()
                    .skip(1)
                    .map(|row| (row[0].to_string(), Value::String(row[1].to_string())))
                    .collect();
                assert_eq!(fields["boot_contract"], SDK_BOOT_CONTRACT);
                assert_eq!(fields["driver_type"], "import-fixture");
                assert_eq!(fields["locale"], locale);
                assert_eq!(fields["entity"], entity.to_string());
            }
        }

        for (uri, bytes, expected) in [
            (
                "/api/device/999/import-point-preview",
                workbook(FlattenEntity::Point, "en-US", &[false, false])?,
                StatusCode::NOT_FOUND,
            ),
            (
                "/api/device/7/import-point-preview",
                b"truncated workbook".to_vec(),
                StatusCode::BAD_REQUEST,
            ),
            (
                "/api/device/7/import-point-preview",
                workbook(FlattenEntity::Action, "en-US", &[false, false])?,
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let response = http_test::call_service(
                &app,
                http_test::TestRequest::post()
                    .uri(uri)
                    .insert_header((
                        header::CONTENT_TYPE,
                        "multipart/form-data; boundary=import-fixture",
                    ))
                    .set_payload(multipart(&bytes))
                    .to_request(),
            )
            .await;
            assert_eq!(response.status(), expected, "{uri}");
            let bytes = http_test::read_body(response).await;
            let error: Value = serde_json::from_slice(&bytes)?;
            assert!(error.get("message").and_then(Value::as_str).is_some());
        }
        // A fresh valid request recovers after the malformed and wrong-entity files.
        let response = http_test::call_service(
            &app,
            http_test::TestRequest::post()
                .uri("/api/device/7/import-point-preview")
                .insert_header((
                    header::CONTENT_TYPE,
                    "multipart/form-data; boundary=import-fixture",
                ))
                .set_payload(multipart(&workbook(
                    FlattenEntity::Point,
                    "en-US",
                    &[false, false],
                )?))
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let preview: Value = http_test::read_body_json(response).await;
        assert_eq!(preview["data"]["valid"], 2);
        let changes_after: i64 = sea_orm::sqlx::query_scalar("SELECT total_changes()")
            .fetch_one(reader_pool.get_sqlite_connection_pool())
            .await?;
        assert_eq!(
            changes_after, changes_before,
            "preview/download modified the database"
        );
        drop(app);
        tokio::time::timeout(std::time::Duration::from_secs(2), owner.stop()).await??;
        drop(owner);
        repository.close().await?;
        fixture.close().await?;
        Ok(())
    })
}

#[test]
fn original_combined_preview_reports_all_invalid_rows_after_diagnostic_truncation() -> TestResult {
    OwnedSystem::new().block_on(async {
        let fixture = Fixture::new().await?;
        sea_orm::sqlx::query(
            "UPDATE driver SET driver_type='import-fixture', metadata=? WHERE id=1",
        )
        .bind(serde_json::to_string(&DriverSchemas::default())?)
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
        let repository = fixture.installed.open_repository().await?;
        let owner = web_owner()?;
        let templates = template_reads(&repository, owner.allocation_budget())?;
        let imports = crate::api::boot::import::transport::Service::new(
            ng_gateway_domain::settings::TemplateImport::default(),
            owner.allocation_budget(),
        )?;
        let app = http_test::init_service(
            App::new()
                .app_data(templates)
                .app_data(web::Data::new(imports))
                .app_data(owner.clone())
                .wrap(from_fn(crate::ingress::capture_arrival))
                .service(
                    web::scope("/api/channel").configure(super::super::channel::configure_routes),
                ),
        )
        .await;
        for bad_rows in [vec![true; 1000], vec![false; 2]] {
            let invalid = bad_rows.iter().filter(|bad| **bad).count();
            let bytes = workbook(FlattenEntity::DevicePoints, "en-US", &bad_rows)?;
            let response = http_test::call_service(
                &app,
                http_test::TestRequest::post()
                    .uri("/api/channel/1/import-device-points-preview")
                    .insert_header((
                        header::CONTENT_TYPE,
                        "multipart/form-data; boundary=import-fixture",
                    ))
                    .set_payload(multipart(&bytes))
                    .to_request(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body: Value = http_test::read_body_json(response).await;
            assert_eq!(body["data"]["totalRows"], bad_rows.len());
            assert_eq!(body["data"]["invalid"], invalid);
            assert_eq!(body["data"]["valid"], bad_rows.len() - invalid);
            let errors = body["data"]["errors"]
                .as_array()
                .ok_or("missing diagnostics")?;
            assert_eq!(errors.len(), if invalid == 0 { 0 } else { 50 });
        }
        drop(app);
        tokio::time::timeout(std::time::Duration::from_secs(2), owner.stop()).await??;
        repository.close().await?;
        fixture.close().await?;
        Ok(())
    })
}

/// Optional native driver fields exercise the same folded row and original metadata receivers.
fn scalar_schemas() -> DriverSchemas {
    let fields = || {
        [
            ("custom_i", UiDataType::Integer),
            ("custom_f", UiDataType::Float),
            ("custom_b", UiDataType::Boolean),
            ("custom_any", UiDataType::Any),
        ]
        .into_iter()
        .map(|(key, data_type)| {
            Node::Field(Box::new(Field {
                path: key.into(),
                label: ng_gateway_sdk::ui_text!(key),
                data_type,
                default_value: None,
                order: None,
                ui: None,
                rules: None,
                when: None,
            }))
        })
        .collect()
    };
    DriverSchemas {
        device: fields(),
        point: fields(),
        action: fields(),
        ..Default::default()
    }
}

/// Author valid original model inputs with exactly one selected invalid last-row scalar.
fn scalar_workbook(entity: FlattenEntity, locale: &str, case: &str) -> TestResult<Vec<u8>> {
    author_workbook(
        &scalar_schemas(),
        entity,
        locale,
        &[false, false],
        |sheet, row, index, column| {
            let key = column.key.as_str();
            if key.ends_with("custom_i") {
                if row == 2 && case == "fractional_i" {
                    sheet.write_number(row, index, 1.5)?;
                } else if row == 2 && case == "overflow_i" {
                    sheet.write_number(row, index, 9_223_372_036_854_775_808.0)?;
                } else if row == 2 && case == "invalid_i" {
                    sheet.write_string(row, index, "invalid")?;
                } else {
                    sheet.write_number(row, index, 3)?;
                }
            } else if key.ends_with("custom_f") {
                if row == 2 && case == "invalid_f" {
                    sheet.write_string(row, index, "NaN")?;
                } else {
                    sheet.write_number(row, index, -1.25)?;
                }
            } else if key.ends_with("custom_b") {
                if row == 2 && case == "invalid_b" {
                    sheet.write_string(row, index, "invalid")?;
                } else {
                    sheet.write_number(row, index, 2)?;
                }
            } else if key.ends_with("custom_any") || key == "param_default_value" {
                sheet.write_string(
                    row,
                    index,
                    if row == 1 {
                        "18446744073709551615"
                    } else {
                        "null"
                    },
                )?;
            } else if matches!(key, "transform_data_type" | "param_transform_data_type") {
                sheet.write_number(row, index, DataType::Float64 as i16)?;
            } else if key == "param_data_type" {
                sheet.write_number(row, index, DataType::UInt64 as i16)?;
            } else if matches!(key, "transform_scale" | "param_transform_scale") {
                sheet.write_number(row, index, 0.01)?;
            } else if matches!(key, "transform_offset" | "param_transform_offset") {
                sheet.write_number(row, index, -3.125)?;
            } else if matches!(key, "transform_negate" | "param_transform_negate") {
                sheet.write_boolean(row, index, true)?;
            } else {
                return Ok(false);
            }
            Ok(true)
        },
    )
}

#[test]
fn original_four_preview_routes_and_whole_batch_guard_refuse_invalid_optional_cells_then_recover(
) -> TestResult {
    OwnedSystem::new().block_on(async {
        let fixture = Fixture::new().await?;
        fixture.seed(Seed::new(7, "typed existing device")).await?;
        sea_orm::sqlx::query(
            "UPDATE driver SET driver_type='import-fixture', metadata=? WHERE id=1",
        )
        .bind(serde_json::to_string(&scalar_schemas())?)
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
        let (repository, reader_pool) =
            InstalledSqlite::open_at_with_pool(fixture.installed.path()).await?;
        let before: i64 = sea_orm::sqlx::query_scalar("SELECT total_changes()")
            .fetch_one(reader_pool.get_sqlite_connection_pool())
            .await?;
        let owner = web_owner()?;
        let templates = template_reads(&repository, owner.allocation_budget())?;
        let imports = crate::api::boot::import::transport::Service::new(
            ng_gateway_domain::settings::TemplateImport::default(),
            owner.allocation_budget(),
        )?;
        let app = http_test::init_service(
            App::new()
                .app_data(templates)
                .app_data(web::Data::new(imports))
                .app_data(owner.clone())
                .wrap(from_fn(crate::ingress::capture_arrival))
                .service(
                    web::scope("/api/channel").configure(super::super::channel::configure_routes),
                )
                .service(
                    web::scope("/api/device").configure(super::super::device::configure_routes),
                ),
        )
        .await;
        for (entity, uri) in [
            (
                FlattenEntity::Device,
                "/api/channel/1/import-device-preview",
            ),
            (
                FlattenEntity::DevicePoints,
                "/api/channel/1/import-device-points-preview",
            ),
            (FlattenEntity::Point, "/api/device/7/import-point-preview"),
            (FlattenEntity::Action, "/api/device/7/import-action-preview"),
        ] {
            for locale in ["en-US", "zh-CN"] {
                for case in [
                    "fractional_i",
                    "overflow_i",
                    "invalid_i",
                    "invalid_f",
                    "invalid_b",
                    "good",
                ] {
                    let bytes = scalar_workbook(entity, locale, case)?;
                    let response = http_test::call_service(
                        &app,
                        http_test::TestRequest::post()
                            .uri(uri)
                            .insert_header((
                                header::CONTENT_TYPE,
                                "multipart/form-data; boundary=import-fixture",
                            ))
                            .set_payload(multipart(&bytes))
                            .to_request(),
                    )
                    .await;
                    assert_eq!(
                        response.status(),
                        StatusCode::OK,
                        "{entity}/{locale}/{case}"
                    );
                    let body: Value = http_test::read_body_json(response).await;
                    let invalid = usize::from(case != "good");
                    assert_eq!(body["data"]["totalRows"], 2);
                    assert_eq!(
                        body["data"]["invalid"], invalid,
                        "{entity}/{locale}/{case}: {body}"
                    );
                    assert_eq!(body["data"]["valid"], 2 - invalid);
                    let errors = body["data"]["errors"].as_array().ok_or("missing errors")?;
                    if invalid > 0 {
                        assert!(!errors.is_empty());
                        assert!(errors.iter().all(|error| error["row"] == 3));
                    } else {
                        assert!(errors.is_empty());
                    }
                    let parsed = scalar_schemas().parse_template(
                        Cursor::new(bytes),
                        "import-fixture",
                        entity,
                        &Default::default(),
                        || Ok(()),
                    )?;
                    let batch = validate_for_commit(
                        &parsed.template,
                        parsed.rows,
                        locale,
                        &Default::default(),
                        &mut || Ok(()),
                    );
                    if invalid > 0 {
                        assert!(matches!(batch, Err(WebError::UnprocessableEntity(_))));
                    } else {
                        let (rows, errors, _) = batch?;
                        assert_eq!(rows.len(), 2);
                        assert!(errors.is_empty());
                    }
                }
            }
        }
        let after: i64 = sea_orm::sqlx::query_scalar("SELECT total_changes()")
            .fetch_one(reader_pool.get_sqlite_connection_pool())
            .await?;
        assert_eq!(
            before, after,
            "read-only preview changed the actual database"
        );
        drop(app);
        tokio::time::timeout(std::time::Duration::from_secs(2), owner.stop()).await??;
        repository.close().await?;
        fixture.close().await?;
        Ok(())
    })
}

#[test]
fn original_point_and_action_model_converters_keep_affine_fields_and_exact_any_values() -> TestResult
{
    for entity in [FlattenEntity::Point, FlattenEntity::Action] {
        for locale in ["en-US", "zh-CN"] {
            let parsed = scalar_schemas().parse_template(
                Cursor::new(scalar_workbook(entity, locale, "good")?),
                "import-fixture",
                entity,
                &Default::default(),
                || Ok(()),
            )?;
            let (rows, _, _) = validate_for_commit(
                &parsed.template,
                parsed.rows,
                locale,
                &Default::default(),
                &mut || Ok(()),
            )?;
            let context = RowMappingContext {
                entity_id: 37,
                driver_type: "import-fixture".into(),
                locale: locale.into(),
            };
            for (index, row) in rows.iter().enumerate() {
                if entity == FlattenEntity::Point {
                    let model = NewPoint::from_validated_row(row, &context)?;
                    assert_eq!(model.transform_data_type, Some(DataType::Float64));
                    assert_eq!(model.transform_scale, Some(0.01));
                    assert_eq!(model.transform_offset, Some(-3.125));
                    assert!(model.transform_negate);
                } else {
                    let model = NewAction::from_validated_row(row, &context)?;
                    let parameter = model.inputs.0.first().ok_or("missing parameter")?;
                    assert_eq!(parameter.data_type, ModelDataType::UInt64);
                    assert_eq!(
                        parameter.default_value,
                        Some(if index == 0 {
                            Value::from(u64::MAX)
                        } else {
                            Value::Null
                        })
                    );
                    assert_eq!(parameter.transform_data_type, Some(ModelDataType::Float64));
                    assert_eq!(parameter.transform_scale, Some(0.01));
                    assert_eq!(parameter.transform_offset, Some(-3.125));
                    assert!(parameter.transform_negate);
                }
            }
        }
    }
    Ok(())
}
