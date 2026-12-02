//! Child of api::boot::user. Real SQLite/Web receivers and original macro/ORM baselines.
//! AuthIdentity authentication and bare MenuInfo/tree receiving are not qualified here.

#[path = "../baseline.rs"]
mod baseline;
#[path = "../owned_system.rs"]
mod fixture;
// The two native Menu parameter regressions moved to menu::receiving_tests.

use super::{
    super::role::{page_query, receiver as roles},
    receiver as users,
};
use crate::{
    ingress::{input_error, owner::Owner},
    response::{error::WebError, handler::RetainResponse, WebResponse, WebResult},
};
use actix_web::{body::MessageBody, http::StatusCode, test, Responder, ResponseError};
use bytes::Bytes;
use fixture::{receiving, web_owner, Fixture, OwnedSystem, RoleSeed, TestResult, UserSeed};
use ng_gateway_contracts::management::{
    role::{RolePageRequest, RolePageView},
    user::{UserPageRequest, UserPageView},
};
use ng_gateway_domain::{
    domain::{role::RoleInfo, user::UserInfo},
    ports::{
        role::{RoleReadError, RoleSelection},
        user_profile::UserProfileRead,
    },
    web::input::RequestInput,
};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use ng_gateway_test_support::sqlite::{database_cause, sqlite_row_limit};
use sea_orm::{sqlx, DbErr};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use std::{
    io,
    mem::{discriminant, size_of},
    sync::{mpsc, Arc},
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};

type Reply<T> = RequestInput<WebResult<WebResponse<T>>>;

