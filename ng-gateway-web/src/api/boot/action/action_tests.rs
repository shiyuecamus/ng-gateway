//! Real SQLite/typed ActionInfo receiving. No Action execution, control or import is qualified.
#[path = "baseline.rs"]
mod baseline;
#[path = "fixture.rs"]
mod fixture;
#[path = "native_json_tests.rs"]
mod native_json_tests;

use super::receiver;
use crate::ingress::{input_error, owner::Owner};
use actix_web::{body::MessageBody, http::StatusCode, test, Responder, ResponseError};
use bytes::Bytes;
use fixture::{receiving, web_owner, Fixture, OwnedSystem, Seed, TestResult};
use ng_gateway_error::{storage::StorageError, web::WebError, WebResult};
use ng_gateway_models::{
    domain::{
        action::{ActionInfo, ActionPageParams},
        common::{PageResult, SortOrder, SortParams},
    },
    entities::action::Parameter,
    enums::common::EntityType,
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::action::read::{ActionSnapshot, ReadError};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use sea_orm::{sqlx, DatabaseConnection, DbErr, RuntimeErr};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    io,
    mem::{discriminant, size_of},
};
type Reply<T> = RequestInput<WebResult<WebResponse<T>>>;

fn params(page: u32, size: u32, filters: &[(&str, Value)]) -> TestResult<ActionPageParams> {
    let mut value = json!({"page":page,"pageSize":size});
    let object = value.as_object_mut().ok_or("query fixture is not object")?;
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
async fn page(
    db: &DatabaseConnection,
    params: ActionPageParams,
    owner: &Shared<Owner>,
) -> WebResult<Reply<PageResult<ActionInfo>>> {
    let input = receiving(owner).map_err(input_error)?;
    let snapshot = ActionSnapshot::page(db.clone(), params, input.storage_credit())
        .await
        .map_err(receiver::failure)?;
    Ok(receiver::receive_page(snapshot, input))
}
async fn list(db: &DatabaseConnection, owner: &Shared<Owner>) -> WebResult<Reply<Vec<ActionInfo>>> {
    let input = receiving(owner).map_err(input_error)?;
    let snapshot = ActionSnapshot::list(db.clone(), input.storage_credit())
        .await
        .map_err(receiver::failure)?;
    Ok(receiver::receive_list(snapshot, input))
}
async fn by_device(
    db: &DatabaseConnection,
    id: i32,
    sort: SortParams,
    owner: &Shared<Owner>,
) -> WebResult<Reply<Vec<ActionInfo>>> {
    let input = receiving(owner).map_err(input_error)?;
    let snapshot = ActionSnapshot::by_device(db.clone(), id, sort, input.storage_credit())
        .await
        .map_err(receiver::failure)?;
    Ok(receiver::receive_list(snapshot, input))
}
async fn detail(
    db: &DatabaseConnection,
    id: i32,
    owner: &Shared<Owner>,
) -> WebResult<Reply<ActionInfo>> {
    let input = receiving(owner).map_err(input_error)?;
    let snapshot = ActionSnapshot::detail(db.clone(), id, input.storage_credit())
        .await
        .map_err(receiver::failure)?
        .ok_or_else(|| WebError::NotFound(EntityType::Action.to_string()))?;
    Ok(receiver::receive_detail(snapshot, input))
}
fn data<T>(reply: &Reply<T>) -> TestResult<&T> {
    match &**reply {
        Ok(response) => response
            .data
            .as_ref()
            .ok_or_else(|| io::Error::other("action data missing").into()),
        Err(error) => {
            Err(io::Error::other(format!("unexpected action receiver error: {error}")).into())
        }
    }
}
fn inner_error<T>(reply: &Reply<T>) -> TestResult<&WebError> {
    match &**reply {
        Err(error) => Ok(error),
        Ok(_) => Err(io::Error::other("invalid action accepted").into()),
    }
}
fn database_error<T>(reply: &Reply<T>) -> TestResult<&DbErr> {
    match inner_error(reply)? {
        WebError::StorageError(StorageError::DBError(error)) => Ok(error),
        error => Err(io::Error::other(format!("wrong action DB category: {error}")).into()),
    }
}
fn wire<T: Serialize>(reply: Reply<T>, status: StatusCode) -> TestResult<Bytes> {
    let response = reply.respond_to(&test::TestRequest::get().to_http_request());
    assert_eq!(response.status(), status);
    response
        .into_body()
        .try_into_bytes()
        .map_err(|_| io::Error::other("action response is not owned Bytes").into())
}
fn occupy(original: &ByteBudget) -> io::Result<Buffer<u8>> {
    let bytes = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(io::ErrorKind::InvalidInput)?;
    Buffer::try_new(original, bytes, |_| 0)
}
fn ids(rows: &[ActionInfo]) -> Vec<i32> {
    rows.iter().map(|row| row.id).collect()
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn complete_outer_and_parameter_fields_preserve_internal_values_and_native_vec_backing(
) -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    let inputs = r#"[{"name":"Parameter 界","key":"value","dataType":4,"required":true,"defaultValue":{"dup":1,"dup":2,"wide":9007199254740993},"maxValue":5.5,"minValue":-4.5,"transformDataType":10,"transformScale":2.0,"transformOffset":-1.0,"transformNegate":true,"driverConfig":{"functionCode":6,"address":1,"address":2,"quantity":1,"u64":18446744073709551615}}]"#;
    fixture
        .seed(Seed {
            device_id: 2,
            command: "command 界",
            inputs,
            ..Seed::new(1, "action 界")
        })
        .await?;
    let expected = serde_json::to_value(baseline::one(&fixture.db).await??)?;
    let reply = detail(&fixture.db, 1, &owner).await?;
    assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
    let body: Value = serde_json::from_slice(&wire(reply, StatusCode::OK)?)?;
    assert_eq!(body["data"], expected);
    assert_eq!(
        body["data"].as_object().ok_or("outer action object")?.len(),
        5
    );
    assert_eq!(
        body["data"]["inputs"][0]
            .as_object()
            .ok_or("parameter object")?
            .len(),
        12
    );
    assert_eq!(body["data"]["inputs"][0]["defaultValue"]["dup"], 2);
    assert_eq!(body["data"]["inputs"][0]["driverConfig"]["address"], 2);
    assert_eq!(
        body["data"]["inputs"][0]["driverConfig"]["u64"].as_u64(),
        Some(u64::MAX)
    );
    fixture
        .json(r#"[{"name":"p","key":"k","dataType":0,"required":false,"driverConfig":null}]"#)
        .await?;
    let reply = detail(&fixture.db, 1, &owner).await?;
    let parameter = &data(&reply)?.inputs.0[0];
    assert!(
        parameter.default_value.is_none()
            && parameter.min_value.is_none()
            && parameter.max_value.is_none()
            && parameter.transform_data_type.is_none()
            && parameter.transform_scale.is_none()
            && parameter.transform_offset.is_none()
    );
    assert!(!parameter.transform_negate);
    assert!(parameter.driver_config.is_null());
    assert_eq!(
        serde_json::to_value(data(&reply)?)?,
        serde_json::to_value(baseline::one(&fixture.db).await??)?
    );
    drop(reply);
    // Exercise actual native Vec growth boundaries, not a mirror of the admission formula.
    const COMPACT: &str = r#"["","",0,true,0,0,0,0,0,0,true,0]"#;
    for count in [0_usize, 1, 4, 5, 8, 9] {
        let input = format!(
            "[{}]",
            std::iter::repeat_n(COMPACT, count)
                .collect::<Vec<_>>()
                .join(",")
        );
        fixture.json(&input).await?;
        let expected = baseline::one(&fixture.db).await??;
        let reply = detail(&fixture.db, 1, &owner).await?;
        let values = &data(&reply)?.inputs.0;
        assert_eq!(values.len(), count);
        assert_eq!(values.capacity(), expected.inputs.0.capacity());
        assert_eq!(
            serde_json::to_value(data(&reply)?)?,
            serde_json::to_value(expected)?
        );
        assert!(
            reply.storage_credit().bytes()
                >= values
                    .capacity()
                    .checked_mul(size_of::<Parameter>())
                    .ok_or("parameter bytes overflow")?
        );
        drop(reply);
    }
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

struct ProjectionCase {
    overrides: Vec<(&'static str, &'static str)>,
}
#[actix_web::rt::test(system = "OwnedSystem")]
async fn native_column_types_and_deferred_null_precedence_match_original_derive() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    fixture.seed(Seed::new(1, "native-errors")).await?;
    for ProjectionCase { overrides } in [
        ProjectionCase {
            overrides: vec![("id", "NULL"), ("name", "42"), ("inputs", "'{bad'")],
        },
        ProjectionCase {
            overrides: vec![("name", "NULL"), ("command", "42"), ("inputs", "'{bad'")],
        },
        ProjectionCase {
            overrides: vec![("name", "NULL"), ("inputs", "'{bad'")],
        },
        ProjectionCase {
            overrides: vec![("name", "NULL"), ("inputs", "'[]'")],
        },
        ProjectionCase {
            overrides: vec![("name", "NULL"), ("inputs", "NULL")],
        },
        ProjectionCase {
            overrides: vec![("inputs", "NULL")],
        },
        ProjectionCase {
            overrides: vec![("inputs", "'null'")],
        },
        ProjectionCase {
            overrides: vec![("inputs", "42")],
        },
        ProjectionCase {
            overrides: vec![("inputs", "CAST('[]' AS BLOB)")],
        },
    ] {
        fixture.project(&overrides).await?;
        let expected = baseline::one(&fixture.db)
            .await?
            .err()
            .ok_or("original invalid projection accepted")?;
        let input = receiving(&owner)?;
        let snapshot = ActionSnapshot::list(fixture.db.clone(), input.storage_credit()).await?;
        let reply = receiver::receive_list(snapshot, input);
        let actual = database_error(&reply)?;
        assert_eq!(discriminant(actual), discriminant(&expected));
        assert_eq!(actual.to_string(), expected.to_string());
        drop(reply);
    }
    fixture.project(&[]).await?;
    drop(wire(detail(&fixture.db, 1, &owner).await?, StatusCode::OK)?);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

async fn seed_filters(fixture: &Fixture) -> TestResult {
    for row in [
        Seed {
            command: "write_main",
            ..Seed::new(30, "zulu")
        },
        Seed {
            command: "write%",
            ..Seed::new(10, "alpha_测")
        },
        Seed {
            device_id: 2,
            command: "other",
            ..Seed::new(20, "alphaX测")
        },
        Seed {
            command: "cmd_other",
            ..Seed::new(40, "zulu")
        },
        Seed {
            command: "prefix_cmd",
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
async fn page_list_and_by_device_preserve_distinct_default_sort_and_all_filters() -> TestResult {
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
            filters: vec![("command", json!("write%"))],
            expected_ids: vec![10],
        },
        FilterCase {
            filters: vec![("command", json!("write"))],
            expected_ids: vec![],
        },
        FilterCase {
            filters: vec![("deviceId", json!(1))],
            expected_ids: vec![50, 40, 30, 10],
        },
        FilterCase {
            filters: vec![("deviceId", json!(999))],
            expected_ids: vec![],
        },
        FilterCase {
            filters: vec![
                ("name", json!("zulu")),
                ("command", json!("write_main")),
                ("deviceId", json!(1)),
            ],
            expected_ids: vec![30],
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
        FilterCase {
            filters: vec![("sortBy", json!("unknown")), ("sortOrder", json!("asc"))],
            expected_ids: vec![50, 40, 30, 20, 10],
        },
        FilterCase {
            filters: vec![("sortOrder", json!("asc"))],
            expected_ids: vec![50, 40, 30, 20, 10],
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
    for (ordering, expected_ids) in [
        (SortParams::default(), vec![10, 50, 30, 40]),
        (sort(None, Some(SortOrder::Desc)), vec![10, 50, 30, 40]),
        (
            sort(Some("unknown"), Some(SortOrder::Desc)),
            vec![10, 50, 30, 40],
        ),
        (
            sort(Some("name"), Some(SortOrder::Desc)),
            vec![30, 40, 50, 10],
        ),
        (sort(Some("id"), Some(SortOrder::Asc)), vec![10, 30, 40, 50]),
        (
            sort(Some("id"), Some(SortOrder::Desc)),
            vec![50, 40, 30, 10],
        ),
    ] {
        let expected = baseline::by_device(&fixture.db, 1, &ordering).await?;
        let reply = by_device(&fixture.db, 1, ordering, &owner).await?;
        assert_eq!(ids(data(&reply)?), expected_ids);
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
async fn paging_bounds_and_unknown_device_are_distinct_from_missing_action() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    for (id, name) in [(3, "c"), (1, "a"), (2, "b")] {
        fixture.seed(Seed::new(id, name)).await?;
    }
    for (number, expected_ids) in [(1, vec![3, 2]), (2, vec![1]), (3, vec![])] {
        let reply = page(&fixture.db, params(number, 2, &[])?, &owner).await?;
        let result = data(&reply)?;
        assert_eq!(ids(&result.records), expected_ids);
        assert_eq!(
            (result.total, result.pages, result.page, result.page_size),
            (3, 2, number, 2)
        );
        drop(reply);
    }
    let input = receiving(&owner)?;
    assert!(
        ActionSnapshot::detail(fixture.db.clone(), 999, input.storage_credit())
            .await?
            .is_none()
    );
    drop(input);
    let missing = detail(&fixture.db, 999, &owner)
        .await
        .err()
        .ok_or("missing action accepted")?;
    assert!(matches!(&missing,WebError::NotFound(name) if name=="ACTION"));
    assert_eq!(missing.status_code(), StatusCode::NOT_FOUND);
    let reply = by_device(&fixture.db, 999, SortParams::default(), &owner).await?;
    assert!(data(&reply)?.is_empty());
    drop(reply);
    for (number, size) in [(0, 1), (1, 0), (u32::MAX, u32::MAX)] {
        let input = receiving(&owner)?;
        let error = ActionSnapshot::page(
            fixture.db.clone(),
            params(number, size, &[])?,
            input.storage_credit(),
        )
        .await
        .err()
        .ok_or("invalid page accepted")?;
        let reply: Reply<PageResult<ActionInfo>> = input.map(|()| Err(receiver::failure(error)));
        let body: Value = serde_json::from_slice(&wire(reply, StatusCode::BAD_REQUEST)?)?;
        assert_eq!(body["error"], "Bad Request");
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
    ByDevice,
}
async fn snapshot(
    shape: Shape,
    fixture: &Fixture,
    input: &RequestInput<()>,
) -> TestResult<ActionSnapshot> {
    Ok(match shape {
        Shape::Page => {
            ActionSnapshot::page(
                fixture.db.clone(),
                params(1, 1, &[])?,
                input.storage_credit(),
            )
            .await?
        }
        Shape::List => ActionSnapshot::list(fixture.db.clone(), input.storage_credit()).await?,
        Shape::Detail => ActionSnapshot::detail(fixture.db.clone(), 1, input.storage_credit())
            .await?
            .ok_or("quota action missing")?,
        Shape::ByDevice => {
            ActionSnapshot::by_device(
                fixture.db.clone(),
                1,
                SortParams::default(),
                input.storage_credit(),
            )
            .await?
        }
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
async fn four_shapes_refuse_row_receiving_output_and_recover_with_the_last_body_alias() -> TestResult
{
    for shape in [Shape::Page, Shape::List, Shape::Detail, Shape::ByDevice] {
        let owner = web_owner()?;
        let original = owner.allocation_budget().clone();
        let baseline_bytes = original.used_bytes();
        let fixture = Fixture::new().await?;
        let payload = "界".repeat(4096);
        let inputs = serde_json::to_string(
            &json!([{"name":"p","key":"k","dataType":4,"required":true,"driverConfig":{"payload":&payload}}]),
        )?;
        fixture
            .seed(Seed {
                inputs: &inputs,
                ..Seed::new(1, "quota")
            })
            .await?;
        let input = receiving(&owner)?;
        let same_origin = input.context();
        let row_baseline = fixture.rows.used_bytes();
        let pressure = occupy(&fixture.rows)?;
        let refused = ActionSnapshot::detail(fixture.db.clone(), 1, input.storage_credit())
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
        let pressure = occupy(&original)?;
        match shape {
            Shape::Page => assert_capacity(receiver::receive_page(selected, input))?,
            Shape::Detail => assert_capacity(receiver::receive_detail(selected, input))?,
            Shape::List | Shape::ByDevice => {
                assert_capacity(receiver::receive_list(selected, input))?
            }
        }
        drop(pressure);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        let input = same_origin.context();
        let selected = snapshot(shape, &fixture, &input).await?;
        match shape {
            Shape::Page => output_refusal(receiver::receive_page(selected, input), &original)?,
            Shape::Detail => output_refusal(receiver::receive_detail(selected, input), &original)?,
            Shape::List | Shape::ByDevice => {
                output_refusal(receiver::receive_list(selected, input), &original)?
            }
        }
        let input = same_origin.context();
        assert!(Shared::ptr_eq(input.origin(), same_origin.origin()));
        assert!(Shared::ptr_eq(
            input.storage_credit(),
            same_origin.storage_credit()
        ));
        let selected = snapshot(shape, &fixture, &input).await?;
        let bytes = match shape {
            Shape::Page => wire(receiver::receive_page(selected, input), StatusCode::OK)?,
            Shape::Detail => wire(receiver::receive_detail(selected, input), StatusCode::OK)?,
            Shape::List | Shape::ByDevice => {
                wire(receiver::receive_list(selected, input), StatusCode::OK)?
            }
        };
        drop(same_origin);
        let body: Value = serde_json::from_slice(&bytes)?;
        let action = match shape {
            Shape::Page => &body["data"]["records"][0],
            Shape::Detail => &body["data"],
            Shape::List | Shape::ByDevice => &body["data"][0],
        };
        assert_eq!(
            action["inputs"][0]["driverConfig"]["payload"].as_str(),
            Some(payload.as_str())
        );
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
