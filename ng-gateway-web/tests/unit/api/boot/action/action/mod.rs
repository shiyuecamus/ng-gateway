//! Real SQLite/typed ActionInfo receiving. No Action execution, control or import is qualified.
use test::TestRequest;
use tokio::time;
#[path = "../baseline.rs"]
mod baseline;
#[path = "../owned_system.rs"]
mod fixture;
#[path = "../native_json.rs"]
mod native_json_tests;

use super::receiver;
use crate::{
    api::boot::action::receiving_tests::baseline::Parameters,
    ingress::{input_error, owner::Owner},
    response::{error::WebError, handler::RetainResponse, WebResponse, WebResult},
};
use actix_web::{body::MessageBody, http::StatusCode, test, Responder, ResponseError};
use bytes::Bytes;
use fixture::{receiving, web_owner, Fixture, OwnedSystem, Seed, TestResult};
use ng_gateway_contracts::management::action::{
    ActionDetailView, ActionListView, ActionPageRequest, ActionPageView,
};
use ng_gateway_domain::{
    domain::{
        action::Parameter,
        common::{SortOrder, SortParams},
    },
    ports::action::{ActionRead, ActionReadError, ActionRows},
    web::input::RequestInput,
};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use ng_gateway_test_support::sqlite::{database_cause, sqlite_row_limit};
use sea_orm::{sqlx, ConnAcquireErr, DbErr};
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::sqlite::SqliteResultLimitError;
use std::{
    any,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    iter,
    mem::{discriminant, size_of},
    time::Duration,
};

type Reply<T> = RequestInput<WebResult<WebResponse<T>>>;

#[actix_web::rt::test(system = "OwnedSystem")]
async fn clear_preserves_device_scope() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.seed(Seed::new(9, "open")).await?;
    fixture.seed(Seed::new(4, "stop")).await?;
    fixture
        .seed(Seed {
            device_id: 2,
            ..Seed::new(17, "open")
        })
        .await?;
    let reader = fixture.reader();
    assert!(reader.command_exists(1, "open", None).await?);
    assert!(!reader.command_exists(1, "open", Some(9)).await?);
    assert!(reader.command_exists(2, "open", Some(9)).await?);
    assert!(!reader.command_exists(3, "open", None).await?);

    // Clearing reads only the ordered IDs, even when projected parameter JSON cannot decode.
    fixture.json("null").await?;
    let owner = web_owner()?;
    let request = receiving(&owner)?.map(|()| 1);
    let original = request.storage_credit().clone();
    let before = original.bytes();
    let ids = reader.ids_by_device(request).await?;
    assert_eq!(ids.as_slice(), [4, 9]);
    assert_eq!(original.bytes() - before, 2 * size_of::<i32>());
    drop(ids);
    drop(original);
    let empty = reader.ids_by_device(receiving(&owner)?.map(|()| 3)).await?;
    assert!(empty.is_empty());
    drop(empty);
    fixture.close().await
}

fn params(page: u32, size: u32, filters: &[(&str, Value)]) -> TestResult<ActionPageRequest> {
    let mut value = json!({"page": page.to_string(), "page_size": size.to_string()});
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
    fixture: &Fixture,
    params: ActionPageRequest,
    owner: &Shared<Owner>,
) -> WebResult<Reply<ActionPageView>> {
    let input = receiving(owner).map_err(input_error)?;
    let params = super::page_query(params, input.storage_credit())?;
    Ok(fixture
        .reads
        .receive(
            input.map(|()| ActionRead::Page(params)),
            receiver::receive_page,
        )
        .await)
}
async fn list(fixture: &Fixture, owner: &Shared<Owner>) -> WebResult<Reply<ActionListView>> {
    let input = receiving(owner).map_err(input_error)?;
    Ok(fixture
        .reads
        .receive(input.map(|()| ActionRead::List), receiver::receive_list)
        .await)
}
async fn by_device(
    fixture: &Fixture,
    device_id: i32,
    sort: SortParams,
    owner: &Shared<Owner>,
) -> WebResult<Reply<ActionListView>> {
    let input = receiving(owner).map_err(input_error)?;
    Ok(fixture
        .reads
        .receive(
            input.map(|()| ActionRead::ByDevice { device_id, sort }),
            receiver::receive_list,
        )
        .await)
}
async fn detail(
    fixture: &Fixture,
    id: i32,
    owner: &Shared<Owner>,
) -> WebResult<Reply<ActionDetailView>> {
    let input = receiving(owner).map_err(input_error)?;
    Ok(fixture
        .reads
        .receive(
            input.map(|()| ActionRead::Detail(id)),
            receiver::receive_detail,
        )
        .await)
}