fn query<T: DeserializeOwned>(page: u32, size: u32, filters: &[(&str, Value)]) -> TestResult<T> {
    let mut value = json!({"page": page.to_string(), "page_size": size.to_string()});
    let object = value
        .as_object_mut()
        .ok_or("query fixture is not an object")?;
    for (key, value) in filters {
        object.insert((*key).to_owned(), value.clone());
    }
    Ok(serde_json::from_value(value)?)
}
async fn user_detail(
    fixture: &Fixture,
    id: i32,
    owner: &Shared<Owner>,
) -> WebResult<Reply<UserInfo>> {
    let input = receiving(owner).map_err(input_error)?;
    Ok(fixture
        .profiles
        .receive(
            input.map(|()| UserProfileRead::Detail(id)),
            users::receive_detail,
        )
        .await)
}
async fn role_detail(
    fixture: &Fixture,
    id: i32,
    owner: &Shared<Owner>,
) -> WebResult<Reply<RoleInfo>> {
    let input = receiving(owner)
        .map_err(input_error)?
        .map(|()| RoleSelection::Detail(id));
    Ok(fixture
        .roles
        .receive(input, roles::receive_role)
        .await
        .map(|role| role.map(WebResponse::ok)))
}
async fn user_page(
    fixture: &Fixture,
    query: UserPageRequest,
    owner: &Shared<Owner>,
) -> WebResult<Reply<UserPageView>> {
    let input = receiving(owner).map_err(input_error)?;
    let query = super::page_query(query, input.storage_credit())?;
    Ok(fixture
        .profiles
        .receive(
            input.map(|()| UserProfileRead::Page(query)),
            users::receive_page,
        )
        .await)
}
async fn role_page(
    fixture: &Fixture,
    query: RolePageRequest,
    owner: &Shared<Owner>,
) -> WebResult<Reply<RolePageView>> {
    let input = receiving(owner).map_err(input_error)?;
    let query = page_query(query, input.storage_credit())?;
    Ok(fixture
        .roles
        .receive(
            input.map(|()| RoleSelection::Page(query)),
            roles::receive_page,
        )
        .await)
}
async fn assigned(
    fixture: &Fixture,
    id: i32,
    owner: &Shared<Owner>,
) -> TestResult<RequestInput<WebResult<Vec<RoleInfo>>>> {
    let input = receiving(owner)?.map(|()| RoleSelection::Assigned(id));
    Ok(fixture.roles.receive(input, roles::receive_records).await)
}
fn data<T>(reply: &Reply<T>) -> TestResult<&T> {
    match &**reply {
        Ok(response) => response
            .data
            .as_ref()
            .ok_or_else(|| io::Error::other("response data absent").into()),
        Err(error) => Err(io::Error::other(format!("unexpected receiver failure: {error}")).into()),
    }
}
fn accepted<T>(input: RequestInput<WebResult<T>>) -> TestResult<RequestInput<T>> {
    match input.transpose() {
        Ok(value) => Ok(value),
        Err(error) => Err(io::Error::other(format!("fixture receiver failed: {}", *error)).into()),
    }
}
fn inner_db<T>(input: &RequestInput<WebResult<T>>) -> TestResult<&DbErr> {
    match &**input {
        Err(WebError::StorageError(error)) => database_cause(error).ok_or_else(|| {
            io::Error::other(format!("wrong native database cause: {error}")).into()
        }),
        Err(other) => {
            Err(io::Error::other(format!("wrong database error adaptation: {other}")).into())
        }
        Ok(_) => Err(io::Error::other("invalid projection was accepted").into()),
    }
}
fn outer_error<T>(result: WebResult<T>) -> TestResult<WebError> {
    match result {
        Err(error) => Ok(error),
        Ok(_) => Err(io::Error::other("invalid request was accepted").into()),
    }
}
fn wire<T: Serialize>(reply: Reply<T>, expected: StatusCode) -> TestResult<Bytes> {
    let response = reply
        .retain_response()
        .respond_to(&test::TestRequest::get().to_http_request());
    assert_eq!(response.status(), expected);
    response
        .into_body()
        .try_into_bytes()
        .map_err(|_| io::Error::other("response is not owned Bytes").into())
}
fn occupy(original: &ByteBudget) -> io::Result<Buffer<u8>> {
    let remaining = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(io::ErrorKind::InvalidInput)?;
    Buffer::try_new(original, remaining, |_| 0)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn complete_user_and_role_fields_optional_json_and_native_numbers_match_original(
) -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    let additional = r#"{"dup":1,"dup":2,"wide":9007199254740993,"max":18446744073709551615,"nested":{"s":"界"}}"#;
    fixture
        .seed_user(UserSeed {
            additional,
            ..UserSeed::new(1001, "test-user-界")
        })
        .await?;
    fixture
        .seed_role(RoleSeed {
            additional,
            ..RoleSeed::new(1001, "test-role-界")
        })
        .await?;
    let expected = serde_json::to_value(baseline::user_detail(&fixture.db, 1001).await??)?;
    let reply = user_detail(&fixture, 1001, &owner).await?;
    assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
    let body: Value = serde_json::from_slice(&wire(reply, StatusCode::OK)?)?;
    assert_eq!(body["data"], expected);
    assert_eq!(
        body["data"].as_object().ok_or("user wire object")?.len(),
        10
    );
    assert!(body["data"].get("password").is_none());
    assert_eq!(
        body["data"]["additionalInfo"]["max"].as_u64(),
        Some(u64::MAX)
    );
    assert_eq!(body["data"]["additionalInfo"]["dup"], 2);
    let expected = serde_json::to_value(baseline::role_detail(&fixture.db, 1001).await??)?;
    let reply = role_detail(&fixture, 1001, &owner).await?;
    assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
    let body: Value = serde_json::from_slice(&wire(reply, StatusCode::OK)?)?;
    assert_eq!(body["data"], expected);
    assert_eq!(body["data"].as_object().ok_or("role wire object")?.len(), 9);
    for (expression, none) in [("NULL", true), ("'null'", false)] {
        fixture
            .user_projection("username", expression, "created_at")
            .await?;
        fixture
            .role_projection("name", expression, "created_at")
            .await?;
        let user = user_detail(&fixture, 1001, &owner).await?;
        let role = role_detail(&fixture, 1001, &owner).await?;
        assert_eq!(data(&user)?.additional_info.is_none(), none);
        assert_eq!(data(&role)?.additional_info.is_none(), none);
        if !none {
            assert_eq!(data(&user)?.additional_info, Some(Value::Null));
            assert_eq!(data(&role)?.additional_info, Some(Value::Null));
        }
        assert_eq!(
            serde_json::to_value(data(&user)?)?,
            serde_json::to_value(baseline::user_detail(&fixture.db, 1001).await??)?
        );
        assert_eq!(
            serde_json::to_value(data(&role)?)?,
            serde_json::to_value(baseline::role_detail(&fixture.db, 1001).await??)?
        );
        drop(user);
        drop(role);
    }
    fixture.optional_projections().await?;
    let user = user_detail(&fixture, 1001, &owner).await?;
    let role = role_detail(&fixture, 1001, &owner).await?;
    assert_eq!(
        serde_json::to_value(data(&user)?)?,
        serde_json::to_value(baseline::user_detail(&fixture.db, 1001).await??)?
    );
    assert_eq!(
        serde_json::to_value(data(&role)?)?,
        serde_json::to_value(baseline::role_detail(&fixture.db, 1001).await??)?
    );
    assert!(
        data(&user)?.avatar.is_none()
            && data(&user)?.phone.is_none()
            && data(&user)?.email.is_none()
    );
    assert!(data(&user)?.created_at.is_none() && data(&user)?.updated_at.is_none());
    assert!(
        data(&role)?.sort.is_none()
            && data(&role)?.created_at.is_none()
            && data(&role)?.updated_at.is_none()
    );
    drop(user);
    drop(role);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn both_derives_keep_deferred_null_then_json_then_dates_and_long_error_receipts() -> TestResult
{
    for role_kind in [false, true] {
        let owner = web_owner()?;
        let budget = owner.allocation_budget().clone();
        let baseline_bytes = budget.used_bytes();
        let fixture = Fixture::new().await?;
        fixture.seed_user(UserSeed::new(1001, "test-user")).await?;
        fixture.seed_role(RoleSeed::new(1001, "test-role")).await?;
        for (null_name, additional, created) in [
            (true, "'{bad'", "created_at"),
            (false, "'{bad'", "'bad-date'"),
            (true, "'{}'", "'bad-date'"),
            (true, "'{}'", "created_at"),
        ] {
            if role_kind {
                fixture
                    .role_projection(if null_name { "NULL" } else { "name" }, additional, created)
                    .await?;
            } else {
                fixture
                    .user_projection(
                        if null_name { "NULL" } else { "username" },
                        additional,
                        created,
                    )
                    .await?;
            }
            let expected = if role_kind {
                baseline::role_detail(&fixture.db, 1001).await?.err()
            } else {
                baseline::user_detail(&fixture.db, 1001).await?.err()
            }
            .ok_or("original derive accepted projection")?;
            if role_kind {
                let reply = role_detail(&fixture, 1001, &owner).await?;
                let actual = inner_db(&reply)?;
                assert_eq!(discriminant(actual), discriminant(&expected));
                assert_eq!(actual.to_string(), expected.to_string());
                drop(reply);
            } else {
                let reply = user_detail(&fixture, 1001, &owner).await?;
                let actual = inner_db(&reply)?;
                assert_eq!(discriminant(actual), discriminant(&expected));
                assert_eq!(actual.to_string(), expected.to_string());
                drop(reply);
            }
        }
        let bad = "invalid-date-".repeat(2048);
        let literal = format!("'{bad}'");
        let body = if role_kind {
            fixture.role_projection("name", "'{}'", &literal).await?;
            let expected = baseline::role_detail(&fixture.db, 1001)
                .await?
                .err()
                .ok_or("bad role date accepted")?;
            let reply = role_detail(&fixture, 1001, &owner).await?;
            assert_eq!(inner_db(&reply)?.to_string(), expected.to_string());
            assert!(reply.storage_credit().bytes() >= bad.len());
            wire(reply, StatusCode::INTERNAL_SERVER_ERROR)?
        } else {
            fixture
                .user_projection("username", "'{}'", &literal)
                .await?;
            let expected = baseline::user_detail(&fixture.db, 1001)
                .await?
                .err()
                .ok_or("bad user date accepted")?;
            let reply = user_detail(&fixture, 1001, &owner).await?;
            assert_eq!(inner_db(&reply)?.to_string(), expected.to_string());
            assert!(reply.storage_credit().bytes() >= bad.len());
            wire(reply, StatusCode::INTERNAL_SERVER_ERROR)?
        };
        let value: Value = serde_json::from_slice(&body)?;
        assert!(value["message"]
            .as_str()
            .ok_or("error message")?
            .contains(&bad));
        drop(value);
        fixture.close().await?;
        let live = budget.used_bytes();
        assert!(live > baseline_bytes);
        let alias = body.clone();
        let slice = body.slice(9..35);
        let expected = body[9..35].to_vec();
        drop(body);
        assert_eq!(budget.used_bytes(), live);
        drop(alias);
        assert_eq!(budget.used_bytes(), live);
        assert_eq!(&slice[..], expected.as_slice());
        drop(slice);
        assert_eq!(budget.used_bytes(), baseline_bytes);
        owner.stop().await?;
    }
    Ok(())
}

struct FilterCase {
    filters: Vec<(&'static str, Value)>,
}
#[actix_web::rt::test(system = "OwnedSystem")]
async fn pages_keep_like_status_inclusive_naive_time_encoding_and_original_created_desc(
) -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    for (id, label, email, status, time) in [
        (
            1003,
            "test-gamma",
            "gamma@example.invalid",
            0,
            "2026-10-31 01:02:04.123456789",
        ),
        (
            1001,
            "test-alpha_测",
            "alpha_测@example.invalid",
            1,
            "2026-10-31 01:02:03.123456789",
        ),
        (
            1002,
            "test-alphaX测",
            "alphaX测@example.invalid",
            0,
            "2026-10-31 01:02:03.123456789",
        ),
    ] {
        fixture
            .seed_user(UserSeed {
                id,
                username: label,
                email,
                status,
                additional: "{}",
                created: time,
            })
            .await?;
        fixture
            .seed_role(RoleSeed {
                id,
                name: label,
                code: email,
                status,
                kind: 1,
                additional: "{}",
                created: time,
            })
            .await?;
    }
    let cases = [
        FilterCase { filters: vec![] },
        FilterCase {
            filters: vec![("status", json!(0))],
        },
        FilterCase {
            filters: vec![("status", json!(1))],
        },
        FilterCase {
            filters: vec![("status", json!(7))],
        },
        FilterCase {
            filters: vec![
                ("start_time", json!("2026-10-31T09:02:03.123456789+08:00")),
                ("end_time", json!("2026-10-31T09:02:03.123456789+08:00")),
            ],
        },
        FilterCase {
            filters: vec![("start_time", json!("2026-10-31T01:02:04.123456789Z"))],
        },
        FilterCase {
            filters: vec![("end_time", json!("2026-10-31T01:02:03.123456789Z"))],
        },
        FilterCase {
            filters: vec![
                ("start_time", json!("2026-11-01T00:00:00Z")),
                ("end_time", json!("2026-10-01T00:00:00Z")),
            ],
        },
    ];
    for FilterCase { filters } in cases {
        let mut uf = vec![("username", json!("test-%"))];
        uf.extend(filters.clone());
        let mut rf = vec![("name", json!("test-%"))];
        rf.extend(filters);
        for number in [1, 2] {
            let uq: UserPageRequest = query(number, 2, &uf)?;
            let rq = query(number, 2, &rf)?;
            let expected = baseline::user_page(&fixture.db, &uq).await?;
            let reply = user_page(&fixture, uq, &owner).await?;
            assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
            drop(reply);
            let expected = baseline::role_page(&fixture.db, &rq).await?;
            let reply = role_page(&fixture, rq, &owner).await?;
            assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
            drop(reply);
        }
    }
    for (user_key, role_key) in [("username", "name"), ("email", "code")] {
        let uq: UserPageRequest = query(1, 20, &[(user_key, json!("alpha_测"))])?;
        let rq = query(1, 20, &[(role_key, json!("alpha_测"))])?;
        let expected = baseline::user_page(&fixture.db, &uq).await?;
        let reply = user_page(&fixture, uq, &owner).await?;
        assert_eq!(data(&reply)?.total, 2);
        assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
        drop(reply);
        let expected = baseline::role_page(&fixture.db, &rq).await?;
        let reply = role_page(&fixture, rq, &owner).await?;
        assert_eq!(data(&reply)?.total, 2);
        assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
        drop(reply);
    }
    // Predicate equality uses the original ORM/native NaiveDateTime encoder,
    // including its no-fraction/ms/us/ns representation, not HTTP formatting.
    for (id, stored, boundary) in [
        (1010, "2026-11-01 01:02:03", "2026-11-01T01:02:03Z"),
        (1011, "2026-11-01 01:02:03.123", "2026-11-01T01:02:03.123Z"),
        (
            1012,
            "2026-11-01 01:02:03.123456",
            "2026-11-01T01:02:03.123456Z",
        ),
        (
            1013,
            "2026-11-01 01:02:03.123456789",
            "2026-11-01T01:02:03.123456789Z",
        ),
    ] {
        let name = format!("fraction-{id}");
        fixture
            .seed_user(UserSeed {
                created: stored,
                ..UserSeed::new(id, &name)
            })
            .await?;
        fixture
            .seed_role(RoleSeed {
                created: stored,
                ..RoleSeed::new(id, &name)
            })
            .await?;
        let uq: UserPageRequest = query(
            1,
            20,
            &[
                ("username", json!("fraction-")),
                ("start_time", json!(boundary)),
                ("end_time", json!(boundary)),
            ],
        )?;
        let expected = baseline::user_page(&fixture.db, &uq).await?;
        let reply = user_page(&fixture, uq, &owner).await?;
        assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
        assert_eq!(
            data(&reply)?
                .records
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [id]
        );
        drop(reply);
        let rq = query(
            1,
            20,
            &[
                ("name", json!("fraction-")),
                ("start_time", json!(boundary)),
                ("end_time", json!(boundary)),
            ],
        )?;
        let expected = baseline::role_page(&fixture.db, &rq).await?;
        let reply = role_page(&fixture, rq, &owner).await?;
        assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
        assert_eq!(
            data(&reply)?
                .records
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [id]
        );
        drop(reply);
    }
    // Supply equal timestamps in a deliberately different view input order.
    // Only the original ORM's observed order is the oracle; no new tie-breaker
    // or assumed stable sort is introduced by this test.
    sqlx::query("CREATE TEMP VIEW user AS SELECT * FROM main.user WHERE id=1002 UNION ALL SELECT * FROM main.user WHERE id=1001")
        .execute(fixture.db.get_sqlite_connection_pool()).await?;
    sqlx::query("CREATE TEMP VIEW role AS SELECT * FROM main.role WHERE id=1002 UNION ALL SELECT * FROM main.role WHERE id=1001")
        .execute(fixture.db.get_sqlite_connection_pool()).await?;
    let uq: UserPageRequest = query(1, 20, &[])?;
    let rq = query(1, 20, &[])?;
    let expected = baseline::user_page(&fixture.db, &uq).await?;
    let reply = user_page(&fixture, uq, &owner).await?;
    assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
    drop(reply);
    let expected = baseline::role_page(&fixture.db, &rq).await?;
    let reply = role_page(&fixture, rq, &owner).await?;
    assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
    drop(reply);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn lists_stay_unordered_and_paging_repairs_do_not_cap_valid_huge_values() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    for id in [1003, 1001, 1002] {
        fixture
            .seed_user(UserSeed::new(id, &format!("test-user-{id}")))
            .await?;
        fixture
            .seed_role(RoleSeed::new(id, &format!("test-role-{id}")))
            .await?;
    }
    sqlx::query("PRAGMA reverse_unordered_selects=ON")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let input = receiving(&owner)?;
    let reply = fixture
        .profiles
        .receive(input.map(|()| UserProfileRead::List), users::receive_list)
        .await;
    assert_eq!(
        serde_json::to_value(data(&reply)?)?,
        baseline::user_list(&fixture.db).await?
    );
    drop(reply);
    let input = receiving(&owner)?;
    let reply = fixture
        .roles
        .receive(input.map(|()| RoleSelection::List), roles::receive_records)
        .await
        .map(|roles| roles.map(WebResponse::ok));
    assert_eq!(
        serde_json::to_value(data(&reply)?)?,
        baseline::role_list(&fixture.db).await?
    );
    drop(reply);
    for (number, size) in [(0, 1), (1, 0), (1, u32::MAX), (u32::MAX, u32::MAX)] {
        assert_eq!(
            outer_error(user_page(&fixture, query(number, size, &[])?, &owner).await)?
                .status_code(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            outer_error(role_page(&fixture, query(number, size, &[])?, &owner).await)?
                .status_code(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let u = user_page(&fixture, query(u32::MAX, 1, &[])?, &owner).await?;
    assert!(data(&u)?.records.is_empty());
    drop(u);
    let r = role_page(&fixture, query(u32::MAX, 1, &[])?, &owner).await?;
    assert!(data(&r)?.records.is_empty());
    drop(r);
    let u = user_page(
        &fixture,
        query(1, 500, &[("username", json!("absent-fixture"))])?,
        &owner,
    )
    .await?;
    assert!(data(&u)?.records.is_empty());
    drop(u);
    let r = role_page(
        &fixture,
        query(1, 500, &[("name", json!("absent-fixture"))])?,
        &owner,
    )
    .await?;
    assert!(data(&r)?.records.is_empty());
    drop(r);
    let uq: UserPageRequest = query(1, 500, &[])?;
    let expected = baseline::user_page(&fixture.db, &uq).await?;
    let u = user_page(&fixture, uq, &owner).await?;
    assert!(!data(&u)?.records.is_empty());
    assert_eq!(serde_json::to_value(data(&u)?)?, expected);
    drop(u);
    let rq = query(1, 500, &[])?;
    let expected = baseline::role_page(&fixture.db, &rq).await?;
    let r = role_page(&fixture, rq, &owner).await?;
    assert!(!data(&r)?.records.is_empty());
    assert_eq!(serde_json::to_value(data(&r)?)?, expected);
    drop(r);
    let missing = user_detail(&fixture, 999999, &owner).await?;
    assert!(matches!(&*missing, Err(WebError::NotFound(value)) if value == "USER"));
    drop(missing);
    let absent = role_detail(&fixture, 999999, &owner).await?;
    assert!(matches!(&*absent, Err(WebError::NotFound(kind)) if kind == "ROLE"));
    drop(absent);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn assigned_roles_keep_all_relation_conditions_enabled_in_dedup_and_no_user_auth_filter(
) -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    fixture
        .seed_user(UserSeed {
            status: 1,
            ..UserSeed::new(1001, "test-disabled-user")
        })
        .await?;
    for id in 1001..=1008 {
        fixture
            .seed_role(RoleSeed {
                status: if id == 1003 { 1 } else { 0 },
                kind: if id == 1001 { 0 } else { 1 },
                ..RoleSeed::new(id, &format!("test-role-{id}"))
            })
            .await?;
    }
    for relation in [
        (1001, "USER", 1001, "ROLE", "contains"),
        (1001, "USER", 1002, "ROLE", "contains"),
        (1001, "USER", 1002, "ROLE", "contains"),
        (1001, "USER", 1003, "ROLE", "contains"),
        (1001, "ROLE", 1004, "ROLE", "contains"),
        (1001, "USER", 1005, "MENU", "contains"),
        (1001, "USER", 1006, "ROLE", "common"),
        (1002, "USER", 1007, "ROLE", "contains"),
        (1001, "USER", 1008, "ROLE", "contains"),
    ] {
        fixture
            .relation(relation.0, relation.1, relation.2, relation.3, relation.4)
            .await?;
    }
    let expected = baseline::assigned(&fixture.db, 1001).await?;
    let rows = accepted(assigned(&fixture, 1001, &owner).await?)?;
    assert_eq!(
        serde_json::to_value(&*rows)?,
        serde_json::to_value(expected)?
    );
    let mut ids = rows.iter().map(|row| row.id).collect::<Vec<_>>();
    ids.sort_unstable();
    assert_eq!(ids, [1001, 1002, 1008]);
    drop(rows);
    // Getter never checked user existence; the higher-level assigned_ids helper does.
    let rows = accepted(assigned(&fixture, 1002, &owner).await?)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, 1007);
    drop(rows);
    let rows = accepted(assigned(&fixture, 999999, &owner).await?)?;
    assert!(rows.is_empty());
    drop(rows);
    fixture
        .role_projection(
            "name",
            "additional_info",
            "CASE WHEN id=1003 THEN 'excluded-role-bad-date' ELSE created_at END",
        )
        .await?;
    let rows = accepted(assigned(&fixture, 1001, &owner).await?)?;
    assert_eq!(
        serde_json::to_value(&*rows)?,
        serde_json::to_value(baseline::assigned(&fixture.db, 1001).await?)?
    );
    drop(rows);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn current_user_and_assigned_ids_decode_complete_roles_before_projection_and_keep_flags(
) -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    fixture.seed_user(UserSeed::new(1001, "test-user")).await?;
    fixture.seed_user(UserSeed::new(1002, "test-empty")).await?;
    fixture.seed_role(RoleSeed::new(1001, "test-role")).await?;
    fixture
        .relation(1001, "USER", 1001, "ROLE", "contains")
        .await?;
    for flag in [false, true] {
        let value = accepted(
            users::current_user(
                &fixture.profiles,
                &fixture.roles,
                1001,
                flag,
                receiving(&owner)?,
            )
            .await,
        )?;
        assert_eq!(value.must_change_password, flag);
        let roles = value
            .roles
            .as_ref()
            .ok_or("assigned role list became None")?;
        assert_eq!(roles.len(), 1);
        assert_eq!((roles[0].id, roles[0].code.as_str()), (1001, "test-role"));
        drop(value);
    }
    let empty = accepted(
        users::current_user(
            &fixture.profiles,
            &fixture.roles,
            1002,
            true,
            receiving(&owner)?,
        )
        .await,
    )?;
    assert_eq!(empty.roles.as_ref().map(Vec::len), Some(0));
    assert!(empty.must_change_password);
    drop(empty);
    let ids = accepted(
        users::assigned_ids(&fixture.profiles, &fixture.roles, 1001, receiving(&owner)?).await,
    )?;
    assert_eq!(&*ids, &[1001]);
    drop(ids);
    let missing = users::assigned_ids(
        &fixture.profiles,
        &fixture.roles,
        999999,
        receiving(&owner)?,
    )
    .await;
    assert!(matches!(&*missing,Err(WebError::NotFound(value)) if value=="User"));
    drop(missing);
    let missing = users::current_user(
        &fixture.profiles,
        &fixture.roles,
        999999,
        true,
        receiving(&owner)?,
    )
    .await;
    assert!(matches!(&*missing,Err(WebError::NotFound(value)) if value=="USER"));
    drop(missing);

    fixture
        .role_projection("name", "'{bad'", "created_at")
        .await?;
    let expected = baseline::role_detail(&fixture.db, 1001)
        .await?
        .err()
        .ok_or("invalid role JSON accepted")?;
    let current = users::current_user(
        &fixture.profiles,
        &fixture.roles,
        1001,
        false,
        receiving(&owner)?,
    )
    .await;
    assert_eq!(inner_db(&current)?.to_string(), expected.to_string());
    drop(current);
    let ids =
        users::assigned_ids(&fixture.profiles, &fixture.roles, 1001, receiving(&owner)?).await;
    assert_eq!(inner_db(&ids)?.to_string(), expected.to_string());
    drop(ids);
    fixture
        .role_projection("name", "'{}'", "'role-date-required'")
        .await?;
    let expected = baseline::role_detail(&fixture.db, 1001)
        .await?
        .err()
        .ok_or("invalid role date accepted")?;
    let current = users::current_user(
        &fixture.profiles,
        &fixture.roles,
        1001,
        false,
        receiving(&owner)?,
    )
    .await;
    assert_eq!(inner_db(&current)?.to_string(), expected.to_string());
    drop(current);
    let ids =
        users::assigned_ids(&fixture.profiles, &fixture.roles, 1001, receiving(&owner)?).await;
    assert_eq!(inner_db(&ids)?.to_string(), expected.to_string());
    drop(ids);
    fixture
        .user_projection("username", "'{}'", "'user-date-first'")
        .await?;
    let expected = baseline::user_detail(&fixture.db, 1001)
        .await?
        .err()
        .ok_or("invalid user date accepted")?;
    let current = users::current_user(
        &fixture.profiles,
        &fixture.roles,
        1001,
        true,
        receiving(&owner)?,
    )
    .await;
    assert_eq!(inner_db(&current)?.to_string(), expected.to_string());
    drop(current);
    // No user means the exists gate wins even while selected Role data is malformed.
    fixture
        .relation(999999, "USER", 1001, "ROLE", "contains")
        .await?;
    let missing = users::assigned_ids(
        &fixture.profiles,
        &fixture.roles,
        999999,
        receiving(&owner)?,
    )
    .await;
    assert!(matches!(&*missing,Err(WebError::NotFound(value)) if value=="User"));
    drop(missing);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn real_receiving_quota_recovers_and_composed_simple_roles_keep_last_wire_alias() -> TestResult
{
    let owner = web_owner()?;
    let budget = owner.allocation_budget().clone();
    let baseline_bytes = budget.used_bytes();
    let fixture = Fixture::new().await?;
    let large = "界".repeat(16 * 1024);
    let additional = serde_json::to_string(&json!({"payload":&large}))?;
    fixture
        .seed_user(UserSeed {
            additional: &additional,
            ..UserSeed::new(1001, "test-user")
        })
        .await?;
    fixture
        .seed_role(RoleSeed {
            code: &large,
            additional: &additional,
            ..RoleSeed::new(1001, "test-role")
        })
        .await?;
    fixture
        .relation(1001, "USER", 1001, "ROLE", "contains")
        .await?;
    let input = receiving(&owner)?;
    let same = input.context();
    let row_baseline = fixture.rows.used_bytes();
    let row_pressure = occupy(&fixture.rows)?;
    let row_error = fixture
        .repository
        .role_reader()
        .read(
            RoleSelection::Assigned(1001),
            input.storage_credit(),
            &mut |_| panic!("unadmitted Role rows were delivered"),
        )
        .await
        .err()
        .ok_or("native role rows bypassed their real data budget")?;
    assert!(matches!(&row_error, RoleReadError::Storage(error)
            if matches!(sqlite_row_limit(error), Some(sqlx::sqlite::SqliteResultLimitError::RetainedData { .. }))));
    drop(row_error);
    drop(row_pressure);
    assert_eq!(fixture.rows.used_bytes(), row_baseline);
    let refused = fixture
        .roles
        .receive(
            input.map(|()| RoleSelection::Assigned(1001)),
            |snapshot, input| {
                assert!(fixture.rows.used_bytes() > row_baseline);
                match occupy(&budget) {
                    Ok(_pressure) => roles::receive_records(snapshot, input),
                    Err(error) => input.map(|()| Err(input_error(error))),
                }
            },
        )
        .await;
    assert!(matches!(&*refused, Err(WebError::TooManyRequests)));
    drop(refused);
    assert_eq!(fixture.rows.used_bytes(), row_baseline);
    let input = same.context().map(|()| RoleSelection::Assigned(1001));
    let received = accepted(fixture.roles.receive(input, roles::receive_records).await)?;
    assert!(Shared::ptr_eq(
        received.storage_credit(),
        same.storage_credit()
    ));
    let pressure = occupy(&budget)?;
    let refused = roles::simple_roles(received);
    assert!(matches!(&*refused, Err(WebError::TooManyRequests)));
    drop(refused);
    drop(pressure);
    let input = same.context().map(|()| RoleSelection::Assigned(1001));
    let received = accepted(fixture.roles.receive(input, roles::receive_records).await)?;
    let simple = roles::simple_roles(received);
    let simple = accepted(simple)?;
    assert_eq!(simple[0].code, large);
    assert!(Shared::ptr_eq(
        simple.storage_credit(),
        same.storage_credit()
    ));
    drop(simple);
    drop(same);

    let input = receiving(&owner)?;
    let current = users::current_user(&fixture.profiles, &fixture.roles, 1001, true, input).await;
    assert!(current.storage_credit().bytes() >= large.len() * 2);
    let body = wire(
        current.map(|result| result.map(WebResponse::ok)),
        StatusCode::OK,
    )?;
    let value: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        value["data"]["roles"][0]["code"].as_str(),
        Some(large.as_str())
    );
    assert_eq!(value["data"]["mustChangePassword"], true);
    drop(value);
    fixture.close().await?;
    let live = budget.used_bytes();
    assert!(live > baseline_bytes);
    let alias = body.clone();
    let slice = body.slice(7..31);
    let expected = body[7..31].to_vec();
    drop(body);
    assert_eq!(budget.used_bytes(), live);
    drop(alias);
    assert_eq!(budget.used_bytes(), live);
    assert_eq!(&slice[..], expected.as_slice());
    drop(slice);
    assert_eq!(budget.used_bytes(), baseline_bytes);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn abandoned_assigned_role_read_retains_the_native_identifier() -> TestResult {
    const GUARD: Duration = Duration::from_secs(5);
    let fixture = Fixture::new().await?;
    fixture
        .seed_user(UserSeed::new(1001, "cancel-role-reader"))
        .await?;
    fixture
        .seed_role(RoleSeed::new(1001, "cancel-role-result"))
        .await?;
    fixture
        .relation(1001, "USER", 1001, "ROLE", "contains")
        .await?;
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let entered = Arc::new(Notify::new());
    let left = Arc::new(Notify::new());
    let native_entered = Arc::clone(&entered);
    let native_left = Arc::clone(&left);
    let (release, gate) = mpsc::channel::<()>();
    {
        let mut connection = fixture.db.get_sqlite_connection_pool().acquire().await?;
        let mut handle = connection.lock_handle().await?;
        let mut gate = Some(gate);
        handle.set_progress_handler(1, move || {
            if let Some(gate) = gate.take() {
                native_entered.notify_one();
                let _released = gate.recv();
                native_left.notify_one();
            }
            true
        });
    }
    let request = receiving(&owner)?.map(|()| RoleSelection::Assigned(1001));
    let reads = Arc::clone(&fixture.roles);
    let wait =
        actix_web::rt::spawn(async move { reads.receive(request, roles::receive_records).await });
    let reached = timeout(GUARD, entered.notified()).await;
    wait.abort();
    let joined = timeout(GUARD, wait).await;
    let retained = original.used_bytes();
    // Release the real worker before any assertion can retire the fixture.
    drop(release);
    let left = if reached.is_ok() {
        Some(timeout(GUARD, left.notified()).await)
    } else {
        None
    };
    let closed = timeout(GUARD, fixture.close()).await;
    reached?;
    assert!(joined?.is_err_and(|error| error.is_cancelled()));
    if let Some(left) = left {
        left?;
    }
    closed??;
    assert!(retained >= baseline + size_of::<i32>());
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}
