//! Actual SQLite, typed device lists, admission and final response aliases.
use sqlx::{sqlite::SqliteResultLimitError, Error as SqlxError};
use test::TestRequest;
#[path = "../baseline.rs"]
mod baseline;
#[path = "../owned_system.rs"]
mod fixture;
#[path = "../installed_reader.rs"]
mod installed_reader;

use super::receiver;
use crate::{
    api::boot::app_sub::{ids as app_sub_ids, receiving_tests::baseline::OriginalIds},
    ingress::{
        decode::{Decode, Scope},
        input_error,
        owner::Owner,
    },
    response::{error::WebError, handler::RetainResponse, WebResponse, WebResult},
};
use actix_web::{body::MessageBody, http::StatusCode, test, Responder, ResponseError};
use bytes::Bytes;
use fixture::{receiving, web_owner, Fixture, OwnedSystem, Seed, TestResult};
use ng_gateway_contracts::management::app_sub::{
    AppSubPageRecord, AppSubPageRequest, AppSubPageView, AppSubUpdateRequest,
};
use ng_gateway_domain::{
    domain::app_sub::AppSubInfo,
    error::storage::StorageError,
    ports::app_sub::{AppSubRead, AppSubReadError, AppSubRows},
    web::input::RequestInput,
};
use ng_gateway_models::change::{NullablePatch, Patch};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use ng_gateway_test_support::sqlite::{database_cause, sqlite_row_limit};
use sea_orm::{sqlx, DbErr, RuntimeErr};
use serde::Serialize;
use serde_json::{json, Deserializer, Error as JsonError, Value};
use std::{
    any::type_name,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem::discriminant,
};
type Reply<T> = RequestInput<WebResult<WebResponse<T>>>;

