//! Actual SQLite, the original PluginInfo derive, receiving and final HTTP owners.
//! The export case exercises only the PluginInfo leaf and real blocking ownership;
//! app/capability snapshot, workbook/output staging, Session, and raw models remain separate.

use test::TestRequest;
#[path = "../owned_system.rs"]
mod fixture;
#[path = "../plugin_query.rs"]
mod plugin_query_tests;

use super::{
    super::opcua_server::{render_received_export, ExportMetadata},
    receiver,
};
use crate::{
    ingress::{
        decode::{Failure, Scope},
        input_error,
        owner::Owner,
    },
    response::{error::WebError, handler::RetainResponse, WebResponse, WebResult},
};
use actix_web::{body::MessageBody, http::StatusCode, test, Responder, ResponseError};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use fixture::{arrival, receiving, web_owner, Fixture, OwnedSystem, Seed, TestResult};
use ng_gateway_contracts::management::plugin::{PluginPageRequest, PluginPageView};
use ng_gateway_domain::{
    domain::plugin::PluginInfo,
    enums::common::{EntityType, OsArch, OsType, SourceType},
    ports::plugin_read::{PluginRead, PluginReadError, PluginRows},
    web::input::RequestInput,
};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::northward::opcua_server::OpcuaServerRuntimeSnapshot;
use ng_gateway_test_support::{
    sqlite::{database_cause, sqlite_row_limit},
    sqlite_rows::SqliteInteger,
};
use sea_orm::{
    sqlx, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, FromQueryResult, Statement,
};
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::sqlite::SqliteResultLimitError;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem::discriminant,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
        Arc,
    },
    time::Duration,
};
use tokio::{sync::oneshot, time};

type Reply<T> = RequestInput<WebResult<WebResponse<T>>>;

struct FilterCase {
    filters: Vec<(&'static str, Value)>,
    expected_ids: Vec<i32>,
}

/// The removed PluginInfo derive's exact original field declarations, decoded
/// by the pinned SeaORM macro. This is a baseline for original NULL/DbErr
/// precedence and field semantics, not a second copy of the new receiver.
#[derive(Debug, Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
struct OriginalPluginInfo {
    id: i32,
    name: String,
    description: Option<String>,
    plugin_type: String,
    source: SqliteInteger<SourceType>,
    version: String,
    boot_contract: String,
    sdk_version: String,
    os_type: SqliteInteger<OsType>,
    os_arch: SqliteInteger<OsArch>,
    size: i64,
    path: String,
    checksum: String,
    metadata: Value,
    created_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
}

async fn original(
    db: &DatabaseConnection,
    id: i32,
) -> TestResult<Result<OriginalPluginInfo, DbErr>> {
    let row = db.query_one_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "SELECT id,name,description,plugin_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata,created_at,updated_at FROM plugin WHERE id=?",
        vec![id.into()],
    )).await?.ok_or("original fixture row is missing")?;
    Ok(OriginalPluginInfo::from_query_result(&row, ""))
}

fn params(page: u32, size: u32, filters: &[(&str, Value)]) -> TestResult<PluginPageRequest> {
    let mut value = json!({"page": page.to_string(), "page_size": size.to_string()});
    let fields = value
        .as_object_mut()
        .ok_or("query fixture is not an object")?;
    for (name, value) in filters {
        fields.insert((*name).to_owned(), value.clone());
    }
    Ok(serde_json::from_value(value)?)
}

async fn page(
    fixture: &Fixture,
    query: PluginPageRequest,
    owner: &Shared<Owner>,
) -> WebResult<Reply<PluginPageView>> {
    let input = receiving(owner).map_err(input_error)?;
    let query = super::page_query(query, input.storage_credit())?;
    fixture
        .read_rows(PluginRead::Page(query), &input, |rows| {
            receiver::receive_page(rows, input.context())
        })
        .await
        .map_err(receiver::failure)?
        .ok_or_else(|| WebError::InternalError("plugin page snapshot missing".into()))
}

async fn list(fixture: &Fixture, owner: &Shared<Owner>) -> WebResult<Reply<Vec<PluginInfo>>> {
    let input = receiving(owner).map_err(input_error)?;
    fixture
        .read_rows(PluginRead::List, &input, |rows| {
            receiver::receive_list(rows, input.context())
        })
        .await
        .map_err(receiver::failure)?
        .ok_or_else(|| WebError::InternalError("plugin list snapshot missing".into()))
}

