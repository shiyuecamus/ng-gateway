//! Child of api::boot::device, alongside receiver.rs and fixture.rs.
//! Actual SQLite rows, the original derive baseline, Web output owners and the
//! production matching/blocking APIs are exercised without a Gateway or XLSX.
//! Earlier workbook/Parsed-map/point/error allocations are not qualified here.

use super::{super::topology, fixture, receiver};
use crate::{
    ingress::{input_error, owner::Owner},
    response::{error::WebError, handler::RetainResponse, WebResponse, WebResult},
};
use actix_web::{body::MessageBody, http::StatusCode, test, Responder, ResponseError};
use bytes::Bytes;
use fixture::{arrival, receiving, web_owner, Fixture, OwnedSystem, Seed, TestResult};
use ng_gateway_contracts::management::device::{
    DeviceDetailView, DeviceListView, DevicePageRequest, DevicePageView,
};
use ng_gateway_domain::{
    domain::common::{SortOrder, SortParams},
    enums::common::{EntityType, Status},
    ports::topology::{DeviceRead, DeviceRows, TopologyReadError},
    web::input::{InputParts, RequestInput},
};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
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
    mem::{discriminant, size_of},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
        Arc,
    },
    time::Duration,
};
use test::TestRequest;
use tokio::{sync::oneshot, time};

type Reply<T> = RequestInput<WebResult<WebResponse<T>>>;

/// Original six fields delegated to the pinned derive, not a receiver mirror.
#[derive(Debug, Serialize, FromQueryResult)]
struct OriginalDeviceInfo {
    id: i32,
    channel_id: i32,
    device_name: String,
    device_type: String,
    status: SqliteInteger<Status>,
    driver_config: Option<Value>,
}

async fn original(
    db: &DatabaseConnection,
    id: i32,
) -> TestResult<Result<OriginalDeviceInfo, DbErr>> {
    let row = db.query_one_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "SELECT id,channel_id,device_name,device_type,status,driver_config FROM device WHERE id=?",
        vec![id.into()],
    )).await?.ok_or("original device projection is absent")?;
    Ok(OriginalDeviceInfo::from_query_result(&row, ""))
}

fn params(page: u32, size: u32, filters: &[(&str, Value)]) -> TestResult<DevicePageRequest> {
    let mut value = json!({"page": page.to_string(), "page_size": size.to_string()});
    let object = value
        .as_object_mut()
        .ok_or("query fixture is not an object")?;
    for (key, value) in filters {
        object.insert((*key).to_owned(), value.clone());
    }
    Ok(serde_json::from_value(value)?)
}