async fn with_rows<T>(
    fixture: &Fixture,
    selection: ActionRead,
    input: RequestInput<()>,
    consume: impl FnOnce(&dyn ActionRows, RequestInput<()>) -> TestResult<T>,
) -> TestResult<T> {
    let retention = input.into_parts().retention;
    let mut consume = Some(consume);
    let mut result = None;
    fixture
        .reader()
        .read(selection, &retention, &mut |rows| {
            result = Some((|| {
                let rows = rows.ok_or("fixture Action snapshot missing")?;
                let consume = consume
                    .take()
                    .ok_or("Action rows delivered more than once")?;
                consume(rows, retention.clone().wrap(()))
            })());
        })
        .await?;
    result.ok_or_else(|| IoError::other("Action rows not delivered"))?
}
fn data<T>(reply: &Reply<T>) -> TestResult<&T> {
    match &**reply {
        Ok(response) => response
            .data
            .as_ref()
            .ok_or_else(|| IoError::other("action data missing").into()),
        Err(error) => {
            Err(IoError::other(format!("unexpected action receiver error: {error}")).into())
        }
    }
}
fn inner_error<T>(reply: &Reply<T>) -> TestResult<&WebError> {
    match &**reply {
        Err(error) => Ok(error),
        Ok(_) => Err(IoError::other("invalid action accepted").into()),
    }
}
fn database_error<T>(reply: &Reply<T>) -> TestResult<&DbErr> {
    match inner_error(reply)? {
        WebError::StorageError(error) => database_cause(error)
            .ok_or_else(|| IoError::other(format!("wrong native database cause: {error}")).into()),
        error => Err(IoError::other(format!("wrong action DB category: {error}")).into()),
    }
}
fn wire<T: Serialize>(reply: Reply<T>, status: StatusCode) -> TestResult<Bytes> {
    let response = reply
        .retain_response()
        .respond_to(&TestRequest::get().to_http_request());
    assert_eq!(response.status(), status);
    response
        .into_body()
        .try_into_bytes()
        .map_err(|_| IoError::other("action response is not owned Bytes").into())
}
fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    let bytes = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(StdErrorKind::InvalidInput)?;
    Buffer::try_new(original, bytes, |_| 0)
}
fn ids(rows: &[ActionDetailView]) -> Vec<i32> {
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
    let reply = detail(&fixture, 1, &owner).await?;
    assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
    let body: Value = serde_json::from_slice(&wire(reply, StatusCode::OK)?)?;
    assert_eq!(body["data"], expected);
    let outer = body["data"].as_object().ok_or("outer action object")?;
    let mut keys = outer.keys().map(String::as_str).collect::<Vec<_>>();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["command", "device_id", "id", "inputs", "name", "target"]
    );
    assert_eq!(body["data"]["target"], json!({"kind":"parameters"}));
    assert_eq!(
        body["data"]["inputs"][0]
            .as_object()
            .ok_or("parameter object")?
            .len(),
        12
    );
    assert_eq!(body["data"]["inputs"][0]["default_value"]["dup"], 2);
    assert_eq!(body["data"]["inputs"][0]["driver_config"]["address"], 2);
    assert_eq!(
        body["data"]["inputs"][0]["driver_config"]["u64"].as_u64(),
        Some(u64::MAX)
    );
    let response = page(&fixture, params(1, 1, &[])?, &owner).await?;
    let response: Value = serde_json::from_slice(&wire(response, StatusCode::OK)?)?;
    let record = &response["data"]["records"][0];
    assert_eq!(record["inputs"][0]["data_type"], 4);
    assert_eq!(
        record["inputs"][0]["default_value"]["wide"].as_u64(),
        Some(9_007_199_254_740_993)
    );
    assert_eq!(
        record["inputs"][0]["driver_config"]["u64"].as_u64(),
        Some(u64::MAX)
    );
    assert_eq!(response["data"]["total"], "1");
    fixture
        .json(r#"[{"name":"p","key":"k","dataType":0,"required":false,"driverConfig":null}]"#)
        .await?;
    let reply = detail(&fixture, 1, &owner).await?;
    let parameter = &data(&reply)?.inputs[0];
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
            iter::repeat_n(COMPACT, count).collect::<Vec<_>>().join(",")
        );
        fixture.json(&input).await?;
        let expected = baseline::one(&fixture.db).await??;
        let reply = detail(&fixture, 1, &owner).await?;
        let values = &data(&reply)?.inputs;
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
        let reply = list(&fixture, &owner).await?;
        let actual = database_error(&reply)?;
        assert_eq!(discriminant(actual), discriminant(&expected));
        // SQLx includes the decoder's private Rust path in native type errors.
        let expected = expected.to_string().replace(
            any::type_name::<Parameters>(),
            "ng_gateway_repository::persistence::action::Parameters",
        );
        assert_eq!(actual.to_string(), expected);
        drop(reply);
    }
    fixture.project(&[]).await?;
    drop(wire(detail(&fixture, 1, &owner).await?, StatusCode::OK)?);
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
            filters: vec![("device_id", json!(1))],
            expected_ids: vec![50, 40, 30, 10],
        },
        FilterCase {
            filters: vec![("device_id", json!(999))],
            expected_ids: vec![],
        },
        FilterCase {
            filters: vec![
                ("name", json!("zulu")),
                ("command", json!("write_main")),
                ("device_id", json!(1)),
            ],
            expected_ids: vec![30],
        },
        FilterCase {
            filters: vec![("sort_by", json!("name"))],
            expected_ids: vec![20, 10, 50, 30, 40],
        },
        FilterCase {
            filters: vec![("sort_by", json!("name")), ("sort_order", json!("desc"))],
            expected_ids: vec![30, 40, 50, 10, 20],
        },
        FilterCase {
            filters: vec![("sort_by", json!("id"))],
            expected_ids: vec![10, 20, 30, 40, 50],
        },
        FilterCase {
            filters: vec![("sort_by", json!("id")), ("sort_order", json!("desc"))],
            expected_ids: vec![50, 40, 30, 20, 10],
        },
        FilterCase {
            filters: vec![("sort_by", json!("unknown")), ("sort_order", json!("asc"))],
            expected_ids: vec![50, 40, 30, 20, 10],
        },
        FilterCase {
            filters: vec![("sort_order", json!("asc"))],
            expected_ids: vec![50, 40, 30, 20, 10],
        },
    ] {
        let query = params(1, 20, &filters)?;
        let expected = baseline::page(&fixture.db, &query).await?;
        let reply = page(&fixture, query, &owner).await?;
        assert_eq!(ids(&data(&reply)?.records), expected_ids);
        assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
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
        let reply = by_device(&fixture, 1, ordering, &owner).await?;
        assert_eq!(ids(&data(&reply)?.0), expected_ids);
        assert_eq!(
            serde_json::to_value(data(&reply)?)?,
            serde_json::to_value(expected)?
        );
        drop(reply);
    }
    let reply = list(&fixture, &owner).await?;
    assert_eq!(ids(&data(&reply)?.0), vec![10, 20, 30, 40, 50]);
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
        let reply = page(&fixture, params(number, 2, &[])?, &owner).await?;
        let result = data(&reply)?;
        assert_eq!(ids(&result.records), expected_ids);
        assert_eq!(
            (result.total, result.pages, result.page, result.page_size),
            (3, 2, number, 2)
        );
        drop(reply);
    }
    let input = receiving(&owner)?;
    let retention = input.into_parts().retention;
    let mut absence = None;
    fixture
        .reader()
        .read(ActionRead::Detail(999), &retention, &mut |rows| {
            absence = Some(rows.is_none());
        })
        .await?;
    assert_eq!(absence, Some(true));
    drop(retention);
    let missing = detail(&fixture, 999, &owner).await?;
    let error = inner_error(&missing)?;
    assert!(matches!(error,WebError::NotFound(name) if name=="ACTION"));
    assert_eq!(error.status_code(), StatusCode::NOT_FOUND);
    drop(missing);
    let reply = by_device(&fixture, 999, SortParams::default(), &owner).await?;
    assert!(data(&reply)?.0.is_empty());
    drop(reply);
    for (number, size) in [(0, 1), (1, 0), (1, 501), (u32::MAX, u32::MAX)] {
        let input = receiving(&owner)?;
        let error = super::page_query(params(number, size, &[])?, input.storage_credit())
            .err()
            .ok_or("invalid page accepted")?;
        let reply: Reply<ActionPageView> = input.map(|()| Err(error));
        let body: Value = serde_json::from_slice(&wire(reply, StatusCode::UNPROCESSABLE_ENTITY)?)?;
        assert_eq!(body["error"], "Unprocessable Entity");
    }
    for query in [
        params(u32::MAX, 1, &[])?,
        params(1, 500, &[("device_id", json!(999))])?,
    ] {
        let reply = page(&fixture, query, &owner).await?;
        assert!(data(&reply)?.records.is_empty());
        drop(reply);
    }
    let reply = page(&fixture, params(1, 500, &[])?, &owner).await?;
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
fn selection(shape: Shape, input: &RequestInput<()>) -> TestResult<ActionRead> {
    Ok(match shape {
        Shape::Page => ActionRead::Page(super::page_query(
            params(1, 1, &[])?,
            input.storage_credit(),
        )?),
        Shape::List => ActionRead::List,
        Shape::Detail => ActionRead::Detail(1),
        Shape::ByDevice => ActionRead::ByDevice {
            device_id: 1,
            sort: SortParams::default(),
        },
    })
}