async fn detail(fixture: &Fixture, id: i32, owner: &Shared<Owner>) -> WebResult<Reply<PluginInfo>> {
    let input = receiving(owner).map_err(input_error)?;
    fixture
        .read_rows(PluginRead::Detail(id), &input, |rows| {
            receiver::receive_detail(rows, input.context())
        })
        .await
        .map_err(receiver::failure)?
        .ok_or_else(|| WebError::NotFound(EntityType::Plugin.to_string()))
}

/// Keep the actual native snapshot alive through the caller's receiving step.
async fn read_fixture<T>(
    fixture: &Fixture,
    selection: PluginRead,
    input: RequestInput<()>,
    mut render: impl FnMut(&dyn PluginRows, RequestInput<()>) -> T,
) -> TestResult<T> {
    fixture
        .read_rows(selection, &input, |rows| render(rows, input.context()))
        .await?
        .ok_or_else(|| "plugin fixture missing".into())
}

fn data<T>(reply: &Reply<T>) -> TestResult<&T> {
    match &**reply {
        Ok(response) => response
            .data
            .as_ref()
            .ok_or_else(|| IoError::other("response omitted data").into()),
        Err(error) => Err(IoError::other(format!("unexpected receiving error: {error}")).into()),
    }
}

fn inner_error<T>(reply: &Reply<T>) -> TestResult<&WebError> {
    match &**reply {
        Err(error) => Ok(error),
        Ok(_) => Err(IoError::other("invalid persisted projection was accepted").into()),
    }
}

fn database_error<T>(reply: &Reply<T>) -> TestResult<&DbErr> {
    match inner_error(reply)? {
        WebError::StorageError(error) => database_cause(error)
            .ok_or_else(|| IoError::other(format!("wrong native database cause: {error}")).into()),
        other => Err(IoError::other(format!("database error category changed: {other}")).into()),
    }
}

fn outer_error<T>(result: WebResult<T>) -> TestResult<WebError> {
    match result {
        Err(error) => Ok(error),
        Ok(_) => Err(IoError::other("invalid request unexpectedly succeeded").into()),
    }
}

fn render<T: Serialize>(reply: Reply<T>, path: &str) -> TestResult<Bytes> {
    let request = TestRequest::get().uri(path).to_http_request();
    let response = reply.retain_response().respond_to(&request);
    assert_eq!(response.status(), StatusCode::OK);
    response
        .into_body()
        .try_into_bytes()
        .map_err(|_| IoError::other("plugin reply did not expose its owned Bytes body").into())
}

fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(StdErrorKind::InvalidInput)?;
    Buffer::try_new(original, available, |_| 0)
}

fn accepted<T>(input: RequestInput<WebResult<T>>) -> TestResult<RequestInput<T>> {
    match input.transpose() {
        Ok(value) => Ok(value),
        Err(error) => Err(IoError::other(format!("receiver fixture failed: {}", *error)).into()),
    }
}