fn sort(field: Option<&str>, direction: Option<SortOrder>) -> SortParams {
    SortParams {
        sort_by: field.map(str::to_owned),
        sort_order: direction,
    }
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn clear_targets_keep_parent_scope_order_and_request_credit() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    for (id, channel_id, name) in [(7, 1, "last"), (3, 1, "first"), (1, 2, "outside")] {
        fixture
            .seed(Seed {
                channel_id,
                ..Seed::new(id, name)
            })
            .await?;
    }
    sqlx::query("INSERT INTO point(id,device_id,name,key,driver_config) VALUES (11,7,'outside','x','{}'),(9,3,'last','y','{}'),(4,3,'first','z','{}')")
        .execute(fixture.seed_db.get_sqlite_connection_pool())
        .await?;
    let reader = fixture.reader();
    let input = receiving(&owner)?;
    let original = input.storage_credit().bytes();
    let retention = input.context().into_parts().retention;
    let device_ids = reader.device_ids(1, &retention).await?;
    assert_eq!(&device_ids[..], &[3, 7]);
    assert!(Shared::ptr_eq(
        input.storage_credit(),
        device_ids.storage_credit()
    ));
    assert_eq!(
        input.storage_credit().bytes() - original,
        2 * size_of::<i32>()
    );

    let point_ids = reader.point_ids(3, &retention).await?;
    assert_eq!(&point_ids[..], &[4, 9]);
    assert!(Shared::ptr_eq(
        input.storage_credit(),
        point_ids.storage_credit()
    ));
    assert_eq!(
        input.storage_credit().bytes() - original,
        4 * size_of::<i32>()
    );

    let absent = reader.point_ids(i32::MAX, &retention).await?;
    assert!(absent.is_empty());
    assert_eq!(
        input.storage_credit().bytes() - original,
        4 * size_of::<i32>()
    );
    drop((absent, point_ids, device_ids, retention, input));
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

async fn receive<T>(
    fixture: &Fixture,
    selection: DeviceRead,
    input: RequestInput<()>,
    mut with_rows: impl FnMut(&dyn DeviceRows, RequestInput<()>) -> T,
) -> WebResult<T> {
    let retention = input.into_parts().retention;
    let mut response = None;
    fixture
        .reader()
        .read_devices(selection, &retention, &mut |rows| {
            response = Some(with_rows(rows, retention.clone().wrap(())));
        })
        .await
        .map_err(topology::failure)?;
    response.ok_or_else(|| WebError::NotFound(EntityType::Device.to_string()))
}

async fn page(
    fixture: &Fixture,
    query: DevicePageRequest,
    owner: &Shared<Owner>,
) -> WebResult<Reply<DevicePageView>> {
    let input = receiving(owner).map_err(input_error)?;
    let query = super::page_query(query, input.storage_credit())?;
    receive(
        fixture,
        DeviceRead::Page(query),
        input,
        receiver::receive_page,
    )
    .await
}

async fn by_channel(
    fixture: &Fixture,
    channel: i32,
    sort: SortParams,
    owner: &Shared<Owner>,
) -> WebResult<Reply<DeviceListView>> {
    let input = receiving(owner).map_err(input_error)?;
    receive(
        fixture,
        DeviceRead::ByChannel(channel, sort),
        input,
        receiver::receive_by_channel,
    )
    .await
}

async fn detail(
    fixture: &Fixture,
    id: i32,
    owner: &Shared<Owner>,
) -> WebResult<Reply<DeviceDetailView>> {
    let input = receiving(owner).map_err(input_error)?;
    receive(
        fixture,
        DeviceRead::Detail(id),
        input,
        receiver::receive_detail,
    )
    .await
}

fn data<T>(reply: &Reply<T>) -> TestResult<&T> {
    match &**reply {
        Ok(response) => response
            .data
            .as_ref()
            .ok_or_else(|| IoError::other("response data missing").into()),
        Err(error) => Err(IoError::other(format!("unexpected receiving error: {error}")).into()),
    }
}

fn inner_error<T>(reply: &Reply<T>) -> TestResult<&WebError> {
    match &**reply {
        Err(error) => Ok(error),
        Ok(_) => Err(IoError::other("invalid device projection was accepted").into()),
    }
}

fn outer_error<T>(value: WebResult<T>) -> TestResult<WebError> {
    match value {
        Err(error) => Ok(error),
        Ok(_) => Err(IoError::other("invalid request succeeded").into()),
    }
}

fn accepted<T>(input: RequestInput<WebResult<T>>) -> TestResult<RequestInput<T>> {
    match input.transpose() {
        Ok(value) => Ok(value),
        Err(error) => Err(IoError::other(format!("receiving fixture failed: {}", *error)).into()),
    }
}

fn render<T: Serialize>(reply: Reply<T>, path: &str) -> TestResult<Bytes> {
    let response = reply
        .retain_response()
        .respond_to(&TestRequest::get().uri(path).to_http_request());
    assert_eq!(response.status(), StatusCode::OK);
    response
        .into_body()
        .try_into_bytes()
        .map_err(|_| IoError::other("device body is not owned Bytes").into())
}

fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(StdErrorKind::InvalidInput)?;
    Buffer::try_new(original, available, |_| 0)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn six_fields_optional_json_and_original_deferred_null_errors_are_preserved() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    let config = r#"{"x":1,"x":2,"unsigned":18446744073709551615,"wide":9007199254740993,"nested":{"name":"界"}}"#;
    fixture
        .seed(Seed {
            config,
            ..Seed::new(1, "device 界")
        })
        .await?;
    let expected = serde_json::to_value(original(&fixture.db, 1).await??)?;
    let reply = detail(&fixture, 1, &owner).await?;
    assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
    let wire: Value = serde_json::from_slice(&render(reply, "/api/device/detail/1")?)?;
    assert_eq!(wire["data"], expected);
    assert_eq!(
        wire["data"]
            .as_object()
            .ok_or("device wire is not an object")?
            .len(),
        6
    );
    assert_eq!(wire["data"]["driver_config"]["x"], 2);
    assert_eq!(
        wire["data"]["driver_config"]["unsigned"].as_u64(),
        Some(u64::MAX)
    );
    assert_eq!(
        wire["data"]["driver_config"]["wide"].as_u64(),
        Some(9_007_199_254_740_993)
    );

    for (expression, sql_null) in [("NULL", true), ("'null'", false)] {
        fixture.project("device_name", "status", expression).await?;
        let expected = serde_json::to_value(original(&fixture.db, 1).await??)?;
        let reply = detail(&fixture, 1, &owner).await?;
        assert_eq!(data(&reply)?.driver_config.is_none(), sql_null);
        if !sql_null {
            assert_eq!(data(&reply)?.driver_config, Some(Value::Null));
        }
        assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
        drop(reply);
    }
    for (name, status, config) in [
        ("NULL", "status", "'{bad'"),
        ("NULL", "23", "'{bad'"),
        ("device_name", "NULL", "'{bad'"),
        ("NULL", "status", "'{}'"),
    ] {
        fixture.project(name, status, config).await?;
        let expected = original(&fixture.db, 1)
            .await?
            .err()
            .ok_or("original macro accepted invalid projection")?;
        let reply = detail(&fixture, 1, &owner).await?;
        let actual = match inner_error(&reply)? {
            WebError::StorageError(error) => {
                database_cause(error).ok_or("projection lost its native database cause")?
            }
            other => return Err(IoError::other(format!("wrong error category: {other}")).into()),
        };
        assert_eq!(discriminant(actual), discriminant(&expected));
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(
            inner_error(&reply)?.status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        drop(reply);
    }
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

struct FilterCase {
    filters: Vec<(&'static str, Value)>,
    expected_ids: Vec<i32>,
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn sort_whitelist_defaults_ties_and_filters_keep_the_original_sql() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    for row in [
        Seed {
            kind: "sensor_modbus",
            ..Seed::new(30, "zulu")
        },
        Seed {
            kind: "sensorA",
            status: 1,
            ..Seed::new(10, "alpha_测")
        },
        Seed {
            channel_id: 2,
            kind: "sensorB",
            ..Seed::new(20, "alphaX测")
        },
        Seed {
            channel_id: 2,
            kind: "other",
            status: 1,
            ..Seed::new(40, "zulu")
        },
        Seed {
            kind: "other",
            ..Seed::new(50, "beta")
        },
    ] {
        fixture.seed(row).await?;
    }
    let cases = [
        FilterCase {
            filters: vec![],
            expected_ids: vec![10, 20, 30, 40, 50],
        },
        FilterCase {
            filters: vec![("sort_by", json!("device_name"))],
            expected_ids: vec![20, 10, 50, 30, 40],
        },
        FilterCase {
            filters: vec![
                ("sort_by", json!("device_name")),
                ("sort_order", json!("desc")),
            ],
            expected_ids: vec![30, 40, 50, 10, 20],
        },
        FilterCase {
            filters: vec![("sort_by", json!("id")), ("sort_order", json!("desc"))],
            expected_ids: vec![50, 40, 30, 20, 10],
        },
        FilterCase {
            filters: vec![("sort_by", json!("unknown")), ("sort_order", json!("desc"))],
            expected_ids: vec![10, 20, 30, 40, 50],
        },
        FilterCase {
            filters: vec![
                ("sort_by", json!("deviceName")),
                ("sort_order", json!("desc")),
            ],
            expected_ids: vec![10, 20, 30, 40, 50],
        },
        FilterCase {
            filters: vec![("sort_order", json!("desc"))],
            expected_ids: vec![10, 20, 30, 40, 50],
        },
        FilterCase {
            filters: vec![("device_name", json!("alpha_测"))],
            expected_ids: vec![10, 20],
        },
        FilterCase {
            filters: vec![("device_name", json!("%"))],
            expected_ids: vec![10, 20, 30, 40, 50],
        },
        FilterCase {
            filters: vec![("device_type", json!("sensor_"))],
            expected_ids: vec![10, 20, 30],
        },
        FilterCase {
            filters: vec![("channel_id", json!(1)), ("status", json!(0))],
            expected_ids: vec![30, 50],
        },
        FilterCase {
            filters: vec![
                ("channel_id", json!(1)),
                ("status", json!(0)),
                ("device_type", json!("other")),
            ],
            expected_ids: vec![50],
        },
        FilterCase {
            filters: vec![("channel_id", json!(-1))],
            expected_ids: vec![],
        },
        FilterCase {
            filters: vec![("status", json!(7))],
            expected_ids: vec![],
        },
    ];
    for FilterCase {
        filters,
        expected_ids,
    } in cases
    {
        let reply = page(&fixture, params(1, 20, &filters)?, &owner).await?;
        assert_eq!(
            data(&reply)?
                .records
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            expected_ids
        );
        assert_eq!(data(&reply)?.total, u64::try_from(expected_ids.len())?);
        assert_eq!(data(&reply)?.pages, u32::from(!expected_ids.is_empty()));
        assert_eq!(
            serde_json::to_value(data(&reply)?)?["total"],
            expected_ids.len().to_string()
        );
        drop(reply);
    }
    for (ordering, ids) in [
        (SortParams::default(), vec![10, 50, 30]),
        (
            sort(Some("unknown"), Some(SortOrder::Desc)),
            vec![10, 50, 30],
        ),
        (sort(None, Some(SortOrder::Desc)), vec![10, 50, 30]),
        (
            sort(Some("device_name"), Some(SortOrder::Desc)),
            vec![30, 50, 10],
        ),
        (sort(Some("id"), Some(SortOrder::Desc)), vec![50, 30, 10]),
    ] {
        let reply = by_channel(&fixture, 1, ordering, &owner).await?;
        assert_eq!(
            data(&reply)?.0.iter().map(|row| row.id).collect::<Vec<_>>(),
            ids
        );
        drop(reply);
    }
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn paging_bounds_empty_windows_and_missing_channel_and_device_remain_distinct() -> TestResult
{
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    for (id, name) in [(3, "c"), (1, "a"), (2, "b")] {
        fixture.seed(Seed::new(id, name)).await?;
    }
    for (number, ids) in [(1, vec![1, 2]), (2, vec![3]), (3, vec![])] {
        let reply = page(&fixture, params(number, 2, &[])?, &owner).await?;
        let actual = data(&reply)?;
        assert_eq!(
            actual.records.iter().map(|row| row.id).collect::<Vec<_>>(),
            ids
        );
        assert_eq!(
            (actual.total, actual.pages, actual.page, actual.page_size),
            (3, 2, number, 2)
        );
        drop(reply);
    }
    let reply = by_channel(&fixture, 999, SortParams::default(), &owner).await?;
    assert!(data(&reply)?.0.is_empty());
    drop(reply);
    let missing = outer_error(detail(&fixture, 999, &owner).await)?;
    assert!(matches!(missing,WebError::NotFound(ref value) if value=="DEVICE"));
    assert_eq!(missing.status_code(), StatusCode::NOT_FOUND);
    for (number, size) in [(0, 1), (1, 0), (1, 501), (u32::MAX, u32::MAX)] {
        let error = outer_error(page(&fixture, params(number, size, &[])?, &owner).await)?;
        assert!(matches!(error, WebError::UnprocessableEntity(_)));
        assert_eq!(error.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    for query in [
        params(u32::MAX, 1, &[])?,
        params(1, 500, &[("device_name", json!("absent"))])?,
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
        (3, 3, 1)
    );
    drop(reply);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn native_row_and_receiving_quota_recover_in_the_same_domain_and_wire_alias() -> TestResult {
    for shape in 0..3 {
        let owner = web_owner()?;
        let budget = owner.allocation_budget().clone();
        let baseline = budget.used_bytes();
        let fixture = Fixture::new().await?;
        let payload = "界".repeat(16 * 1024);
        let config = serde_json::to_string(&json!({"payload":&payload}))?;
        fixture
            .seed(Seed {
                config: &config,
                ..Seed::new(1, "large")
            })
            .await?;
        let row_baseline = fixture.rows.used_bytes();
        let input = receiving(&owner)?;
        let same_origin = input.context();
        let row_pressure = occupy(&fixture.rows)?;
        let retention = input.context().into_parts().retention;
        let refused = fixture
            .reader()
            .read_devices(DeviceRead::Detail(1), &retention, &mut |_| {
                panic!("unexpected retained row")
            })
            .await
            .err()
            .ok_or("native row quota was bypassed")?;
        drop(retention);
        assert!(matches!(&refused, TopologyReadError::Storage(error)
                if matches!(sqlite_row_limit(error), Some(SqliteResultLimitError::RetainedData { .. }))));
        drop(refused);
        drop(row_pressure);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        let selection = |input: &RequestInput<()>| -> TestResult<DeviceRead> {
            Ok(match shape {
                0 => DeviceRead::Page(super::page_query(
                    params(1, 1, &[])?,
                    input.storage_credit(),
                )?),
                1 => DeviceRead::ByChannel(1, SortParams::default()),
                _ => DeviceRead::Detail(1),
            })
        };
        receive(
            &fixture,
            selection(&input)?,
            input,
            |rows, input| -> TestResult {
                assert!(fixture.rows.used_bytes() >= row_baseline + config.len());
                let _pressure = occupy(&budget)?;
                match shape {
                    0 => assert!(matches!(
                        inner_error(&receiver::receive_page(rows, input))?,
                        WebError::TooManyRequests
                    )),
                    1 => assert!(matches!(
                        inner_error(&receiver::receive_by_channel(rows, input))?,
                        WebError::TooManyRequests
                    )),
                    _ => assert!(matches!(
                        inner_error(&receiver::receive_detail(rows, input))?,
                        WebError::TooManyRequests
                    )),
                }
                Ok(())
            },
        )
        .await??;
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        let input = same_origin.context();
        assert!(Shared::ptr_eq(input.origin(), same_origin.origin()));
        assert!(Shared::ptr_eq(
            input.storage_credit(),
            same_origin.storage_credit()
        ));
        let wire = receive(
            &fixture,
            selection(&input)?,
            input,
            |rows, input| match shape {
                0 => render(receiver::receive_page(rows, input), "/api/device/page"),
                1 => render(
                    receiver::receive_by_channel(rows, input),
                    "/api/channel/1/sub-devices",
                ),
                _ => render(
                    receiver::receive_detail(rows, input),
                    "/api/device/detail/1",
                ),
            },
        )
        .await??;
        drop(same_origin);
        let observed: Value = serde_json::from_slice(&wire)?;
        let config = match shape {
            0 => &observed["data"]["records"][0]["driver_config"],
            1 => &observed["data"][0]["driver_config"],
            _ => &observed["data"]["driver_config"],
        };
        assert_eq!(config["payload"].as_str(), Some(payload.as_str()));
        drop(observed);
        fixture.close().await?;
        let live = budget.used_bytes();
        assert!(live > baseline);
        let alias = wire.clone();
        let slice = wire.slice(7..31);
        let expected = wire[7..31].to_vec();
        drop(wire);
        assert_eq!(budget.used_bytes(), live);
        drop(alias);
        assert_eq!(budget.used_bytes(), live);
        assert_eq!(&slice[..], expected.as_slice());
        drop(slice);
        assert_eq!(budget.used_bytes(), baseline);
        owner.stop().await?;
    }
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn by_channel_preserves_sql_identity_order() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    let encoding: String = sqlx::query_scalar("PRAGMA encoding")
        .fetch_one(fixture.db.get_sqlite_connection_pool())
        .await?;
    assert_eq!(encoding, "UTF-8");
    // Projection-only duplicate identities/names leave the boot unique index intact.
    fixture.projection(concat!(
        "SELECT 7 AS id,1 AS channel_id,'same' AS device_name,'wanted' AS device_type,0 AS status,'{}' AS driver_config ",
        "UNION ALL SELECT 3,1,'same','wanted',0,'{}' ",
        "UNION ALL SELECT 13,1,'same','other',0,'{}' ",
        "UNION ALL SELECT 11,1,'same','wanted',0,'{}' ",
        "UNION ALL SELECT 20,1,'界','wanted',0,'{}' ",
        "UNION ALL SELECT 22,1,'界','other',0,'{}' ",
        "UNION ALL SELECT 21,1,'界','wanted',0,'{}' ",
        "UNION ALL SELECT 30,1,'A','wanted',0,'{}' ",
        "UNION ALL SELECT 31,1,'a','wanted',0,'{}' ",
        "UNION ALL SELECT 32,1,'é','wanted',0,'{}' ",
        "UNION ALL SELECT 33,1,'e\u{301}','wanted',0,'{}' ",
        "UNION ALL SELECT 34,1,'💡','wanted',0,'{}'"
    )).await?;
    let input = receiving(&owner)?;
    let received = accepted(
        receive(
            &fixture,
            DeviceRead::ByChannel(1, SortParams::default()),
            input,
            receiver::receive_records,
        )
        .await?,
    )?;
    assert_eq!(
        received.iter().map(|row| row.id).collect::<Vec<_>>(),
        [30, 31, 33, 3, 7, 11, 13, 32, 20, 21, 22, 34]
    );
    drop(received);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

/// Release the real blocking thread even when an assertion unwinds the test.
struct Release(Option<Sender<()>>);
impl Release {
    fn finish(mut self) -> TestResult {
        self.0
            .take()
            .ok_or("blocking gate was already released")?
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

#[actix_web::rt::test(system = "OwnedSystem")]
async fn actual_second_worker_retains_received_devices_after_waiter_loss_and_stop_joins_it(
) -> TestResult {
    let owner = web_owner()?;
    let budget = owner.allocation_budget().clone();
    let baseline = budget.used_bytes();
    let fixture = Fixture::new().await?;
    let payload = "v".repeat(32 * 1024);
    let config = serde_json::to_string(&json!({"payload":&payload}))?;
    fixture
        .seed(Seed {
            config: &config,
            ..Seed::new(7, "accepted-device")
        })
        .await?;
    let arrival = arrival(&owner)?;
    let context = arrival.fixed(())?;
    let received = accepted(
        receive(
            &fixture,
            DeviceRead::ByChannel(1, SortParams::default()),
            context,
            receiver::receive_records,
        )
        .await?,
    )?;
    assert!(Shared::ptr_eq(received.origin(), &arrival.business));
    let admitted = received.storage_credit().bytes();
    assert!(admitted >= payload.len());
    fixture.close().await?; // The worker owns actual DTOs, not live SQLite rows.
    let context = received.context();
    let completed = Arc::new(AtomicBool::new(false));
    let finished = Arc::clone(&completed);
    let original = budget.clone();
    let (entered, entering) = oneshot::channel();
    let (release, releasing) = mpsc::channel();
    let release = Release(Some(release));
    let waiter = tokio::spawn(async move {
        arrival
            .blocking(context, received, move |input| {
                assert!(input.storage_credit().is_admitted_by(&original));
                assert_eq!(input.storage_credit().bytes(), admitted);
                let _ = entered.send(());
                releasing.recv().map_err(|_| WebError::ServiceUnavailable)?;
                // The actual original input remains readable after its HTTP waiter disappeared.
                assert_eq!(
                    input[0]
                        .driver_config
                        .as_ref()
                        .and_then(|value| value["payload"].as_str())
                        .map(str::len),
                    Some(32 * 1024)
                );
                let InputParts { value, retention } = input.into_parts();
                assert_eq!(value[0].device_name, "accepted-device");
                assert_eq!(value[0].device_type, "fixture");
                assert_eq!(value[0].id, 7);
                assert!(retention.storage_credit().is_admitted_by(&original));
                assert_eq!(retention.storage_credit().bytes(), admitted);
                drop(value);
                drop(retention);
                finished.store(true, Ordering::Release);
                Ok(7_i32)
            })
            .await
    });
    time::timeout(Duration::from_secs(2), entering).await??;
    waiter.abort();
    assert!(waiter.await.is_err_and(|error| error.is_cancelled()));
    assert!(!completed.load(Ordering::Acquire));
    assert!(budget.used_bytes() >= baseline + admitted);
    let mut stopped = Box::pin(owner.stop());
    assert!(futures_util::poll!(stopped.as_mut()).is_pending());
    assert!(!owner.is_retired());
    assert!(!completed.load(Ordering::Acquire));
    drop(stopped); // Cancelling the stop waiter must not abandon the native join.
    release.finish()?;
    time::timeout(Duration::from_secs(2), owner.stop()).await??;
    assert!(owner.is_retired());
    assert!(completed.load(Ordering::Acquire));
    drop(owner);
    assert_eq!(budget.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}