enum Rendered {
    Page(Reply<ActionPageView>),
    List(Reply<ActionListView>),
    Detail(Reply<ActionDetailView>),
}

impl Rendered {
    fn new(shape: Shape, rows: &dyn ActionRows, input: RequestInput<()>) -> Self {
        match shape {
            Shape::Page => Self::Page(receiver::receive_page(rows, input)),
            Shape::Detail => Self::Detail(receiver::receive_detail(rows, input)),
            Shape::List | Shape::ByDevice => Self::List(receiver::receive_list(rows, input)),
        }
    }

    fn assert_capacity(self) -> TestResult {
        match self {
            Self::Page(reply) => assert_capacity(reply),
            Self::Detail(reply) => assert_capacity(reply),
            Self::List(reply) => assert_capacity(reply),
        }
    }

    fn output_refusal(self, original: &ByteBudget) -> TestResult {
        match self {
            Self::Page(reply) => output_refusal(reply, original),
            Self::Detail(reply) => output_refusal(reply, original),
            Self::List(reply) => output_refusal(reply, original),
        }
    }

    fn wire(self) -> TestResult<Bytes> {
        match self {
            Self::Page(reply) => wire(reply, StatusCode::OK),
            Self::Detail(reply) => wire(reply, StatusCode::OK),
            Self::List(reply) => wire(reply, StatusCode::OK),
        }
    }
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
        let mut delivered = false;
        let retention = input.into_parts().retention;
        let refused = fixture
            .reader()
            .read(ActionRead::Detail(1), &retention, &mut |_| delivered = true)
            .await
            .err()
            .ok_or("native row quota bypassed")?;
        assert!(!delivered);
        assert!(matches!(&refused, ActionReadError::Storage(error)
                if matches!(sqlite_row_limit(error), Some(SqliteResultLimitError::RetainedData { .. }))));
        drop(refused);
        drop(pressure);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        let selected = selection(shape, &same_origin)?;
        with_rows(&fixture, selected, retention.wrap(()), |rows, input| {
            let pressure = occupy(&original)?;
            let reply = Rendered::new(shape, rows, input);
            drop(pressure);
            Ok(reply)
        })
        .await?
        .assert_capacity()?;
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        let input = same_origin.context();
        let selected = selection(shape, &input)?;
        let reply = with_rows(&fixture, selected, input, |rows, input| {
            Ok(Rendered::new(shape, rows, input))
        })
        .await?;
        reply.output_refusal(&original)?;
        let input = same_origin.context();
        assert!(Shared::ptr_eq(input.origin(), same_origin.origin()));
        assert!(Shared::ptr_eq(
            input.storage_credit(),
            same_origin.storage_credit()
        ));
        let selected = selection(shape, &input)?;
        let reply = with_rows(&fixture, selected, input, |rows, input| {
            Ok(Rendered::new(shape, rows, input))
        })
        .await?;
        let bytes = reply.wire()?;
        drop(same_origin);
        let body: Value = serde_json::from_slice(&bytes)?;
        let config = match shape {
            Shape::Page => &body["data"]["records"][0]["inputs"][0]["driver_config"],
            Shape::Detail => &body["data"]["inputs"][0]["driver_config"],
            Shape::List | Shape::ByDevice => &body["data"][0]["inputs"][0]["driver_config"],
        };
        assert_eq!(config["payload"].as_str(), Some(payload.as_str()));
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

/// One actor waits behind the installed pool and a new owner reopens the same physical file.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn installed_reader_pool_recovery() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    fixture.seed(Seed::new(7, "retained action")).await?;
    {
        let member = fixture.db.get_sqlite_connection_pool().acquire().await?;
        let pending = list(&fixture, &owner);
        tokio::pin!(pending);
        assert!(time::timeout(Duration::from_millis(20), &mut pending)
            .await
            .is_err());
        drop(member);
        let reply = time::timeout(Duration::from_secs(2), pending).await??;
        assert_eq!(ids(&data(&reply)?.0), [7]);
    }

