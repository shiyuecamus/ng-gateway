//! Actual SQLite, typed native Ids, production receiving and final response aliases.
//! No Gateway/provider lifecycle, raw AppSubModel, or channel-device tree is qualified here.
#[path = "baseline.rs"]
mod baseline;
#[path = "owned_system.rs"]
mod fixture;

use super::receiver;
use crate::ingress::{input_error, owner::Owner};
use actix_web::{body::MessageBody, http::StatusCode, test, Responder, ResponseError};
use bytes::Bytes;
use fixture::{receiving, web_owner, Fixture, OwnedSystem, Seed, TestResult};
use ng_gateway_error::{storage::StorageError, web::WebError, WebResult};
use ng_gateway_models::{
    domain::{
        app_sub::{AppSubInfo, AppSubPageParams},
        common::PageResult,
    },
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::app_sub::read::{AppSubSnapshot, ReadError};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use sea_orm::{sqlx, DatabaseConnection, DbErr, RuntimeErr};
use serde::Serialize;
use serde_json::{json, Value};
use std::{io, mem::discriminant};
type Reply<T> = RequestInput<WebResult<WebResponse<T>>>;

fn params(page: u32, size: u32, filters: &[(&str, Value)]) -> TestResult<AppSubPageParams> {
    let mut value = json!({"page":page,"pageSize":size});
    let object = value
        .as_object_mut()
        .ok_or("query fixture is not an object")?;
    for (key, value) in filters {
        object.insert((*key).to_owned(), value.clone());
    }
    Ok(serde_json::from_value(value)?)
}
async fn list(db: &DatabaseConnection, owner: &Shared<Owner>) -> WebResult<Reply<Vec<AppSubInfo>>> {
    let input = receiving(owner).map_err(input_error)?;
    let snapshot = AppSubSnapshot::list(db.clone(), input.storage_credit())
        .await
        .map_err(receiver::failure)?;
    Ok(receiver::receive_list(snapshot, input))
}
async fn page(
    db: &DatabaseConnection,
    params: AppSubPageParams,
    owner: &Shared<Owner>,
) -> WebResult<Reply<PageResult<AppSubInfo>>> {
    let input = receiving(owner).map_err(input_error)?;
    let snapshot = AppSubSnapshot::page(db.clone(), params, input.storage_credit())
        .await
        .map_err(receiver::failure)?;
    Ok(receiver::receive_page(snapshot, input))
}
fn data<T>(reply: &Reply<T>) -> TestResult<&T> {
    match &**reply {
        Ok(value) => value
            .data
            .as_ref()
            .ok_or_else(|| io::Error::other("subscription data absent").into()),
        Err(error) => Err(io::Error::other(format!("unexpected receiving error: {error}")).into()),
    }
}
fn inner_error<T>(reply: &Reply<T>) -> TestResult<&WebError> {
    match &**reply {
        Err(error) => Ok(error),
        Ok(_) => Err(io::Error::other("invalid typed projection was accepted").into()),
    }
}
fn database_error<T>(reply: &Reply<T>) -> TestResult<&DbErr> {
    match inner_error(reply)? {
        WebError::StorageError(StorageError::DBError(error)) => Ok(error),
        error => Err(io::Error::other(format!("wrong database adaptation: {error}")).into()),
    }
}
fn outer_error<T>(result: WebResult<T>) -> TestResult<WebError> {
    match result {
        Err(error) => Ok(error),
        Ok(_) => Err(io::Error::other("invalid paging succeeded").into()),
    }
}
fn json_position(error: &DbErr) -> TestResult<(usize, usize)> {
    let DbErr::Query(RuntimeErr::SqlxError(error)) = error else {
        return Err("expected native SQLx query error".into());
    };
    let sqlx::Error::ColumnDecode { index, source } = error.as_ref() else {
        return Err("expected native column decode error".into());
    };
    assert_eq!(index, "\"device_ids\"");
    let json = source
        .downcast_ref::<serde_json::Error>()
        .ok_or("typed serde source was replaced")?;
    Ok((json.line(), json.column()))
}
fn wire<T: Serialize>(reply: Reply<T>, expected: StatusCode) -> TestResult<Bytes> {
    let response = reply.respond_to(&test::TestRequest::get().to_http_request());
    assert_eq!(response.status(), expected);
    response
        .into_body()
        .try_into_bytes()
        .map_err(|_| io::Error::other("subscription response is not owned Bytes").into())
}
fn occupy_leaving(original: &ByteBudget, leave: usize) -> io::Result<Buffer<u8>> {
    let bytes = original
        .limit()
        .checked_sub(original.used_bytes())
        .and_then(|available| available.checked_sub(leave))
        .ok_or(io::ErrorKind::InvalidInput)?;
    Buffer::try_new(original, bytes, |_| 0)
}
fn ids(values: &[AppSubInfo]) -> Vec<i32> {
    values.iter().map(|value| value.id).collect()
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn five_fields_sql_null_empty_arrays_and_original_id_order_survive_all_devices() -> TestResult
{
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    for row in [
        Seed {
            priority: -7,
            ..Seed::new(30, None)
        },
        Seed {
            all: true,
            priority: 12,
            ..Seed::new(10, Some("[3,1,3,0,-1,-2147483648,2147483647]"))
        },
        Seed {
            app_id: 1002,
            priority: -3,
            ..Seed::new(20, Some("[]"))
        },
    ] {
        fixture.seed(row).await?;
    }
    let expected = serde_json::to_value(baseline::list(&fixture.db).await?)?;
    let reply = list(&fixture.db, &owner).await?;
    let rows = data(&reply)?;
    assert_eq!(ids(rows), vec![10, 20, 30]);
    assert_eq!(serde_json::to_value(rows)?, expected);
    assert!(rows[0].all_devices);
    assert_eq!(
        rows[0]
            .device_ids
            .as_ref()
            .ok_or("all-devices lost its stored IDs")?
            .0,
        vec![3, 1, 3, 0, -1, i32::MIN, i32::MAX]
    );
    assert!(rows[1]
        .device_ids
        .as_ref()
        .ok_or("empty list collapsed to SQL NULL")?
        .0
        .is_empty());
    assert!(rows[2].device_ids.is_none());
    let body: Value = serde_json::from_slice(&wire(reply, StatusCode::OK)?)?;
    assert_eq!(body["data"], expected);
    for row in body["data"].as_array().ok_or("wire list")? {
        assert_eq!(row.as_object().ok_or("wire row")?.len(), 5);
    }
    assert_eq!(body["data"][1]["deviceIds"], json!([]));
    assert_eq!(body["data"][2]["deviceIds"], Value::Null);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

struct ErrorCase {
    overrides: Vec<(&'static str, &'static str)>,
}
#[actix_web::rt::test(system = "OwnedSystem")]
async fn typed_json_precedes_priority_and_required_null_is_resolved_last() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    fixture.seed(Seed::new(1, Some("[]"))).await?;
    for ErrorCase { overrides } in [
        ErrorCase {
            overrides: vec![
                ("app_id", "'bad-app'"),
                ("device_ids", "'null'"),
                ("priority", "'bad-priority'"),
            ],
        },
        ErrorCase {
            overrides: vec![
                ("app_id", "NULL"),
                ("all_devices", "'bad-bool'"),
                ("device_ids", "'null'"),
            ],
        },
        ErrorCase {
            overrides: vec![
                ("app_id", "NULL"),
                ("device_ids", "'null'"),
                ("priority", "'bad-priority'"),
            ],
        },
        ErrorCase {
            overrides: vec![
                ("all_devices", "1"),
                ("device_ids", "'[\"wrong\"]'"),
                ("priority", "'bad-priority'"),
            ],
        },
        ErrorCase {
            overrides: vec![
                ("app_id", "NULL"),
                ("device_ids", "'[]'"),
                ("priority", "'bad-priority'"),
            ],
        },
        ErrorCase {
            overrides: vec![
                ("app_id", "NULL"),
                ("all_devices", "NULL"),
                ("device_ids", "'[]'"),
            ],
        },
        ErrorCase {
            overrides: vec![("all_devices", "NULL"), ("device_ids", "NULL")],
        },
        ErrorCase {
            overrides: vec![("device_ids", "NULL"), ("priority", "NULL")],
        },
        ErrorCase {
            overrides: vec![("device_ids", "42"), ("priority", "'bad-priority'")],
        },
        ErrorCase {
            overrides: vec![
                ("device_ids", "CAST('[]' AS BLOB)"),
                ("priority", "'bad-priority'"),
            ],
        },
    ] {
        fixture.project(&overrides).await?;
        let expected = baseline::one(&fixture.db)
            .await?
            .err()
            .ok_or("original derive accepted malformed projection")?;
        let reply = list(&fixture.db, &owner).await?;
        let actual = database_error(&reply)?;
        assert_eq!(discriminant(actual), discriminant(&expected));
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(
            inner_error(&reply)?.status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        drop(reply);
    }
    fixture.project(&[("device_ids", "NULL")]).await?;
    let reply = list(&fixture.db, &owner).await?;
    assert!(data(&reply)?[0].device_ids.is_none());
    drop(reply);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn typed_scalar_range_and_trailing_errors_keep_native_message_and_position() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    fixture
        .seed(Seed {
            all: true,
            ..Seed::new(1, Some("[]"))
        })
        .await?;
    for input in [
        "null",
        "true",
        "42",
        "1.5",
        "{}",
        r#""root string""#,
        r#"["1"]"#,
        "[1.0]",
        "[1e0]",
        "[2147483648]",
        "[-2147483649]",
        "[18446744073709551615]",
        "[-9223372036854775808]",
        "[1.7976931348623157e308]",
        "[1e-300]",
        "[true]",
        "[null]",
        "[[1]]",
        "[1] trailing",
        "[1,]",
        r#"["original JSON allocation admission refused"]"#,
    ] {
        fixture.json(input).await?;
        let expected = baseline::one(&fixture.db)
            .await?
            .err()
            .ok_or("original typed Ids accepted invalid input")?;
        let reply = list(&fixture.db, &owner).await?;
        let actual = database_error(&reply)?;
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(json_position(actual)?, json_position(&expected)?);
        assert_eq!(
            inner_error(&reply)?.status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        drop(reply);
    }
    fixture.json("[2,1,2]").await?;
    let reply = list(&fixture.db, &owner).await?;
    assert_eq!(
        data(&reply)?[0]
            .device_ids
            .as_ref()
            .ok_or("valid IDs absent")?
            .0,
        vec![2, 1, 2]
    );
    drop(reply);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn escaped_and_unescaped_long_del_errors_outlive_rows_through_last_wire_alias() -> TestResult
{
    let raw = "\u{7f}".repeat(2048);
    let escaped = r#"\u007f"#.repeat(2048);
    for input in [
        format!("[\"{raw}\"]"),
        format!("[\"{escaped}\"]"),
        format!("\"{raw}\""),
    ] {
        let owner = web_owner()?;
        let original = owner.allocation_budget().clone();
        let baseline_bytes = original.used_bytes();
        let fixture = Fixture::new().await?;
        fixture
            .seed(Seed {
                all: true,
                ..Seed::new(1, Some("[]"))
            })
            .await?;
        fixture.json(&input).await?;
        let row_baseline = fixture.rows.used_bytes();
        let expected = baseline::one(&fixture.db)
            .await?
            .err()
            .ok_or("long typed string was accepted")?;
        let expected_text = expected.to_string();
        assert!(expected_text.contains(r#"\u{7f}"#));
        let reply = list(&fixture.db, &owner).await?;
        assert_eq!(database_error(&reply)?.to_string(), expected_text);
        assert_eq!(
            json_position(database_error(&reply)?)?,
            json_position(&expected)?
        );
        // receive_list has consumed and dropped its native snapshot by this point.
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        let retained = reply.storage_credit().bytes();
        assert!(retained >= expected_text.len());
        assert!(original.used_bytes() >= baseline_bytes + retained);
        let message = inner_error(&reply)?.to_string();
        drop(expected);
        drop(expected_text);
        let bytes = wire(reply, StatusCode::INTERNAL_SERVER_ERROR)?;
        let body: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(body["message"].as_str(), Some(message.as_str()));
        drop(body);
        drop(message);
        fixture.close().await?;
        let held = original.used_bytes();
        assert!(held >= baseline_bytes + retained);
        let alias = bytes.clone();
        let last = bytes.slice(7..31);
        let sample = bytes[7..31].to_vec();
        drop(bytes);
        assert_eq!(original.used_bytes(), held);
        drop(alias);
        assert_eq!(original.used_bytes(), held);
        assert_eq!(last.as_ref(), sample.as_slice());
        drop(last);
        assert_eq!(original.used_bytes(), baseline_bytes);
        owner.stop().await?;
    }
    Ok(())
}

struct FilterCase {
    filters: Vec<(&'static str, Value)>,
    expected_ids: Vec<i32>,
}
#[actix_web::rt::test(system = "OwnedSystem")]
async fn page_list_exact_app_filter_order_ignored_time_and_bounds_match_original() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    let empty = list(&fixture.db, &owner).await?;
    assert!(data(&empty)?.is_empty());
    drop(empty);
    for row in [
        Seed::new(30, Some("[3]")),
        Seed {
            app_id: 1002,
            ..Seed::new(10, None)
        },
        Seed::new(20, Some("[]")),
        Seed {
            app_id: 1002,
            ..Seed::new(40, Some("[4,4]"))
        },
    ] {
        fixture.seed(row).await?;
    }
    for FilterCase {
        filters,
        expected_ids,
    } in [
        FilterCase {
            filters: vec![],
            expected_ids: vec![10, 20, 30, 40],
        },
        FilterCase {
            filters: vec![("appId", json!(1001))],
            expected_ids: vec![20, 30],
        },
        FilterCase {
            filters: vec![("appId", json!(1002))],
            expected_ids: vec![10, 40],
        },
        FilterCase {
            filters: vec![("appId", json!(-1))],
            expected_ids: vec![],
        },
        FilterCase {
            filters: vec![
                ("startTime", json!("2099-01-01T00:00:00Z")),
                ("endTime", json!("2099-01-02T00:00:00Z")),
            ],
            expected_ids: vec![10, 20, 30, 40],
        },
    ] {
        let query = params(1, 20, &filters)?;
        let expected = baseline::page(&fixture.db, query.clone()).await?;
        let reply = page(&fixture.db, query, &owner).await?;
        assert_eq!(ids(&data(&reply)?.records), expected_ids);
        assert_eq!(
            serde_json::to_value(data(&reply)?)?,
            serde_json::to_value(expected)?
        );
        drop(reply);
    }
    let reply = list(&fixture.db, &owner).await?;
    assert_eq!(ids(data(&reply)?), vec![10, 20, 30, 40]);
    assert_eq!(
        serde_json::to_value(data(&reply)?)?,
        serde_json::to_value(baseline::list(&fixture.db).await?)?
    );
    drop(reply);
    for (number, expected_ids) in [(1, vec![10, 20]), (2, vec![30, 40]), (3, vec![])] {
        let reply = page(&fixture.db, params(number, 2, &[])?, &owner).await?;
        let value = data(&reply)?;
        assert_eq!(ids(&value.records), expected_ids);
        assert_eq!(
            (value.total, value.pages, value.page, value.page_size),
            (4, 2, number, 2)
        );
        drop(reply);
    }
    for (number, size) in [(0, 1), (1, 0), (u32::MAX, u32::MAX)] {
        let error = outer_error(page(&fixture.db, params(number, size, &[])?, &owner).await)?;
        assert!(matches!(error, WebError::BadRequest(_)));
        assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
    }
    for query in [
        params(u32::MAX, 1, &[])?,
        params(1, u32::MAX, &[("appId", json!(9999))])?,
    ] {
        let reply = page(&fixture.db, query, &owner).await?;
        assert!(data(&reply)?.records.is_empty());
        drop(reply);
    }
    let reply = page(&fixture.db, params(1, u32::MAX, &[])?, &owner).await?;
    assert_eq!(ids(&data(&reply)?.records), vec![10, 20, 30, 40]);
    assert_eq!((data(&reply)?.total, data(&reply)?.pages), (4, 1));
    drop(reply);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Shape {
    Page,
    List,
}
async fn snapshot(
    shape: Shape,
    fixture: &Fixture,
    input: &RequestInput<()>,
) -> TestResult<AppSubSnapshot> {
    Ok(match shape {
        Shape::Page => {
            AppSubSnapshot::page(
                fixture.db.clone(),
                params(1, 1, &[])?,
                input.storage_credit(),
            )
            .await?
        }
        Shape::List => AppSubSnapshot::list(fixture.db.clone(), input.storage_credit()).await?,
    })
}
fn assert_capacity<T>(reply: Reply<T>) -> TestResult {
    assert!(matches!(inner_error(&reply)?, WebError::TooManyRequests));
    drop(reply);
    Ok(())
}
fn output_refusal<T: Serialize>(reply: Reply<T>, original: &ByteBudget) -> TestResult {
    let pressure = occupy_leaving(original, 0)?;
    drop(wire(reply, StatusCode::TOO_MANY_REQUESTS)?);
    drop(pressure);
    Ok(())
}
#[actix_web::rt::test(system = "OwnedSystem")]
async fn both_shapes_refuse_row_working_typed_vec_and_output_then_recover_same_origin() -> TestResult
{
    for shape in [Shape::Page, Shape::List] {
        let owner = web_owner()?;
        let original = owner.allocation_budget().clone();
        let baseline_bytes = original.used_bytes();
        let fixture = Fixture::new().await?;
        fixture.seed(Seed::new(1, Some("[1]"))).await?;
        let input = receiving(&owner)?;
        let same_origin = input.context();
        let row_baseline = fixture.rows.used_bytes();
        let pressure = occupy_leaving(&fixture.rows, 0)?;
        let refused = AppSubSnapshot::list(fixture.db.clone(), input.storage_credit())
            .await
            .err()
            .ok_or("native row quota bypassed")?;
        assert!(
            matches!(&refused,ReadError::Storage(StorageError::DBError(DbErr::Query(RuntimeErr::SqlxError(error)))) if matches!(error.as_ref(),sqlx::Error::Decode(source) if matches!(source.downcast_ref::<sqlx::sqlite::SqliteResultLimitError>(),Some(sqlx::sqlite::SqliteResultLimitError::RetainedData{..}))))
        );
        drop(refused);
        drop(pressure);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        let selected = snapshot(shape, &fixture, &input).await?;
        let pressure = occupy_leaving(&original, 0)?;
        match shape {
            Shape::Page => assert_capacity(receiver::receive_page(selected, input))?,
            Shape::List => assert_capacity(receiver::receive_list(selected, input))?,
        }
        drop(pressure);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);

        // Admit exactly the actual decoder's working reservation, with no room for
        // its first Vec<i32> grow. This distinguishes Scope.was_refused from parsing
        // errors and from the earlier pre-parse working-admission refusal.
        let input = same_origin.context();
        let selected = snapshot(shape, &fixture, &input).await?;
        let working =
            super::ids::working_bytes(b"[1]".len()).ok_or("fixture working bound overflow")?;
        let pressure = occupy_leaving(&original, working)?;
        assert_eq!(original.limit() - original.used_bytes(), working);
        match shape {
            Shape::Page => assert_capacity(receiver::receive_page(selected, input))?,
            Shape::List => assert_capacity(receiver::receive_list(selected, input))?,
        }
        drop(pressure);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);

        let input = same_origin.context();
        assert!(Shared::ptr_eq(input.origin(), same_origin.origin()));
        assert!(Shared::ptr_eq(
            input.storage_credit(),
            same_origin.storage_credit()
        ));
        let selected = snapshot(shape, &fixture, &input).await?;
        match shape {
            Shape::Page => output_refusal(receiver::receive_page(selected, input), &original)?,
            Shape::List => output_refusal(receiver::receive_list(selected, input), &original)?,
        }
        let input = same_origin.context();
        let selected = snapshot(shape, &fixture, &input).await?;
        let bytes = match shape {
            Shape::Page => wire(receiver::receive_page(selected, input), StatusCode::OK)?,
            Shape::List => wire(receiver::receive_list(selected, input), StatusCode::OK)?,
        };
        drop(same_origin);
        let body: Value = serde_json::from_slice(&bytes)?;
        let value = match shape {
            Shape::Page => &body["data"]["records"][0],
            Shape::List => &body["data"][0],
        };
        assert_eq!(value["deviceIds"], json!([1]));
        drop(body);
        fixture.close().await?;
        let held = original.used_bytes();
        assert!(held > baseline_bytes);
        let alias = bytes.clone();
        let last = bytes.slice(7..31);
        drop(bytes);
        assert_eq!(original.used_bytes(), held);
        drop(alias);
        assert_eq!(original.used_bytes(), held);
        drop(last);
        assert_eq!(original.used_bytes(), baseline_bytes);
        owner.stop().await?;
    }
    Ok(())
}
