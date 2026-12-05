//! Actual Menu snapshots, receiving owner, flat forest writer, and final body aliases.
//! This module does not qualify the global auth context or raw MenuModel consumers.

use test::TestRequest;
#[path = "../baseline.rs"]
mod baseline;
#[path = "../owned_system.rs"]
mod fixture;
#[path = "../native_params.rs"]
mod native_params_tests;

use super::receiver;
use crate::{
    ingress::owner::Owner,
    response::{error::WebError, handler::RetainResponse, WebResponse, WebResult},
};
use actix_web::{body::MessageBody, http::StatusCode, test, Responder};
use bytes::Bytes;
use fixture::{receiving, role_ids, web_owner, Fixture, MenuSeed, OwnedSystem, TestResult};
use ng_gateway_domain::{
    domain::menu::MenuInfo,
    enums::common::Status,
    ports::menu::{MenuReadError, MenuReader, MenuSelection},
    web::input::RequestInput,
};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use ng_gateway_test_support::sqlite::{database_cause, sqlite_row_limit};
use sea_orm::{sqlx, DbErr};
use serde_json::{json, Value};
use sqlx::sqlite::SqliteResultLimitError;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem::discriminant,
};

fn accepted<T>(input: RequestInput<WebResult<T>>) -> TestResult<RequestInput<T>> {
    match input.transpose() {
        Ok(value) => Ok(value),
        Err(error) => Err(IoError::other(format!("fixture receiver failed: {}", *error)).into()),
    }
}

fn inner_db<T>(input: &RequestInput<WebResult<T>>) -> TestResult<&DbErr> {
    match &**input {
        Err(WebError::StorageError(error)) => database_cause(error)
            .ok_or_else(|| IoError::other(format!("wrong native database cause: {error}")).into()),
        Err(error) => Err(IoError::other(format!("wrong database adaptation: {error}")).into()),
        Ok(_) => Err(IoError::other("invalid projection was accepted").into()),
    }
}

/// Render the actual production Responder, without assuming a Serialize tree value.
fn wire<T: Responder>(reply: RequestInput<WebResult<T>>, expected: StatusCode) -> TestResult<Bytes>
where
    T::Body: 'static,
{
    let response = reply
        .retain_response()
        .respond_to(&TestRequest::get().to_http_request());
    assert_eq!(response.status(), expected);
    if expected == StatusCode::OK {
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .ok_or("missing JSON content type")?,
            "application/json"
        );
    }
    response
        .into_body()
        .try_into_bytes()
        .map_err(|_| IoError::other("response is not owned Bytes").into())
}

/// Receive real SQLite rows from the same port the Web routes use.
async fn read_records(
    reader: &dyn MenuReader,
    selection: MenuSelection,
    input: RequestInput<()>,
) -> TestResult<RequestInput<WebResult<Vec<MenuInfo>>>> {
    let mut records = None;
    reader
        .read(selection, input.storage_credit(), &mut |rows| {
            assert!(records.is_none());
            records = Some(receiver::receive_records(rows, input.context()));
        })
        .await?;
    records.ok_or_else(|| IoError::other("installed menu reader omitted the snapshot").into())
}

async fn records(
    fixture: &Fixture,
    owner: &Shared<Owner>,
) -> TestResult<RequestInput<WebResult<Vec<MenuInfo>>>> {
    read_records(
        fixture.reader.as_ref(),
        MenuSelection::WithStatus(Status::Enabled),
        receiving(owner)?,
    )
    .await
}

async fn all_wire(
    fixture: &Fixture,
    owner: &Shared<Owner>,
    expected: StatusCode,
) -> TestResult<Bytes> {
    wire(
        receiver::render_all(records(fixture, owner).await?),
        expected,
    )
}

async fn assigned_wire(
    fixture: &Fixture,
    owner: &Shared<Owner>,
    expected: StatusCode,
) -> TestResult<Bytes> {
    let parts = role_ids(owner, &[1001])?.into_parts();
    let rows = read_records(
        fixture.reader.as_ref(),
        MenuSelection::Assigned {
            roles: parts.value,
            status: Status::Enabled,
        },
        parts.retention.wrap(()),
    )
    .await?;
    wire(receiver::render_accessible(rows), expected)
}