    let input = receiving(&owner)?;
    let same_origin = input.context();
    fixture.close_pool().await?;
    let failed = list(&fixture, &owner).await?;
    assert!(matches!(
        database_error(&failed)?,
        DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed)
    ));
    drop(failed);
    let reopened = fixture.reopen().await?;
    let retention = input.into_parts().retention;
    let mut recovered = None;
    reopened
        .action_reader()
        .read(ActionRead::List, &retention, &mut |rows| {
            recovered = rows.map(|rows| receiver::receive_list(rows, retention.clone().wrap(())));
        })
        .await?;
    let reply = recovered.ok_or("reopened reader returned no selection")?;
    assert_eq!(ids(&data(&reply)?.0), [7]);
    assert!(Shared::ptr_eq(
        reply.storage_credit(),
        same_origin.storage_credit()
    ));
    drop(reply);
    drop(retention);
    drop(same_origin);
    reopened.close().await?;
    owner.stop().await?;
    Ok(())
}

/// The installed row port charges owned fields before the Web receiver adopts them.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn action_row_transfers_backing() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    fixture.seed(Seed::new(1, "retained action")).await?;
    let input = receiving(&owner)?;
    let retention = input.into_parts().retention;
    let before = retention.storage_credit().bytes();
    let row_baseline = fixture.rows.used_bytes();
    let mut received = None;
    let mut at_handoff = before;
    fixture
        .reader()
        .read(ActionRead::Detail(1), &retention, &mut |rows| {
            received = rows.and_then(|rows| {
                let selected = rows.fields_at(0);
                at_handoff = retention.storage_credit().bytes();
                assert!(rows.fields_at(1).is_none());
                assert_eq!(retention.storage_credit().bytes(), at_handoff);
                selected
            });
        })
        .await?;

    assert_eq!(fixture.rows.used_bytes(), row_baseline);
    let value = received.ok_or("installed action omitted the selected row")??;
    assert_eq!(value.id, 1);
    assert_eq!(value.name, "retained action");
    assert!(at_handoff >= before + value.name.len() + value.command.len());
    let reply = retention.wrap(value);
    assert_eq!(reply.storage_credit().bytes(), at_handoff);
    drop(reply);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}
