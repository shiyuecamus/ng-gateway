//! PointInfo's three actual SQLite/read/response shapes, with original macro and ORM oracles.
//! Raw PointModel, controls, writes, import/export and global route/RBAC are not qualified here.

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
        common::PageResult,
        point::{PointInfo, PointPageParams},
    },
    enums::common::EntityType,
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::point::read::{PointSnapshot, ReadError};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use sea_orm::{sqlx, DatabaseConnection, DbErr, RuntimeErr};
use serde::Serialize;
use serde_json::{json, Value};
use std::{io, mem::discriminant};

type Reply<T> = RequestInput<WebResult<WebResponse<T>>>;

fn params(page: u32, size: u32, filters: &[(&str, Value)]) -> TestResult<PointPageParams> {
    let mut value = json!({"page":page,"pageSize":size});
    let object = value
        .as_object_mut()
        .ok_or("query fixture is not an object")?;
    for (key, value) in filters {
        object.insert((*key).to_owned(), value.clone());
    }
    Ok(serde_json::from_value(value)?)
}
async fn page(
    db: &DatabaseConnection,
    params: PointPageParams,
    owner: &Shared<Owner>,
) -> WebResult<Reply<PageResult<PointInfo>>> {
    let input = receiving(owner).map_err(input_error)?;
    let snapshot = PointSnapshot::page(db.clone(), params, input.storage_credit())
        .await
        .map_err(receiver::failure)?;
    Ok(receiver::receive_page(snapshot, input))
}
async fn list(db: &DatabaseConnection, owner: &Shared<Owner>) -> WebResult<Reply<Vec<PointInfo>>> {
    let input = receiving(owner).map_err(input_error)?;
    let snapshot = PointSnapshot::list(db.clone(), input.storage_credit())
        .await
        .map_err(receiver::failure)?;
    Ok(receiver::receive_list(snapshot, input))
}
async fn detail(
    db: &DatabaseConnection,
    id: i32,
    owner: &Shared<Owner>,
) -> WebResult<Reply<PointInfo>> {
    let input = receiving(owner).map_err(input_error)?;
    let snapshot = PointSnapshot::detail(db.clone(), id, input.storage_credit())
        .await
        .map_err(receiver::failure)?
        .ok_or_else(|| WebError::NotFound(EntityType::Point.to_string()))?;
    Ok(receiver::receive_detail(snapshot, input))
}
fn data<T>(reply: &Reply<T>) -> TestResult<&T> {
    match &**reply {
        Ok(response) => response
            .data
            .as_ref()
            .ok_or_else(|| io::Error::other("point response omitted data").into()),
        Err(error) => Err(io::Error::other(format!("unexpected receiving error: {error}")).into()),
    }
}
fn inner_error<T>(reply: &Reply<T>) -> TestResult<&WebError> {
    match &**reply {
        Err(error) => Ok(error),
        Ok(_) => Err(io::Error::other("invalid point projection was accepted").into()),
    }
}
fn database_error<T>(reply: &Reply<T>) -> TestResult<&DbErr> {
    match inner_error(reply)? {
        WebError::StorageError(StorageError::DBError(error)) => Ok(error),
        other => Err(io::Error::other(format!("wrong database error category: {other}")).into()),
    }
}
fn outer_error<T>(result: WebResult<T>) -> TestResult<WebError> {
    match result {
        Err(error) => Ok(error),
        Ok(_) => Err(io::Error::other("invalid request succeeded").into()),
    }
}
fn wire<T: Serialize>(reply: Reply<T>, expected: StatusCode) -> TestResult<Bytes> {
    let response = reply.respond_to(&test::TestRequest::get().to_http_request());
    assert_eq!(response.status(), expected);
    response
        .into_body()
        .try_into_bytes()
        .map_err(|_| io::Error::other("point body is not owned Bytes").into())
}
fn occupy(original: &ByteBudget) -> io::Result<Buffer<u8>> {
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(io::ErrorKind::InvalidInput)?;
    Buffer::try_new(original, available, |_| 0)
}
fn ids(values: &[PointInfo]) -> Vec<i32> {
    values.iter().map(|value| value.id).collect()
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn all_fifteen_fields_native_json_numbers_and_nullable_scalars_match_original() -> TestResult
{
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    let config = r#"{"duplicate":1,"duplicate":2,"u64":18446744073709551615,"wide":9007199254740993,"signed":-9223372036854775808,"float":1e2,"nested":{"name":"界"}}"#;
    fixture
        .seed(Seed {
            id: 1,
            device_id: 2,
            name: "point \"界\"",
            key: "key\\quoted",
            kind: 0,
            data_type: 10,
            access: 2,
            unit: Some("℃"),
            min: Some(-15.25),
            max: Some(1234.5),
            transform_type: Some(10),
            scale: Some(1.5),
            offset: Some(-3.0),
            negate: true,
            config,
        })
        .await?;
    let expected = serde_json::to_value(baseline::detail(&fixture.db, 1).await??)?;
    let reply = detail(&fixture.db, 1, &owner).await?;
    assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
    let body: Value = serde_json::from_slice(&wire(reply, StatusCode::OK)?)?;
    assert_eq!(body["data"], expected);
    assert_eq!(
        body["data"].as_object().ok_or("point wire object")?.len(),
        15
    );
    assert_eq!(body["data"]["driverConfig"]["duplicate"], 2);
    assert_eq!(body["data"]["driverConfig"]["u64"].as_u64(), Some(u64::MAX));
    assert_eq!(
        body["data"]["driverConfig"]["wide"].as_u64(),
        Some(9_007_199_254_740_993)
    );
    let all = list(&fixture.db, &owner).await?;
    assert_eq!(
        serde_json::to_value(data(&all)?)?,
        serde_json::to_value(baseline::list(&fixture.db).await?)?
    );
    drop(all);

    fixture
        .project(&[
            ("unit", "NULL"),
            ("min_value", "NULL"),
            ("max_value", "NULL"),
            ("transform_data_type", "NULL"),
            ("transform_scale", "NULL"),
            ("transform_offset", "NULL"),
            ("transform_negate", "-1"),
            ("driver_config", "'null'"),
        ])
        .await?;
    let reply = detail(&fixture.db, 1, &owner).await?;
    let value = data(&reply)?;
    assert!(
        value.unit.is_none()
            && value.min_value.is_none()
            && value.max_value.is_none()
            && value.transform_data_type.is_none()
            && value.transform_scale.is_none()
            && value.transform_offset.is_none()
    );
    assert!(value.transform_negate && value.driver_config.is_null());
    assert_eq!(
        serde_json::to_value(value)?,
        serde_json::to_value(baseline::detail(&fixture.db, 1).await??)?
    );
    drop(reply);
    fixture
        .project(&[
            ("min_value", "CAST(7 AS REAL)"),
            ("transform_scale", "CAST(-0.25 AS REAL)"),
        ])
        .await?;
    let reply = detail(&fixture.db, 1, &owner).await?;
    assert_eq!(data(&reply)?.min_value, Some(7.0));
    assert_eq!(data(&reply)?.transform_scale, Some(-0.25));
    assert_eq!(
        serde_json::to_value(data(&reply)?)?,
        serde_json::to_value(baseline::detail(&fixture.db, 1).await??)?
    );
    drop(reply);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

struct ErrorCase {
    overrides: Vec<(&'static str, &'static str)>,
}
#[actix_web::rt::test(system = "OwnedSystem")]
async fn original_db_error_order_and_deferred_required_null_follow_json_last() -> TestResult {
    let owner = web_owner()?;
    let budget = owner.allocation_budget().clone();
    let baseline_bytes = budget.used_bytes();
    let fixture = Fixture::new().await?;
    fixture.seed(Seed::new(1, "point")).await?;
    for ErrorCase { overrides } in [
        ErrorCase {
            overrides: vec![("name", "42"), ("type", "23"), ("driver_config", "'{bad'")],
        },
        ErrorCase {
            overrides: vec![
                ("name", "NULL"),
                ("type", "23"),
                ("driver_config", "'{bad'"),
            ],
        },
        ErrorCase {
            overrides: vec![
                ("name", "NULL"),
                ("data_type", "23"),
                ("driver_config", "'{bad'"),
            ],
        },
        ErrorCase {
            overrides: vec![
                ("name", "NULL"),
                ("access_mode", "23"),
                ("driver_config", "'{bad'"),
            ],
        },
        ErrorCase {
            overrides: vec![
                ("name", "NULL"),
                ("min_value", "7"),
                ("driver_config", "'{bad'"),
            ],
        },
        ErrorCase {
            overrides: vec![
                ("name", "NULL"),
                ("min_value", "'not-real'"),
                ("driver_config", "'{bad'"),
            ],
        },
        ErrorCase {
            overrides: vec![
                ("name", "NULL"),
                ("transform_data_type", "23"),
                ("driver_config", "'{bad'"),
            ],
        },
        ErrorCase {
            overrides: vec![
                ("name", "NULL"),
                ("transform_negate", "'not-bool'"),
                ("driver_config", "'{bad'"),
            ],
        },
        ErrorCase {
            overrides: vec![("name", "NULL"), ("driver_config", "'{bad'")],
        },
        ErrorCase {
            overrides: vec![("name", "NULL"), ("key", "NULL"), ("driver_config", "'{}'")],
        },
        ErrorCase {
            overrides: vec![("name", "NULL"), ("driver_config", "NULL")],
        },
        ErrorCase {
            overrides: vec![("driver_config", "NULL")],
        },
        ErrorCase {
            overrides: vec![("driver_config", "CAST('{}' AS BLOB)")],
        },
    ] {
        fixture.project(&overrides).await?;
        let expected = baseline::detail(&fixture.db, 1)
            .await?
            .err()
            .ok_or("original derive accepted invalid projection")?;
        let reply = detail(&fixture.db, 1, &owner).await?;
        let actual = database_error(&reply)?;
        assert_eq!(discriminant(actual), discriminant(&expected));
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(
            inner_error(&reply)?.status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        drop(reply);
    }
    // Recovery remains the same production detail path after the temporary view changes.
    fixture.project(&[]).await?;
    drop(wire(detail(&fixture.db, 1, &owner).await?, StatusCode::OK)?);
    fixture.close().await?;
    assert_eq!(budget.used_bytes(), baseline_bytes);
    owner.stop().await?;
    Ok(())
}

async fn seed_filters(fixture: &Fixture) -> TestResult {
    for row in [
        Seed {
            key: "z",
            ..Seed::new(30, "zulu")
        },
        Seed {
            key: "k%",
            kind: 0,
            data_type: 10,
            access: 1,
            ..Seed::new(10, "alpha_测")
        },
        Seed {
            device_id: 2,
            key: "kX",
            kind: 0,
            data_type: 5,
            access: 2,
            ..Seed::new(20, "alphaX测")
        },
        Seed {
            device_id: 2,
            key: "k%",
            data_type: 11,
            ..Seed::new(40, "zulu")
        },
        Seed {
            key: "k_y",
            access: 2,
            ..Seed::new(50, "beta")
        },
    ] {
        fixture.seed(row).await?;
    }
    Ok(())
}
struct FilterCase {
    filters: Vec<(&'static str, Value)>,
    expected_ids: Vec<i32>,
}
#[actix_web::rt::test(system = "OwnedSystem")]
async fn all_filters_like_wildcards_exact_keys_and_ignored_time_match_original_orm() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    seed_filters(&fixture).await?;
    for FilterCase {
        filters,
        expected_ids,
    } in [
        FilterCase {
            filters: vec![],
            expected_ids: vec![50, 40, 30, 20, 10],
        },
        FilterCase {
            filters: vec![("name", json!("alpha_测"))],
            expected_ids: vec![20, 10],
        },
        FilterCase {
            filters: vec![("name", json!("%"))],
            expected_ids: vec![50, 40, 30, 20, 10],
        },
        FilterCase {
            filters: vec![("name", json!("_"))],
            expected_ids: vec![50, 40, 30, 20, 10],
        },
        FilterCase {
            filters: vec![("key", json!("k%"))],
            expected_ids: vec![40, 10],
        },
        FilterCase {
            filters: vec![("key", json!("k"))],
            expected_ids: vec![],
        },
        FilterCase {
            filters: vec![("key", json!("k_y"))],
            expected_ids: vec![50],
        },
        FilterCase {
            filters: vec![("deviceId", json!(2))],
            expected_ids: vec![40, 20],
        },
        FilterCase {
            filters: vec![("type", json!(0))],
            expected_ids: vec![20, 10],
        },
        FilterCase {
            filters: vec![("dataType", json!(5))],
            expected_ids: vec![50, 30, 20],
        },
        FilterCase {
            filters: vec![("accessMode", json!(2))],
            expected_ids: vec![50, 20],
        },
        FilterCase {
            filters: vec![
                ("deviceId", json!(2)),
                ("type", json!(0)),
                ("dataType", json!(5)),
                ("accessMode", json!(2)),
            ],
            expected_ids: vec![20],
        },
        FilterCase {
            filters: vec![("type", json!(23))],
            expected_ids: vec![],
        },
        FilterCase {
            filters: vec![("accessMode", json!(23))],
            expected_ids: vec![],
        },
        FilterCase {
            filters: vec![("deviceId", json!(-1))],
            expected_ids: vec![],
        },
        FilterCase {
            filters: vec![
                ("startTime", json!("2099-01-01T00:00:00Z")),
                ("endTime", json!("2099-01-02T00:00:00Z")),
            ],
            expected_ids: vec![50, 40, 30, 20, 10],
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
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn sort_whitelist_default_unknown_and_equal_names_preserve_id_tie_order() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    seed_filters(&fixture).await?;
    for FilterCase {
        filters,
        expected_ids,
    } in [
        FilterCase {
            filters: vec![],
            expected_ids: vec![50, 40, 30, 20, 10],
        },
        FilterCase {
            filters: vec![("sortOrder", json!("asc"))],
            expected_ids: vec![50, 40, 30, 20, 10],
        },
        FilterCase {
            filters: vec![("sortBy", json!("unknown")), ("sortOrder", json!("asc"))],
            expected_ids: vec![50, 40, 30, 20, 10],
        },
        FilterCase {
            filters: vec![("sortBy", json!("NAME"))],
            expected_ids: vec![50, 40, 30, 20, 10],
        },
        FilterCase {
            filters: vec![("sortBy", json!("key"))],
            expected_ids: vec![50, 40, 30, 20, 10],
        },
        FilterCase {
            filters: vec![("sortBy", json!("name"))],
            expected_ids: vec![20, 10, 50, 30, 40],
        },
        FilterCase {
            filters: vec![("sortBy", json!("name")), ("sortOrder", json!("desc"))],
            expected_ids: vec![30, 40, 50, 10, 20],
        },
        FilterCase {
            filters: vec![("sortBy", json!("id"))],
            expected_ids: vec![10, 20, 30, 40, 50],
        },
        FilterCase {
            filters: vec![("sortBy", json!("id")), ("sortOrder", json!("desc"))],
            expected_ids: vec![50, 40, 30, 20, 10],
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
    assert_eq!(ids(data(&reply)?), vec![10, 20, 30, 40, 50]);
    assert_eq!(
        serde_json::to_value(data(&reply)?)?,
        serde_json::to_value(baseline::list(&fixture.db).await?)?
    );
    drop(reply);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn page_windows_missing_detail_and_invalid_bounds_do_not_allocate_the_requested_size(
) -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    for (id, name) in [(3, "c"), (1, "a"), (2, "b")] {
        fixture.seed(Seed::new(id, name)).await?;
    }
    for (number, expected_ids) in [(1, vec![3, 2]), (2, vec![1]), (3, vec![])] {
        let reply = page(&fixture.db, params(number, 2, &[])?, &owner).await?;
        let value = data(&reply)?;
        assert_eq!(ids(&value.records), expected_ids);
        assert_eq!(
            (value.total, value.pages, value.page, value.page_size),
            (3, 2, number, 2)
        );
        drop(reply);
    }
    let input = receiving(&owner)?;
    assert!(
        PointSnapshot::detail(fixture.db.clone(), 999, input.storage_credit())
            .await?
            .is_none()
    );
    drop(input);
    let missing = outer_error(detail(&fixture.db, 999, &owner).await)?;
    assert!(matches!(&missing,WebError::NotFound(name) if name=="POINT"));
    assert_eq!(missing.status_code(), StatusCode::NOT_FOUND);
    for (number, size) in [(0, 1), (1, 0), (u32::MAX, u32::MAX)] {
        let error = outer_error(page(&fixture.db, params(number, size, &[])?, &owner).await)?;
        assert!(matches!(error, WebError::BadRequest(_)));
        assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
    }
    for query in [
        params(u32::MAX, 1, &[])?,
        params(1, u32::MAX, &[("deviceId", json!(999))])?,
    ] {
        let reply = page(&fixture.db, query, &owner).await?;
        assert!(data(&reply)?.records.is_empty());
        drop(reply);
    }
    let reply = page(&fixture.db, params(1, u32::MAX, &[])?, &owner).await?;
    assert_eq!(ids(&data(&reply)?.records), vec![3, 2, 1]);
    assert_eq!((data(&reply)?.total, data(&reply)?.pages), (3, 1));
    drop(reply);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Shape {
    Page,
    List,
    Detail,
}
async fn snapshot(
    shape: Shape,
    fixture: &Fixture,
    input: &RequestInput<()>,
) -> TestResult<PointSnapshot> {
    Ok(match shape {
        Shape::Page => {
            PointSnapshot::page(
                fixture.db.clone(),
                params(1, 1, &[])?,
                input.storage_credit(),
            )
            .await?
        }
        Shape::List => PointSnapshot::list(fixture.db.clone(), input.storage_credit()).await?,
        Shape::Detail => PointSnapshot::detail(fixture.db.clone(), 1, input.storage_credit())
            .await?
            .ok_or("quota point missing")?,
    })
}
fn assert_capacity<T>(reply: Reply<T>) -> TestResult {
    assert!(matches!(inner_error(&reply)?, WebError::TooManyRequests));
    drop(reply);
    Ok(())
}
fn output_refusal<T: Serialize>(reply: Reply<T>, original: &ByteBudget) -> TestResult {
    let pressure = occupy(original)?;
    drop(wire(reply, StatusCode::TOO_MANY_REQUESTS)?);
    drop(pressure);
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn three_shapes_refuse_and_recover_row_receive_output_and_keep_last_body_alias() -> TestResult
{
    for shape in [Shape::Page, Shape::List, Shape::Detail] {
        let owner = web_owner()?;
        let original = owner.allocation_budget().clone();
        let baseline = original.used_bytes();
        let fixture = Fixture::new().await?;
        let payload = "界".repeat(4096);
        let config = serde_json::to_string(&json!({"payload":&payload}))?;
        fixture
            .seed(Seed {
                config: &config,
                ..Seed::new(1, "quota")
            })
            .await?;
        let input = receiving(&owner)?;
        let same_origin = input.context();
        let row_baseline = fixture.rows.used_bytes();
        let pressure = occupy(&fixture.rows)?;
        let refused = PointSnapshot::detail(fixture.db.clone(), 1, input.storage_credit())
            .await
            .err()
            .ok_or("native SQLite row quota was bypassed")?;
        assert!(
            matches!(&refused,ReadError::Storage(StorageError::DBError(DbErr::Query(RuntimeErr::SqlxError(error)))) if matches!(error.as_ref(),sqlx::Error::Decode(source) if matches!(source.downcast_ref::<sqlx::sqlite::SqliteResultLimitError>(),Some(sqlx::sqlite::SqliteResultLimitError::RetainedData{..}))))
        );
        drop(refused);
        drop(pressure);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        let selected = snapshot(shape, &fixture, &input).await?;
        let pressure = occupy(&original)?;
        match shape {
            Shape::Page => assert_capacity(receiver::receive_page(selected, input))?,
            Shape::List => assert_capacity(receiver::receive_list(selected, input))?,
            Shape::Detail => assert_capacity(receiver::receive_detail(selected, input))?,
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
            Shape::Detail => output_refusal(receiver::receive_detail(selected, input), &original)?,
        }
        let input = same_origin.context();
        let selected = snapshot(shape, &fixture, &input).await?;
        let bytes = match shape {
            Shape::Page => wire(receiver::receive_page(selected, input), StatusCode::OK)?,
            Shape::List => wire(receiver::receive_list(selected, input), StatusCode::OK)?,
            Shape::Detail => wire(receiver::receive_detail(selected, input), StatusCode::OK)?,
        };
        drop(same_origin);
        let body: Value = serde_json::from_slice(&bytes)?;
        let row = match shape {
            Shape::Page => &body["data"]["records"][0],
            Shape::List => &body["data"][0],
            Shape::Detail => &body["data"],
        };
        assert_eq!(
            row["driverConfig"]["payload"].as_str(),
            Some(payload.as_str())
        );
        drop(body);
        fixture.close().await?;
        let held = original.used_bytes();
        assert!(held > baseline);
        let alias = bytes.clone();
        let slice = bytes.slice(7..31);
        let expected = bytes[7..31].to_vec();
        drop(bytes);
        assert_eq!(original.used_bytes(), held);
        drop(alias);
        assert_eq!(original.used_bytes(), held);
        assert_eq!(slice.as_ref(), expected.as_slice());
        drop(slice);
        assert_eq!(original.used_bytes(), baseline);
        owner.stop().await?;
    }
    Ok(())
}