fn params(page: u32, size: u32, filters: &[(&str, Value)]) -> TestResult<AppSubPageRequest> {
    let mut value = json!({"page": page.to_string(), "page_size": size.to_string()});
    let object = value
        .as_object_mut()
        .ok_or("query fixture is not an object")?;
    for (key, value) in filters {
        object.insert((*key).to_owned(), value.clone());
    }
    Ok(serde_json::from_value(value)?)
}
/// Scoped tests may create pressure only after the installed reader fetched its real rows.
async fn with_rows<T, E>(
    fixture: &Fixture,
    selection: AppSubRead,
    input: RequestInput<()>,
    mut receive: impl FnMut(&dyn AppSubRows, RequestInput<()>) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<WebError>,
{
    let mut response = None;
    fixture
        .reader()
        .read(selection, input.storage_credit(), &mut |rows| {
            assert!(response.is_none());
            response = Some(receive(rows, input.context()));
        })
        .await
        .map_err(receiver::failure)?;
    response.unwrap_or_else(|| {
        let error: WebError = StorageError::StorageUnavailable.into();
        Err(E::from(error))
    })
}
async fn list(fixture: &Fixture, owner: &Shared<Owner>) -> WebResult<Reply<Vec<AppSubInfo>>> {
    let input = receiving(owner).map_err(input_error)?;
    with_rows(fixture, AppSubRead::List, input, |rows, input| {
        Ok(receiver::receive_list(rows, input))
    })
    .await
}
async fn page(
    fixture: &Fixture,
    params: AppSubPageRequest,
    owner: &Shared<Owner>,
) -> WebResult<Reply<AppSubPageView>> {
    let input = receiving(owner).map_err(input_error)?;
    let params = super::page_query(params, input.storage_credit())?;
    with_rows(fixture, AppSubRead::Page(params), input, |rows, input| {
        Ok(receiver::receive_page(rows, input))
    })
    .await
}
fn data<T>(reply: &Reply<T>) -> TestResult<&T> {
    match &**reply {
        Ok(value) => value
            .data
            .as_ref()
            .ok_or_else(|| IoError::other("subscription data absent").into()),
        Err(error) => Err(IoError::other(format!("unexpected receiving error: {error}")).into()),
    }
}
fn inner_error<T>(reply: &Reply<T>) -> TestResult<&WebError> {
    match &**reply {
        Err(error) => Ok(error),
        Ok(_) => Err(IoError::other("invalid typed projection was accepted").into()),
    }
}
fn database_error<T>(reply: &Reply<T>) -> TestResult<&DbErr> {
    match inner_error(reply)? {
        WebError::StorageError(error) => database_cause(error)
            .ok_or_else(|| IoError::other(format!("wrong native database cause: {error}")).into()),
        error => Err(IoError::other(format!("wrong database adaptation: {error}")).into()),
    }
}
fn outer_error<T>(result: WebResult<T>) -> TestResult<WebError> {
    match result {
        Err(error) => Ok(error),
        Ok(_) => Err(IoError::other("invalid paging succeeded").into()),
    }
}
fn json_position(error: &DbErr) -> TestResult<(usize, usize)> {
    let DbErr::Query(RuntimeErr::SqlxError(error)) = error else {
        return Err("expected native SQLx query error".into());
    };
    let SqlxError::ColumnDecode { index, source } = error.as_ref() else {
        return Err("expected native column decode error".into());
    };
    assert_eq!(index, "\"device_ids\"");
    let json = source
        .downcast_ref::<JsonError>()
        .ok_or("typed serde source was replaced")?;
    Ok((json.line(), json.column()))
}
fn wire<T: Serialize>(reply: Reply<T>, expected: StatusCode) -> TestResult<Bytes> {
    let response = reply
        .retain_response()
        .respond_to(&TestRequest::get().to_http_request());
    assert_eq!(response.status(), expected);
    response
        .into_body()
        .try_into_bytes()
        .map_err(|_| IoError::other("subscription response is not owned Bytes").into())
}
fn occupy_leaving(original: &ByteBudget, leave: usize) -> StdResult<Buffer<u8>> {
    let bytes = original
        .limit()
        .checked_sub(original.used_bytes())
        .and_then(|available| available.checked_sub(leave))
        .ok_or(StdErrorKind::InvalidInput)?;
    Buffer::try_new(original, bytes, |_| 0)
}
fn ids(values: &[AppSubInfo]) -> Vec<i32> {
    values.iter().map(|value| value.id).collect()
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn subscription_update_distinguishes_clear_from_omission() -> TestResult {
    let budget = ByteBudget::try_new(1024 * 1024)?;
    let mut scope = Scope::new(&budget);
    let mut omitted = Deserializer::from_str(r#"{"id":7}"#);
    let keep = AppSubUpdateRequest::decode(&mut scope, &mut omitted)?;
    assert_eq!(keep.all_devices, Patch::Keep);
    assert_eq!(keep.device_ids, NullablePatch::Keep);
    assert_eq!(keep.priority, Patch::Keep);
    let mut null = Deserializer::from_str(r#"{"id":7,"device_ids":null}"#);
    let clear = AppSubUpdateRequest::decode(&mut scope, &mut null)?;
    assert_eq!(clear.device_ids, NullablePatch::Clear);
    let mut present =
        Deserializer::from_str(r#"{"id":7,"all_devices":false,"device_ids":[9,3,9],"priority":0}"#);
    let assigned = AppSubUpdateRequest::decode(&mut scope, &mut present)?;
    assert_eq!(assigned.all_devices, Patch::Set(false));
    assert_eq!(assigned.device_ids, NullablePatch::Set(vec![9, 3, 9]));
    assert_eq!(assigned.priority, Patch::Set(0));
    for body in [
        r#"{"id":7,"priority":null}"#,
        r#"{"id":7,"deviceIds":null}"#,
    ] {
        let mut invalid = Deserializer::from_str(body);
        assert!(AppSubUpdateRequest::decode(&mut scope, &mut invalid).is_err());
    }
    Ok(())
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
    let reply = list(&fixture, &owner).await?;
    let rows = data(&reply)?;
    assert_eq!(ids(rows), vec![10, 20, 30]);
    assert_eq!(serde_json::to_value(rows)?, expected);
    assert!(rows[0].all_devices);
    assert_eq!(
        rows[0]
            .device_ids
            .as_deref()
            .ok_or("all-devices lost its stored IDs")?,
        &[3, 1, 3, 0, -1, i32::MIN, i32::MAX]
    );
    assert!(rows[1]
        .device_ids
        .as_deref()
        .ok_or("empty list collapsed to SQL NULL")?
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
        let reply = list(&fixture, &owner).await?;
        let actual = database_error(&reply)?;
        assert_eq!(discriminant(actual), discriminant(&expected));
        let oracle_type = type_name::<OriginalIds>();
        let reference = expected.to_string();
        let mut observed = actual.to_string();
        if reference.contains(oracle_type) {
            let storage_type = "ng_gateway_repository::persistence::app_sub::Ids";
            assert!(observed.contains(storage_type));
            observed = observed.replacen(storage_type, oracle_type, 1);
        }
        assert_eq!(observed, reference);
        assert_eq!(
            inner_error(&reply)?.status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        drop(reply);
    }
    fixture.project(&[("device_ids", "NULL")]).await?;
    let reply = list(&fixture, &owner).await?;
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
        let reply = list(&fixture, &owner).await?;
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
    let reply = list(&fixture, &owner).await?;
    assert_eq!(
        data(&reply)?[0]
            .device_ids
            .as_deref()
            .ok_or("valid IDs absent")?,
        &[2, 1, 2]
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
        let reply = list(&fixture, &owner).await?;
        assert_eq!(database_error(&reply)?.to_string(), expected_text);
        assert_eq!(
            json_position(database_error(&reply)?)?,
            json_position(&expected)?
        );
        // the installed reader has dropped its native snapshot by this point.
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
async fn page_list_exact_app_filter_order_and_bounds_match_original() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    let empty = list(&fixture, &owner).await?;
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
            filters: vec![("app_id", json!(1001))],
            expected_ids: vec![20, 30],
        },
        FilterCase {
            filters: vec![("app_id", json!(1002))],
            expected_ids: vec![10, 40],
        },
        FilterCase {
            filters: vec![("app_id", json!(-1))],
            expected_ids: vec![],
        },
    ] {
        let query = params(1, 20, &filters)?;
        let expected = baseline::page(&fixture.db, &query).await?;
        let reply = page(&fixture, query, &owner).await?;
        assert_eq!(page_ids(&data(&reply)?.records), expected_ids);
        assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
        drop(reply);
    }
    let reply = list(&fixture, &owner).await?;
    assert_eq!(ids(data(&reply)?), vec![10, 20, 30, 40]);
    assert_eq!(
        serde_json::to_value(data(&reply)?)?,
        serde_json::to_value(baseline::list(&fixture.db).await?)?
    );
    drop(reply);
    for (number, expected_ids) in [(1, vec![10, 20]), (2, vec![30, 40]), (3, vec![])] {
        let reply = page(&fixture, params(number, 2, &[])?, &owner).await?;
        let value = data(&reply)?;
        assert_eq!(page_ids(&value.records), expected_ids);
        assert_eq!(
            (value.total, value.pages, value.page, value.page_size),
            (4, 2, number, 2)
        );
        drop(reply);
    }
    for (number, size) in [(0, 1), (1, 0), (1, 501), (u32::MAX, u32::MAX)] {
        let error = outer_error(page(&fixture, params(number, size, &[])?, &owner).await)?;
        assert!(matches!(error, WebError::UnprocessableEntity(_)));
        assert_eq!(error.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    for query in [
        params(u32::MAX, 1, &[])?,
        params(1, 500, &[("app_id", json!(9999))])?,
    ] {
        let reply = page(&fixture, query, &owner).await?;
        assert!(data(&reply)?.records.is_empty());
        drop(reply);
    }
    let reply = page(&fixture, params(1, 500, &[])?, &owner).await?;
    assert_eq!(page_ids(&data(&reply)?.records), vec![10, 20, 30, 40]);
    assert_eq!((data(&reply)?.total, data(&reply)?.pages), (4, 1));
    drop(reply);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

fn page_ids(values: &[AppSubPageRecord]) -> Vec<i32> {
    values.iter().map(|row| row.id).collect()
}

#[derive(Clone, Copy)]
enum Shape {
    Page,
    List,
}
impl Shape {
    fn selection(self, input: &RequestInput<()>) -> TestResult<AppSubRead> {
        Ok(match self {
            Self::Page => AppSubRead::Page(super::page_query(
                params(1, 1, &[])?,
                input.storage_credit(),
            )?),
            Self::List => AppSubRead::List,
        })
    }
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
        let refused = fixture
            .reader()
            .read(AppSubRead::List, input.storage_credit(), &mut |_| {
                panic!("row quota failure published a partial snapshot");
            })
            .await
            .err()
            .ok_or("native row quota bypassed")?;
        assert!(matches!(&refused, AppSubReadError::Storage(error)
                if matches!(sqlite_row_limit(error), Some(SqliteResultLimitError::RetainedData { .. }))));
        drop(refused);
        drop(pressure);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        with_rows(
            &fixture,
            shape.selection(&input)?,
            input,
            |rows, input| -> TestResult {
                let pressure = occupy_leaving(&original, 0)?;
                match shape {
                    Shape::Page => assert_capacity(receiver::receive_page(rows, input))?,
                    Shape::List => assert_capacity(receiver::receive_list(rows, input))?,
                }
                drop(pressure);
                Ok(())
            },
        )
        .await?;
        assert_eq!(fixture.rows.used_bytes(), row_baseline);

        // Admit exactly the actual decoder's working reservation, with no room for
        // its first Vec<i32> grow. This distinguishes Scope.was_refused from parsing
        // errors and from the earlier pre-parse working-admission refusal.
        let input = same_origin.context();
        let working =
            app_sub_ids::working_bytes(b"[1]".len()).ok_or("fixture working bound overflow")?;
        with_rows(
            &fixture,
            shape.selection(&input)?,
            input,
            |rows, input| -> TestResult {
                let pressure = occupy_leaving(&original, working)?;
                assert_eq!(original.limit() - original.used_bytes(), working);
                match shape {
                    Shape::Page => assert_capacity(receiver::receive_page(rows, input))?,
                    Shape::List => assert_capacity(receiver::receive_list(rows, input))?,
                }
                drop(pressure);
                Ok(())
            },
        )
        .await?;
        assert_eq!(fixture.rows.used_bytes(), row_baseline);

        let input = same_origin.context();
        assert!(Shared::ptr_eq(input.origin(), same_origin.origin()));
        assert!(Shared::ptr_eq(
            input.storage_credit(),
            same_origin.storage_credit()
        ));
        let selection = shape.selection(&input)?;
        match shape {
            Shape::Page => {
                let reply = with_rows(&fixture, selection, input, |rows, input| -> WebResult<_> {
                    Ok(receiver::receive_page(rows, input))
                })
                .await?;
                output_refusal(reply, &original)?;
            }
            Shape::List => {
                let reply = with_rows(&fixture, selection, input, |rows, input| -> WebResult<_> {
                    Ok(receiver::receive_list(rows, input))
                })
                .await?;
                output_refusal(reply, &original)?;
            }
        }
        let input = same_origin.context();
        let selection = shape.selection(&input)?;
        let bytes = match shape {
            Shape::Page => {
                let reply = with_rows(&fixture, selection, input, |rows, input| -> WebResult<_> {
                    Ok(receiver::receive_page(rows, input))
                })
                .await?;
                wire(reply, StatusCode::OK)?
            }
            Shape::List => {
                let reply = with_rows(&fixture, selection, input, |rows, input| -> WebResult<_> {
                    Ok(receiver::receive_list(rows, input))
                })
                .await?;
                wire(reply, StatusCode::OK)?
            }
        };
        drop(same_origin);
        let body: Value = serde_json::from_slice(&bytes)?;
        let value = match shape {
            Shape::Page => &body["data"]["records"][0]["device_ids"],
            Shape::List => &body["data"][0]["deviceIds"],
        };
        assert_eq!(*value, json!([1]));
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