fn refuse_output<T: Serialize>(reply: Reply<T>, original: &ByteBudget) -> TestResult {
    let pressure = occupy(original)?;
    let response = reply
        .retain_response()
        .respond_to(&TestRequest::get().to_http_request());
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    drop(response);
    drop(pressure);
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn all_plugin_fields_and_native_json_values_match_the_original_projection() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    let metadata = r#"{"duplicate":1,"duplicate":2,"u64":18446744073709551615,"wide":9007199254740993,"signed":-9223372036854775808,"float":1e2,"nested":{"x":"界"}}"#;
    fixture
        .seed(Seed {
            metadata,
            ..Seed::new(7, "plugin 界")
        })
        .await?;
    let expected = serde_json::to_value(original(&fixture.db, 7).await??)?;
    let reply = detail(&fixture, 7, &owner).await?;
    assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
    let wire: Value = serde_json::from_slice(&render(reply, "/api/plugin/detail/7")?)?;
    assert_eq!(wire["data"], expected);
    assert_eq!(
        wire["data"]
            .as_object()
            .ok_or("plugin data is not an object")?
            .len(),
        16
    );
    assert_eq!(wire["data"]["metadata"]["duplicate"], 2);
    assert_eq!(wire["data"]["metadata"]["u64"].as_u64(), Some(u64::MAX));
    assert_eq!(
        wire["data"]["metadata"]["wide"].as_u64(),
        Some(9_007_199_254_740_993)
    );
    assert_eq!(wire["data"]["metadata"]["signed"].as_i64(), Some(i64::MIN));

    fixture.project_optional_nulls().await?;
    let expected = serde_json::to_value(original(&fixture.db, 7).await??)?;
    let reply = detail(&fixture, 7, &owner).await?;
    assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
    assert!(data(&reply)?.description.is_none());
    assert!(data(&reply)?.created_at.is_none() && data(&reply)?.updated_at.is_none());
    drop(reply);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn projected_null_and_database_error_precedence_matches_the_original_derive() -> TestResult {
    let owner = web_owner()?;
    let budget = owner.allocation_budget().clone();
    let owner_baseline = budget.used_bytes();
    let fixture = Fixture::new().await?;
    fixture.seed(Seed::new(1, "original valid row")).await?;
    for (name, metadata, created_at, expected_column) in [
        ("NULL", "'{bad'", "created_at", Some("metadata")),
        ("name", "'{bad'", "'not-a-datetime'", Some("metadata")),
        ("name", "NULL", "'not-a-datetime'", Some("created_at")),
        ("NULL", "'{}'", "created_at", None),
        ("name", "NULL", "created_at", None),
    ] {
        fixture.project(name, metadata, created_at).await?;
        let expected = original(&fixture.db, 1)
            .await?
            .err()
            .ok_or("the original macro accepted the invalid projection")?;
        if let Some(column) = expected_column {
            assert!(matches!(expected, DbErr::Query(_)));
            assert!(
                expected.to_string().contains(column),
                "original precedence: {expected}"
            );
        } else {
            assert!(matches!(expected, DbErr::Type(_)));
        }
        let reply = detail(&fixture, 1, &owner).await?;
        let actual = database_error(&reply)?;
        assert_eq!(discriminant(actual), discriminant(&expected));
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(
            inner_error(&reply)?.status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        drop(reply);
    }

    // SQL NULL failed above; JSON text null remains a valid required Value.
    fixture.project("name", "'null'", "created_at").await?;
    let expected = serde_json::to_value(original(&fixture.db, 1).await??)?;
    let reply = detail(&fixture, 1, &owner).await?;
    assert!(data(&reply)?.metadata.is_null());
    assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
    drop(reply);

    // Native SQLx chrono errors copy the actual invalid text into their error.
    // The projection is a controlled ASCII literal; main.plugin remains valid.
    let bad_time = "invalid-date-".repeat(2048);
    let projected_time = format!("'{bad_time}'");
    fixture.project("name", "'{}'", &projected_time).await?;
    let expected = original(&fixture.db, 1)
        .await?
        .err()
        .ok_or("long invalid datetime was accepted by the original macro")?;
    assert!(expected.to_string().contains(&bad_time));
    let reply = detail(&fixture, 1, &owner).await?;
    assert_eq!(database_error(&reply)?.to_string(), expected.to_string());
    assert!(reply.storage_credit().bytes() >= bad_time.len());
    let expected_message = inner_error(&reply)?.to_string();
    let request = TestRequest::get()
        .uri("/api/plugin/detail/1")
        .to_http_request();
    let response = reply.retain_response().respond_to(&request);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = response
        .into_body()
        .try_into_bytes()
        .map_err(|_| IoError::other("datetime error omitted its owned body"))?;
    let wire: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(wire["message"].as_str(), Some(expected_message.as_str()));
    drop(wire);
    drop(request);
    fixture.close().await?;
    let live = budget.used_bytes();
    assert!(live > owner_baseline);
    let alias = bytes.clone();
    let slice = bytes.slice(11..37);
    let expected_slice = bytes[11..37].to_vec();
    drop(bytes);
    assert_eq!(budget.used_bytes(), live);
    drop(alias);
    assert_eq!(budget.used_bytes(), live);
    assert_eq!(&slice[..], expected_slice.as_slice());
    drop(slice);
    assert_eq!(budget.used_bytes(), owner_baseline);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn page_and_list_preserve_id_order_all_filters_and_wildcards() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    for row in [
        Seed {
            plugin_type: "sensor_modbus",
            ..Seed::new(30, "zulu")
        },
        Seed {
            plugin_type: "sensor_modbus",
            source: 1,
            version: "2.0.0",
            sdk_version: "0.0.2",
            os_type: 1,
            os_arch: 0,
            ..Seed::new(10, "alpha_测")
        },
        Seed {
            plugin_type: "sensor-other",
            source: 1,
            ..Seed::new(20, "alphaX测")
        },
        Seed {
            plugin_type: "sensor_modbus",
            source: 1,
            os_arch: 0,
            ..Seed::new(40, "beta")
        },
        Seed {
            plugin_type: "misc",
            version: "3.0.0",
            sdk_version: "0.0.2",
            os_type: 0,
            os_arch: 2,
            ..Seed::new(50, "omega")
        },
    ] {
        fixture.seed(row).await?;
    }
    let reply = list(&fixture, &owner).await?;
    assert_eq!(
        data(&reply)?.iter().map(|row| row.id).collect::<Vec<_>>(),
        [10, 20, 30, 40, 50]
    );
    drop(reply);

    for (id, size) in [(10, i64::MAX), (20, i64::MIN)] {
        sqlx::query("UPDATE plugin SET size=? WHERE id=?")
            .bind(size)
            .bind(id)
            .execute(fixture.seed_db.get_sqlite_connection_pool())
            .await?;
    }
    let edges = page(&fixture, params(1, 2, &[])?, &owner).await?;
    let wire = serde_json::to_value(data(&edges)?)?;
    assert_eq!(wire["records"][0]["size"], "9223372036854775807");
    assert_eq!(wire["records"][1]["size"], "-9223372036854775808");
    assert_eq!(wire["total"], "5");
    drop(edges);
    let cases = [
        FilterCase {
            filters: vec![],
            expected_ids: vec![10, 20, 30, 40, 50],
        },
        FilterCase {
            filters: vec![("name", json!("alpha_测"))],
            expected_ids: vec![10, 20],
        },
        FilterCase {
            filters: vec![("name", json!("%"))],
            expected_ids: vec![10, 20, 30, 40, 50],
        },
        FilterCase {
            filters: vec![("plugin_type", json!("sensor_%"))],
            expected_ids: vec![10, 20, 30, 40],
        },
        FilterCase {
            filters: vec![("version", json!("1.0.0"))],
            expected_ids: vec![20, 30, 40],
        },
        FilterCase {
            filters: vec![("sdk_version", json!("0.0.2"))],
            expected_ids: vec![10, 50],
        },
        FilterCase {
            filters: vec![("version", json!("1%"))],
            expected_ids: vec![],
        },
        FilterCase {
            filters: vec![("sdk_version", json!("0.0.%"))],
            expected_ids: vec![],
        },
        FilterCase {
            filters: vec![("source", json!(1))],
            expected_ids: vec![10, 20, 40],
        },
        FilterCase {
            filters: vec![("os_type", json!(2))],
            expected_ids: vec![20, 30, 40],
        },
        FilterCase {
            filters: vec![("os_arch", json!(0))],
            expected_ids: vec![10, 40],
        },
        FilterCase {
            filters: vec![
                ("name", json!("beta")),
                ("plugin_type", json!("sensor_modbus")),
                ("source", json!(1)),
                ("version", json!("1.0.0")),
                ("sdk_version", json!("0.0.1")),
                ("os_type", json!(2)),
                ("os_arch", json!(0)),
            ],
            expected_ids: vec![40],
        },
    ];
    for FilterCase {
        filters,
        expected_ids,
    } in cases
    {
        let reply = page(&fixture, params(1, 20, &filters)?, &owner).await?;
        let actual = data(&reply)?;
        assert_eq!(
            actual.records.iter().map(|row| row.id).collect::<Vec<_>>(),
            expected_ids
        );
        assert_eq!(actual.total, u64::try_from(expected_ids.len())?);
        assert_eq!(actual.pages, u32::from(!expected_ids.is_empty()));
        drop(reply);
    }
    for (number, expected) in [
        (1, vec![10, 20]),
        (2, vec![30, 40]),
        (3, vec![50]),
        (4, vec![]),
    ] {
        let reply = page(&fixture, params(number, 2, &[])?, &owner).await?;
        let actual = data(&reply)?;
        assert_eq!(
            actual.records.iter().map(|row| row.id).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            (actual.total, actual.pages, actual.page, actual.page_size),
            (5, 3, number, 2)
        );
        drop(reply);
    }
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn missing_detail_and_invalid_paging_stay_distinct_from_valid_huge_empty_pages() -> TestResult
{
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    fixture.seed(Seed::new(1, "one")).await?;
    let missing = outer_error(detail(&fixture, 999, &owner).await)?;
    assert!(matches!(missing, WebError::NotFound(ref entity) if entity == "NORTHWARD_PLUGIN"));
    assert_eq!(missing.status_code(), StatusCode::NOT_FOUND);
    for (number, size) in [(0, 1), (1, 0), (1, 501), (u32::MAX, u32::MAX)] {
        let input = receiving(&owner)?;
        let error = super::page_query(params(number, size, &[])?, input.storage_credit())
            .err()
            .ok_or("invalid paging reached receiving")?;
        assert!(matches!(error, WebError::UnprocessableEntity(_)));
        let reply: Reply<PluginPageView> = input.map(|()| Err(error));
        let response = reply
            .retain_response()
            .respond_to(&TestRequest::get().to_http_request());
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .ok_or("missing error MIME")?,
            "application/json"
        );
        let bytes = response
            .into_body()
            .try_into_bytes()
            .map_err(|_| IoError::other("paging error body missing"))?;
        let value: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(value["error"], "Unprocessable Entity");
    }
    for query in [
        params(u32::MAX, 1, &[])?,
        params(1, 500, &[("name", json!("absent"))])?,
    ] {
        let reply = page(&fixture, query, &owner).await?;
        assert!(data(&reply)?.records.is_empty());
        drop(reply);
    }
    let reply = page(&fixture, params(1, 500, &[])?, &owner).await?;
    assert_eq!(
        (
            data(&reply)?.records.len(),
            data(&reply)?.total,
            data(&reply)?.pages
        ),
        (1, 1, 1)
    );
    drop(reply);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

/// Check receiver refusal while the original native row allocation remains live.
fn refuse_receiving<T>(
    rows: &dyn PluginRows,
    input: RequestInput<()>,
    original: &ByteBudget,
    render: impl FnOnce(&dyn PluginRows, RequestInput<()>) -> Reply<T>,
) -> TestResult<Buffer<u8>> {
    let pressure = occupy(original)?;
    let reply = render(rows, input);
    assert!(matches!(inner_error(&reply)?, WebError::TooManyRequests));
    drop(reply);
    Ok(pressure)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn real_row_and_receiving_refusals_recover_and_all_shapes_keep_the_final_wire_alias(
) -> TestResult {
    for shape in 0..3 {
        let owner = web_owner()?;
        let original = owner.allocation_budget().clone();
        let baseline = original.used_bytes();
        let fixture = Fixture::new().await?;
        let payload = "界".repeat(16 * 1024);
        let metadata = serde_json::to_string(&json!({"payload": &payload}))?;
        fixture
            .seed(Seed {
                metadata: &metadata,
                ..Seed::new(1, "large")
            })
            .await?;
        let row_baseline = fixture.rows.used_bytes();
        let input = receiving(&owner)?;
        let same_origin = input.context();

        // Exhaust actual SQLite row-data credit independently of Web receiving.
        let row_pressure = occupy(&fixture.rows)?;
        let refused = fixture
            .read_rows(PluginRead::Detail(1), &input, |_| ())
            .await
            .err()
            .ok_or("native SQLite row data ignored its real quota")?;
        assert!(
            matches!(&refused, PluginReadError::Storage(error)
                if matches!(sqlite_row_limit(error), Some(SqliteResultLimitError::RetainedData { .. }))),
            "wrong native row refusal: {refused}"
        );
        drop(refused);
        drop(row_pressure);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);

        let select = |input: &RequestInput<()>| -> TestResult<PluginRead> {
            Ok(match shape {
                0 => PluginRead::Page(super::page_query(
                    params(1, 1, &[])?,
                    input.storage_credit(),
                )?),
                1 => PluginRead::List,
                _ => PluginRead::Detail(1),
            })
        };
        let retained = || assert!(fixture.rows.used_bytes() >= row_baseline + metadata.len());
        let selection = select(&input)?;
        let pressure = match shape {
            0 => {
                read_fixture(&fixture, selection, input, |rows, input| {
                    retained();
                    refuse_receiving(rows, input, &original, receiver::receive_page)
                })
                .await??
            }
            1 => {
                read_fixture(&fixture, selection, input, |rows, input| {
                    retained();
                    refuse_receiving(rows, input, &original, receiver::receive_list)
                })
                .await??
            }
            _ => {
                read_fixture(&fixture, selection, input, |rows, input| {
                    retained();
                    refuse_receiving(rows, input, &original, receiver::receive_detail)
                })
                .await??
            }
        };
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        drop(pressure);

        // Receiving can succeed while final output backing is independently refused.
        let input = same_origin.context();
        let selection = select(&input)?;
        match shape {
            0 => refuse_output(
                read_fixture(&fixture, selection, input, receiver::receive_page).await?,
                &original,
            )?,
            1 => refuse_output(
                read_fixture(&fixture, selection, input, receiver::receive_list).await?,
                &original,
            )?,
            _ => refuse_output(
                read_fixture(&fixture, selection, input, receiver::receive_detail).await?,
                &original,
            )?,
        }

        // Reuse the same arrival and actual receipt after the refusals retire.
        let input = same_origin.context();
        assert!(Shared::ptr_eq(input.origin(), same_origin.origin()));
        assert!(Shared::ptr_eq(
            input.storage_credit(),
            same_origin.storage_credit()
        ));
        let selection = select(&input)?;
        let wire = match shape {
            0 => {
                let reply =
                    read_fixture(&fixture, selection, input, receiver::receive_page).await?;
                assert_eq!(
                    data(&reply)?.records[0].metadata["payload"].as_str(),
                    Some(payload.as_str())
                );
                render(reply, "/api/plugin/page")?
            }
            1 => {
                let reply =
                    read_fixture(&fixture, selection, input, receiver::receive_list).await?;
                assert_eq!(
                    data(&reply)?[0].metadata["payload"].as_str(),
                    Some(payload.as_str())
                );
                render(reply, "/api/plugin/list")?
            }
            _ => {
                let reply =
                    read_fixture(&fixture, selection, input, receiver::receive_detail).await?;
                assert_eq!(
                    data(&reply)?.metadata["payload"].as_str(),
                    Some(payload.as_str())
                );
                render(reply, "/api/plugin/detail/1")?
            }
        };
        drop(same_origin);
        let observed: Value = serde_json::from_slice(&wire)?;
        let row = match shape {
            0 => &observed["data"]["records"][0],
            1 => &observed["data"][0],
            _ => &observed["data"],
        };
        assert_eq!(row["metadata"]["payload"].as_str(), Some(payload.as_str()));
        drop(observed);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        fixture.close().await?;
        let live = original.used_bytes();
        assert!(live > baseline);
        let alias = wire.clone();
        let slice = wire.slice(7..31);
        let expected = wire[7..31].to_vec();
        drop(wire);
        assert_eq!(original.used_bytes(), live);
        drop(alias);
        assert_eq!(original.used_bytes(), live);
        assert_eq!(&slice[..], expected.as_slice());
        drop(slice);
        assert_eq!(original.used_bytes(), baseline);
        owner.stop().await?;
    }
    Ok(())
}

/// Release the actual blocking thread on success and every unwinding path.
struct Release(Option<Sender<()>>);
impl Release {
    fn finish(mut self) -> TestResult {
        self.0
            .take()
            .ok_or("export gate was already released")?
            .send(())?;
        Ok(())
    }
}
impl Drop for Release {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

/// An ordinary typed render input, not a live server/capability observation.
fn empty_render_snapshot() -> OpcuaServerRuntimeSnapshot {
    OpcuaServerRuntimeSnapshot {
        namespace_index: 1,
        namespace_uri: "urn:fixture:namespace".into(),
        application_uri: "urn:fixture:app".into(),
        product_uri: "urn:fixture:product".into(),
        bind_addr: "127.0.0.1:0".into(),
        advertised_endpoints: Vec::new(),
        cert_summary: None,
        materialized: Vec::new(),
    }
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn export_leaf_full_decode_moves_strings_and_real_worker_survives_waiter_loss_until_join(
) -> TestResult {
    let owner = web_owner()?;
    let budget = owner.allocation_budget().clone();
    let baseline = budget.used_bytes();
    let fixture = Fixture::new().await?;
    let payload = "v".repeat(32 * 1024);
    let metadata = serde_json::to_string(&json!({"payload": &payload}))?;
    fixture
        .seed(Seed {
            plugin_type: "opcua-server",
            metadata: &metadata,
            ..Seed::new(1, "export-leaf")
        })
        .await?;

    // Metadata and dates are not among the two exported Strings, but their
    // original complete decode must still precede that projection.
    for (metadata, created) in [("'{bad'", "created_at"), ("'{}'", "'invalid-date'")] {
        fixture.project("name", metadata, created).await?;
        let expected = original(&fixture.db, 1)
            .await?
            .err()
            .ok_or("original invalid leaf decoded")?;
        let input = receiving(&owner)?;
        let reply = read_fixture(
            &fixture,
            PluginRead::Detail(1),
            input,
            receiver::receive_info,
        )
        .await?;
        let actual = match &*reply {
            Err(WebError::StorageError(error)) => {
                database_cause(error).ok_or("projection lost its native database cause")?
            }
            Err(error) => {
                return Err(IoError::other(format!("wrong complete leaf error: {error}")).into())
            }
            Ok(_) => return Err("export leaf skipped full PluginInfo decode".into()),
        };
        assert_eq!(actual.to_string(), expected.to_string());
        drop(reply);
    }
    fixture.clear_projection().await?;
    let arrival = arrival(&owner)?;
    let context = arrival.fixed(())?;
    let received = accepted(
        read_fixture(
            &fixture,
            PluginRead::Detail(1),
            context,
            receiver::receive_info,
        )
        .await?,
    )?;
    assert!(Shared::ptr_eq(received.origin(), &arrival.business));
    let type_pointer = received.plugin_type.as_ptr();
    let version_pointer = received.version.as_ptr();
    let app_name = received.derive(|| {
        let mut scope = Scope::new(received.origin().allocation_budget());
        let name = scope
            .string::<Failure>("fixture-app")
            .map_err(|_| IoError::from(StdErrorKind::OutOfMemory))?;
        Ok((name, scope.into_credit()))
    })?;
    let plugin = accepted(ExportMetadata::receive(app_name, received))?;
    let admitted = plugin.storage_credit().bytes();
    assert!(admitted >= payload.len());
    assert_eq!(plugin.plugin_type.as_ptr(), type_pointer);
    assert_eq!(plugin.plugin_version.as_ptr(), version_pointer);
    fixture.close().await?;

    let context = plugin.context();
    let completed = Arc::new(AtomicBool::new(false));
    let finished = Arc::clone(&completed);
    let original = budget.clone();
    let (entered, entering) = oneshot::channel();
    let (release, releasing) = mpsc::channel();
    let release = Release(Some(release));
    let waiter = tokio::spawn(async move {
        arrival
            .blocking(context, plugin, move |plugin| {
                assert!(plugin.storage_credit().is_admitted_by(&original));
                assert_eq!(plugin.storage_credit().bytes(), admitted);
                let _ = entered.send(());
                releasing.recv().map_err(|_| WebError::ServiceUnavailable)?;
                assert_eq!(plugin.plugin_type, "opcua-server");
                assert_eq!(plugin.plugin_version, "1.0.0");
                // This is the production worker helper. App/snapshot/workbook and
                // output staging are verified separately by the bounded export service tests.
                let bytes = render_received_export(
                    &plugin,
                    &empty_render_snapshot(),
                    &Default::default(),
                    &mut || Ok(()),
                )?
                .save_to_buffer()
                .map_err(|error| WebError::InternalError(error.to_string()))?;
                assert!(bytes.starts_with(b"PK"));
                drop(bytes);
                finished.store(true, Ordering::Release);
                Ok(())
            })
            .await
    });
    time::timeout(Duration::from_secs(5), entering).await??;
    waiter.abort();
    assert!(waiter.await.is_err_and(|error| error.is_cancelled()));
    assert!(!completed.load(Ordering::Acquire));
    assert!(budget.used_bytes() >= baseline + admitted);
    let mut stopped = Box::pin(owner.stop());
    assert!(futures_util::poll!(stopped.as_mut()).is_pending());
    assert!(!owner.is_retired());
    drop(stopped);
    release.finish()?;
    time::timeout(Duration::from_secs(5), owner.stop()).await??;
    assert!(completed.load(Ordering::Acquire));
    assert!(owner.is_retired());
    drop(owner);
    assert_eq!(budget.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}