fn data(bytes: &[u8]) -> TestResult<Value> {
    let mut envelope: Value = serde_json::from_slice(bytes)?;
    envelope
        .as_object_mut()
        .ok_or("missing response envelope")?
        .remove("data")
        .ok_or_else(|| IoError::other("missing response data").into())
}

fn root_ids(value: &Value) -> TestResult<Vec<i64>> {
    value
        .as_array()
        .ok_or("tree is not an array")?
        .iter()
        .map(|node| {
            node["id"]
                .as_i64()
                .ok_or_else(|| IoError::other("tree id is not an integer").into())
        })
        .collect()
}

fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(StdErrorKind::InvalidInput)?;
    Buffer::try_new(original, available, |_| 0)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn thirteen_fields_and_deferred_null_database_errors_match_original_derive() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    fixture
        .seed_menu(MenuSeed {
            kind: 0,
            path: "/界/\"q\"",
            component: "view\\component",
            sort: -7,
            title: "title\n界",
            icon: "",
            affix: true,
            keep: true,
            hidden: true,
            hide_children: true,
            ..MenuSeed::new(1001, 0, "menu-界")
        })
        .await?;
    fixture.own_rows().await?;
    let original = serde_json::to_value(baseline::row(&fixture.db, 1001).await??)?;
    let values = accepted(records(&fixture, &owner).await?)?;
    assert_eq!(values.len(), 1);
    assert_eq!(serde_json::to_value(&values[0])?, original);
    assert_eq!(
        original
            .as_object()
            .ok_or("original MenuInfo object")?
            .len(),
        13
    );
    drop(values);

    fixture.projection("SELECT id,parent_id,name,type,NULL AS path,NULL AS component,NULL AS sort,NULL AS title,NULL AS icon,2 AS affix_tab,-1 AS keep_alive,0 AS hide_in_menu,0 AS hide_children_in_menu,status FROM main.menu WHERE id=1001").await?;
    let values = accepted(records(&fixture, &owner).await?)?;
    assert_eq!(
        serde_json::to_value(&values[0])?,
        serde_json::to_value(baseline::row(&fixture.db, 1001).await??)?
    );
    assert!(
        values[0].path.is_none()
            && values[0].component.is_none()
            && values[0].sort.is_none()
            && values[0].title.is_none()
            && values[0].icon.is_none()
    );
    assert!(values[0].affix_tab && values[0].keep_alive);
    drop(values);

    struct ProjectionCase {
        parent: &'static str,
        name: &'static str,
        kind: &'static str,
        path: &'static str,
        affix: &'static str,
    }
    for case in [
        ProjectionCase {
            parent: "parent_id",
            name: "42",
            kind: "23",
            path: "path",
            affix: "affix_tab",
        },
        ProjectionCase {
            parent: "parent_id",
            name: "NULL",
            kind: "23",
            path: "path",
            affix: "affix_tab",
        },
        ProjectionCase {
            parent: "parent_id",
            name: "NULL",
            kind: "type",
            path: "42",
            affix: "'not-a-bool'",
        },
        ProjectionCase {
            parent: "parent_id",
            name: "NULL",
            kind: "type",
            path: "path",
            affix: "'not-a-bool'",
        },
        ProjectionCase {
            parent: "NULL",
            name: "NULL",
            kind: "type",
            path: "path",
            affix: "affix_tab",
        },
        ProjectionCase {
            parent: "parent_id",
            name: "NULL",
            kind: "type",
            path: "path",
            affix: "affix_tab",
        },
    ] {
        fixture.projection(&format!("SELECT id,{} AS parent_id,{} AS name,{} AS type,{} AS path,component,sort,title,icon,{} AS affix_tab,keep_alive,hide_in_menu,hide_children_in_menu,status FROM main.menu WHERE id=1001", case.parent, case.name, case.kind, case.path, case.affix)).await?;
        let original = baseline::row(&fixture.db, 1001)
            .await?
            .err()
            .ok_or("invalid original projection unexpectedly succeeded")?;
        let reply = records(&fixture, &owner).await?;
        let current = inner_db(&reply)?;
        assert_eq!(discriminant(current), discriminant(&original));
        assert_eq!(current.to_string(), original.to_string());
        drop(reply);
    }
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn all_filter_runs_after_full_decode_and_assigned_never_completes_ancestors() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    for row in [
        MenuSeed::new(1001, 0, "root"),
        MenuSeed {
            path: "/x/tenant-package/child",
            ..MenuSeed::new(1002, 0, "excluded")
        },
        MenuSeed::new(1003, 0, "null-path"),
        MenuSeed {
            path: "",
            ..MenuSeed::new(1004, 0, "empty-path")
        },
        MenuSeed {
            path: "/Tenant-Package",
            ..MenuSeed::new(1005, 0, "case-sensitive")
        },
        MenuSeed::new(1006, 1001, "child"),
    ] {
        fixture.seed_menu(row).await?;
    }
    fixture.projection("SELECT id,parent_id,name,CASE WHEN id=1002 THEN 23 ELSE type END AS type,path,component,sort,title,icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu,status FROM main.menu WHERE id>=1000").await?;
    let reply = receiver::render_all(records(&fixture, &owner).await?);
    assert!(inner_db(&reply)?.to_string().contains("23"));
    drop(reply);

    fixture.projection("SELECT id,parent_id,name,type,CASE WHEN id=1003 THEN NULL ELSE path END AS path,component,sort,title,icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu,status FROM main.menu WHERE id>=1000").await?;
    let actual = data(&all_wire(&fixture, &owner, StatusCode::OK).await?)?;
    let expected = serde_json::to_value(baseline::tree(baseline::all(&fixture.db).await?, true)?)?;
    assert_eq!(actual, expected);
    let mut ids = root_ids(&actual)?;
    ids.sort_unstable();
    assert_eq!(ids, vec![1001, 1004, 1005]);
    fixture
        .relation(1001, "ROLE", 1006, "MENU", "contains")
        .await?;
    assert_eq!(
        data(&assigned_wire(&fixture, &owner, StatusCode::OK).await?)?,
        json!([])
    );
    fixture
        .relation(1001, "ROLE", 1001, "MENU", "contains")
        .await?;
    fixture
        .relation(1001, "ROLE", 1002, "MENU", "contains")
        .await?;
    fixture
        .relation(1001, "ROLE", 1003, "MENU", "contains")
        .await?;
    let actual = data(&assigned_wire(&fixture, &owner, StatusCode::OK).await?)?;
    let expected = serde_json::to_value(baseline::tree(
        baseline::assigned(&fixture.db, 1001).await?,
        false,
    )?)?;
    assert_eq!(actual, expected);
    let mut ids = root_ids(&actual)?;
    ids.sort_unstable();
    assert_eq!(ids, vec![1001, 1002, 1003]);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn stable_sort_zero_ties_and_wire_metadata_match_small_original_trees() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    for row in [
        MenuSeed {
            sort: 7,
            ..MenuSeed::new(1001, 0, "root-\"one\"\\界")
        },
        MenuSeed {
            sort: 7,
            ..MenuSeed::new(1002, 0, "root-two")
        },
        MenuSeed {
            sort: -1,
            ..MenuSeed::new(1003, 1001, "before")
        },
        MenuSeed {
            sort: 0,
            affix: true,
            hidden: true,
            ..MenuSeed::new(1004, 1001, "zero")
        },
        MenuSeed {
            sort: 0,
            keep: true,
            hide_children: true,
            ..MenuSeed::new(1005, 1001, "null-sort")
        },
        MenuSeed {
            sort: 0,
            ..MenuSeed::new(1006, 1001, "zero-last")
        },
    ] {
        fixture.seed_menu(row).await?;
    }
    fixture.projection("SELECT id,parent_id,name,type,path,CASE WHEN id=1004 THEN NULL ELSE component END AS component,CASE WHEN id=1005 THEN NULL ELSE sort END AS sort,CASE WHEN id=1004 THEN NULL ELSE title END AS title,CASE WHEN id=1004 THEN NULL WHEN id=1006 THEN '' ELSE icon END AS icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu,status FROM (SELECT * FROM main.menu WHERE id=1002 UNION ALL SELECT * FROM main.menu WHERE id=1001 UNION ALL SELECT * FROM main.menu WHERE id=1006 UNION ALL SELECT * FROM main.menu WHERE id=1005 UNION ALL SELECT * FROM main.menu WHERE id=1004 UNION ALL SELECT * FROM main.menu WHERE id=1003)").await?;
    for id in 1001..=1006 {
        fixture
            .relation(1001, "ROLE", id, "MENU", "contains")
            .await?;
    }
    let expected = serde_json::to_vec(&WebResponse::ok(baseline::tree(
        baseline::all(&fixture.db).await?,
        true,
    )?))?;
    let bytes = all_wire(&fixture, &owner, StatusCode::OK).await?;
    assert_eq!(bytes.as_ref(), expected.as_slice());
    drop(bytes);
    let expected = serde_json::to_vec(&WebResponse::ok(baseline::tree(
        baseline::assigned(&fixture.db, 1001).await?,
        false,
    )?))?;
    let bytes = assigned_wire(&fixture, &owner, StatusCode::OK).await?;
    assert_eq!(bytes.as_ref(), expected.as_slice());
    let assigned = data(&bytes)?;
    drop(bytes);
    assert_eq!(root_ids(&assigned)?, vec![1002, 1001]);
    let root = assigned
        .as_array()
        .ok_or("tree array")?
        .iter()
        .find(|node| node["id"] == 1001)
        .ok_or("root one missing")?;
    assert_eq!(root_ids(&root["children"])?, vec![1003, 1006, 1005, 1004]);
    assert_eq!(root["has_children"], true);
    assert_eq!(root["parent_id"], 0);
    assert!(root.get("parentId").is_none() && root.get("hasChildren").is_none());
    let children = root["children"].as_array().ok_or("children array")?;
    let optional = children
        .iter()
        .find(|node| node["id"] == 1004)
        .ok_or("optional child missing")?;
    assert_eq!(optional["component"], Value::Null);
    assert_eq!(optional["meta"]["title"], "");
    assert_eq!(optional["meta"]["affixTab"], true);
    assert_eq!(optional["meta"]["hideInMenu"], true);
    for field in ["icon", "keepAlive", "noBasicLayout", "hideChildrenInMenu"] {
        assert!(optional["meta"].get(field).is_none());
    }
    assert_eq!(optional["children"], json!([]));
    assert_eq!(optional["has_children"], false);
    let null_sort = children
        .iter()
        .find(|node| node["id"] == 1005)
        .ok_or("null sort child missing")?;
    assert_eq!(null_sort["meta"]["order"], Value::Null);
    assert_eq!(null_sort["meta"]["keepAlive"], true);
    assert_eq!(null_sort["meta"]["hideChildrenInMenu"], true);
    let empty_icon = children
        .iter()
        .find(|node| node["id"] == 1006)
        .ok_or("empty icon child missing")?;
    assert_eq!(empty_icon["meta"]["icon"], "");
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn orphans_and_isolated_cycles_omit_but_retained_duplicate_and_root_cycle_fail() -> TestResult
{
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    for row in [
        MenuSeed::new(1001, 0, "root"),
        MenuSeed::new(1002, 9999, "orphan"),
        MenuSeed::new(1003, 1002, "orphan-child"),
        MenuSeed::new(1004, 1005, "cycle-a"),
        MenuSeed::new(1005, 1004, "cycle-b"),
        MenuSeed::new(1006, 1001, "child"),
    ] {
        fixture.seed_menu(row).await?;
    }
    fixture.own_rows().await?;
    let actual = data(&all_wire(&fixture, &owner, StatusCode::OK).await?)?;
    assert_eq!(root_ids(&actual)?, vec![1001]);
    assert_eq!(root_ids(&actual[0]["children"])?, vec![1006]);

    // This named invalid behavior never invokes the old recursive algorithm.
    fixture
        .projection(
            "SELECT * FROM main.menu WHERE id=1001 UNION ALL SELECT * FROM main.menu WHERE id=1001",
        )
        .await?;
    let invalid: Value = serde_json::from_slice(
        &all_wire(&fixture, &owner, StatusCode::INTERNAL_SERVER_ERROR).await?,
    )?;
    assert_eq!(invalid["error"], "Internal Server Error");
    fixture
        .projection(
            "SELECT * FROM main.menu WHERE id=1002 UNION ALL SELECT * FROM main.menu WHERE id=1002",
        )
        .await?;
    let invalid: Value = serde_json::from_slice(
        &all_wire(&fixture, &owner, StatusCode::INTERNAL_SERVER_ERROR).await?,
    )?;
    assert_eq!(invalid["error"], "Internal Server Error");
    fixture.projection("SELECT 0 AS id,0 AS parent_id,name,type,path,component,sort,title,icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu,status FROM main.menu WHERE id=1001").await?;
    let invalid: Value = serde_json::from_slice(
        &all_wire(&fixture, &owner, StatusCode::INTERNAL_SERVER_ERROR).await?,
    )?;
    assert_eq!(invalid["error"], "Internal Server Error");
    fixture.projection("SELECT CASE WHEN id=1001 THEN 0 ELSE 1006 END AS id,CASE WHEN id=1001 THEN 1006 ELSE 0 END AS parent_id,name,type,path,component,sort,title,icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu,status FROM main.menu WHERE id IN(1001,1006)").await?;
    let invalid: Value = serde_json::from_slice(
        &all_wire(&fixture, &owner, StatusCode::INTERNAL_SERVER_ERROR).await?,
    )?;
    assert_eq!(invalid["error"], "Internal Server Error");

    // Duplicate detection follows full decode and the original all-tree path filter.
    fixture.projection("SELECT id,parent_id,name,type,path,component,sort,title,icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu,status FROM main.menu WHERE id=1001 UNION ALL SELECT id,parent_id,name,type,'/tenant-package' AS path,component,sort,title,icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu,status FROM main.menu WHERE id=1001").await?;
    assert_eq!(
        root_ids(&data(&all_wire(&fixture, &owner, StatusCode::OK).await?)?)?,
        vec![1001]
    );
    fixture
        .relation(1001, "ROLE", 1001, "MENU", "contains")
        .await?;
    let invalid: Value = serde_json::from_slice(
        &assigned_wire(&fixture, &owner, StatusCode::INTERNAL_SERVER_ERROR).await?,
    )?;
    assert_eq!(invalid["error"], "Internal Server Error");
    fixture.projection("SELECT id,parent_id,name,type,'/tenant-package' AS path,component,sort,title,icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu,status FROM main.menu WHERE id=1001 UNION ALL SELECT id,parent_id,name,type,NULL AS path,component,sort,title,icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu,status FROM main.menu WHERE id=1001").await?;
    assert_eq!(
        data(&all_wire(&fixture, &owner, StatusCode::OK).await?)?,
        json!([])
    );
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

/// Check balanced structure iteratively; deep output is never parsed into recursive Value.
fn structural_depth(bytes: &[u8]) -> usize {
    let mut stack = Vec::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut maximum = 0;
    for byte in bytes.iter().copied() {
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
            continue;
        }
        match byte {
            b'"' => quoted = true,
            b'{' | b'[' => {
                stack.push(byte);
                maximum = maximum.max(stack.len());
            }
            b'}' | b']' => {
                let wanted = if byte == b'}' { b'{' } else { b'[' };
                assert_eq!(stack.pop(), Some(wanted));
            }
            _ => {}
        }
    }
    assert!(!quoted && !escaped && stack.is_empty());
    maximum
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn deep_valid_tree_build_writer_and_drop_are_flat_and_last_alias_retains_credit() -> TestResult
{
    const DEPTH: i32 = 256;
    let owner = web_owner()?;
    let budget = owner.allocation_budget().clone();
    let baseline = budget.used_bytes();
    let fixture = Fixture::new().await?;
    for offset in 0..DEPTH {
        let id = 1000 + offset;
        let parent = if offset == 0 { 0 } else { id - 1 };
        fixture
            .seed_menu(MenuSeed::new(id, parent, "deep-menu"))
            .await?;
    }
    fixture.own_rows().await?;
    // Exercise abandonment of the production flat value before serialization too.
    let reply = receiver::render_all(records(&fixture, &owner).await?);
    assert!(reply.is_ok());
    drop(reply);
    assert_eq!(budget.used_bytes(), baseline);
    let bytes = all_wire(&fixture, &owner, StatusCode::OK).await?;
    assert!(structural_depth(&bytes) > usize::try_from(DEPTH)?);
    assert_eq!(
        bytes
            .windows(b"\"name\":\"deep-menu\"".len())
            .filter(|window| *window == b"\"name\":\"deep-menu\"")
            .count(),
        usize::try_from(DEPTH)?
    );
    assert_eq!(
        bytes
            .windows(b"\"has_children\":true".len())
            .filter(|window| *window == b"\"has_children\":true")
            .count(),
        usize::try_from(DEPTH - 1)?
    );
    assert_eq!(
        bytes
            .windows(b"\"has_children\":false".len())
            .filter(|window| *window == b"\"has_children\":false")
            .count(),
        1
    );
    fixture.close().await?;
    let held = budget.used_bytes();
    assert!(held > baseline);
    let alias = bytes.clone();
    let slice = bytes.slice(0..1);
    drop(bytes);
    assert_eq!(budget.used_bytes(), held);
    drop(alias);
    assert_eq!(budget.used_bytes(), held);
    drop(slice);
    assert_eq!(budget.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn real_row_receive_and_output_refusals_recover_in_original_domain() -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let fixture = Fixture::new().await?;
    let title = "界".repeat(4096);
    fixture
        .seed_menu(MenuSeed {
            title: &title,
            ..MenuSeed::new(1001, 0, "quota")
        })
        .await?;
    fixture.own_rows().await?;
    let input = receiving(&owner)?;
    let same_origin = input.context();
    let row_baseline = fixture.rows.used_bytes();
    let pressure = occupy(&fixture.rows)?;
    let refused = fixture
        .reader
        .read(
            MenuSelection::WithStatus(Status::Enabled),
            input.storage_credit(),
            &mut |_| {
                panic!("native row refusal delivered a snapshot");
            },
        )
        .await
        .err()
        .ok_or("native rows bypassed quota")?;
    assert!(matches!(&refused, MenuReadError::Storage(error)
            if matches!(sqlite_row_limit(error), Some(SqliteResultLimitError::RetainedData { .. }))));
    drop(refused);
    drop(pressure);
    assert_eq!(fixture.rows.used_bytes(), row_baseline);
    let mut pressured = None;
    fixture
        .reader
        .read(
            MenuSelection::WithStatus(Status::Enabled),
            input.storage_credit(),
            &mut |rows| {
                pressured = Some(
                    occupy(&original)
                        .map(|_pressure| receiver::receive_records(rows, input.context())),
                );
            },
        )
        .await?;
    let reply =
        receiver::render_all(pressured.ok_or("installed menu reader omitted pressured snapshot")??);
    assert!(matches!(&*reply, Err(WebError::TooManyRequests)));
    drop(reply);
    drop(input);
    assert_eq!(fixture.rows.used_bytes(), row_baseline);

    let input = same_origin.context();
    assert!(Shared::ptr_eq(input.origin(), same_origin.origin()));
    assert!(Shared::ptr_eq(
        input.storage_credit(),
        same_origin.storage_credit()
    ));
    let rows = read_records(
        fixture.reader.as_ref(),
        MenuSelection::WithStatus(Status::Enabled),
        input,
    )
    .await?;
    let reply = receiver::render_all(rows);
    assert!(reply.is_ok());
    let pressure = occupy(&original)?;
    drop(wire(reply, StatusCode::TOO_MANY_REQUESTS)?);
    drop(pressure);
    let input = same_origin.context();
    let rows = read_records(
        fixture.reader.as_ref(),
        MenuSelection::WithStatus(Status::Enabled),
        input,
    )
    .await?;
    let bytes = wire(receiver::render_all(rows), StatusCode::OK)?;
    drop(same_origin);
    assert_eq!(data(&bytes)?[0]["meta"]["title"], title);
    fixture.close().await?;
    let held = original.used_bytes();
    assert!(held > baseline);
    let first = bytes.clone();
    let last = bytes.slice(0..1);
    drop(bytes);
    drop(first);
    assert_eq!(original.used_bytes(), held);
    drop(last);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}
