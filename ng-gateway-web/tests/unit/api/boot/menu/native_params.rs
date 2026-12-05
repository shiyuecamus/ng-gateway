//! Preserve the real role-ID parameter bridge through the Menu snapshot/tree pipeline.
//! Success uses the admitted tree receiver; cancellation stops inside the actual SQLite worker.
//! The sibling tree tests cover ordering, topology policy and final HTTP byte aliases.

use super::{
    super::receiver,
    fixture::{role_ids, web_owner, Fixture, OwnedSystem, RoleSeed, TestResult},
    read_records,
};
use crate::response::handler::RetainResponse;
use actix_web::{body::MessageBody, http::StatusCode, rt, test, Responder};
use bytes::Bytes;
use mpsc::Sender;
use ng_gateway_domain::{
    enums::common::Status,
    ports::menu::{MenuReadError, MenuSelection},
    web::input::RequestInput,
};
use ng_gateway_runtime::{admission::ByteBudget, allocation::Buffer};
use sea_orm::sqlx;
use serde_json::Value;
use std::{
    error::Error as StdError,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem::size_of,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};
use test::TestRequest;
use tokio::{sync::Notify, time::timeout};

const DEADLOCK_GUARD: Duration = Duration::from_secs(5);

/// Run every success through the real flat forest Responder, without depending
/// on its private arena or assuming a recursively serializable MenuTree Vec.
async fn assigned_tree(
    fixture: &Fixture,
    input: RequestInput<Vec<i32>>,
    status: Status,
) -> TestResult<Bytes> {
    let parts = input.into_parts();
    let rows = read_records(
        fixture.reader.as_ref(),
        MenuSelection::Assigned {
            roles: parts.value,
            status,
        },
        parts.retention.wrap(()),
    )
    .await?;
    let reply = receiver::render_accessible(rows);
    let request = TestRequest::get()
        .uri("/api/menu/accessable")
        .to_http_request();
    let response = reply.retain_response().respond_to(&request);
    assert_eq!(response.status(), StatusCode::OK);
    response
        .into_body()
        .try_into_bytes()
        .map_err(|_| IoError::other("menu responder did not produce its owned wire bytes").into())
}

/// All fixture menus are independent roots. Do not impose order on assigned SQL rows.
fn tree_ids(wire: &Bytes) -> TestResult<Vec<i32>> {
    let value: Value = serde_json::from_slice(wire)?;
    assert_eq!(value["code"], 0);
    let values = value["data"]
        .as_array()
        .ok_or("tree response omitted its array")?;
    let mut ids = Vec::new();
    for node in values {
        let children = node["children"]
            .as_array()
            .ok_or("tree node omitted children")?;
        assert!(children.is_empty());
        ids.push(i32::try_from(
            node["id"]
                .as_i64()
                .ok_or("tree node omitted its integer id")?,
        )?);
    }
    ids.sort_unstable();
    Ok(ids)
}

async fn seed_menu(fixture: &Fixture, id: i32, status: i16) -> TestResult {
    sqlx::query("INSERT INTO main.menu(id,name,parent_id,type,path,component,title,status) VALUES(?,?,0,1,?,'fixture-component','fixture-title',?)")
        .bind(id).bind(format!("menu-leaf-{id}"))
        .bind(format!("/menu-leaf/{id}")).bind(status)
        .execute(fixture.seed_db.get_sqlite_connection_pool()).await?;
    Ok(())
}

fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(StdErrorKind::InvalidInput)?;
    Buffer::try_new(original, available, |_| 0)
}

/// Closing the sender releases the native callback on success and every early exit.
struct ReleaseGate(Option<Sender<()>>);
impl ReleaseGate {
    fn open(&mut self) {
        drop(self.0.take());
    }
}
impl Drop for ReleaseGate {
    fn drop(&mut self) {
        self.open();
    }
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn menu_snapshot_tree_keeps_relation_predicates_and_empty_sql() -> TestResult {
    let fixture = Fixture::new().await?;
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let mut disabled = RoleSeed::new(1001, "leaf-disabled-role");
    disabled.status = 1;
    disabled.kind = 0;
    fixture.seed_role(disabled).await?;
    fixture
        .seed_role(RoleSeed::new(1002, "leaf-enabled-role"))
        .await?;
    fixture
        .seed_role(RoleSeed::new(1003, "leaf-unselected-role"))
        .await?;
    for id in 1101..=1107 {
        seed_menu(&fixture, id, if id == 1103 { 1 } else { 0 }).await?;
    }
    for (from, from_type, to, to_type, kind) in [
        (1001, "ROLE", 1101, "MENU", "contains"),
        (1002, "ROLE", 1101, "MENU", "contains"),
        (1002, "ROLE", 1102, "MENU", "contains"),
        (1001, "ROLE", 1103, "MENU", "contains"),
        (1001, "USER", 1104, "MENU", "contains"),
        (1001, "ROLE", 1105, "ROLE", "contains"),
        (1001, "ROLE", 1106, "MENU", "common"),
        (1003, "ROLE", 1107, "MENU", "contains"),
    ] {
        fixture.relation(from, from_type, to, to_type, kind).await?;
    }
    let disabled_only = role_ids(&owner, &[1001])?;
    let values = assigned_tree(&fixture, disabled_only, Status::Enabled).await?;
    assert_eq!(tree_ids(&values)?, vec![1101]);
    drop(values);

    let roles = [1001, 1002, 1001];
    let values = assigned_tree(&fixture, role_ids(&owner, &roles)?, Status::Enabled).await?;
    assert_eq!(tree_ids(&values)?, vec![1101, 1102]);
    // The separate disabled-only read proves Role 1001 still contributes.
    // BuiltIn/Custom roles 1001/1002 must both work without an extra role-table
    // status/type join. Two relations and repeated IDs
    // must not duplicate the outer Menu rows selected by IN.
    assert_eq!(tree_ids(&values)?.len(), 2);
    drop(values);
    let values = assigned_tree(&fixture, role_ids(&owner, &roles)?, Status::Disabled).await?;
    assert_eq!(tree_ids(&values)?, vec![1103]);
    drop(values);

    let empty = role_ids(&owner, &[])?;
    let values = assigned_tree(&fixture, empty, Status::Enabled).await?;
    assert!(tree_ids(&values)?.is_empty());
    drop(values);
    // A real TEMP VIEW masks only this fixture's menu. Query preparation must
    // still fail for empty IDs; returning [] without SQL would hide this error.
    sqlx::query("CREATE TEMP VIEW menu AS SELECT * FROM missing_menu_leaf_source")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let parts = role_ids(&owner, &[])?.into_parts();
    let error = fixture
        .reader
        .read(
            MenuSelection::Assigned {
                roles: parts.value,
                status: Status::Enabled,
            },
            parts.retention.storage_credit(),
            &mut |_| panic!("failed empty menu query delivered rows"),
        )
        .await
        .err()
        .ok_or("empty IDs skipped the actual menu query")?;
    assert!(matches!(error, MenuReadError::Storage(_)));
    assert!(error.to_string().contains("missing_menu_leaf_source"));
    sqlx::query("DROP VIEW temp.menu")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let values = assigned_tree(&fixture, role_ids(&owner, &[])?, Status::Enabled).await?;
    assert!(tree_ids(&values)?.is_empty());
    drop(values);
    drop(error);
    drop(parts.retention);
    fixture.close().await?;
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn menu_snapshot_arguments_refuse_recover_and_survive_actual_waiter_abort() -> TestResult {
    let fixture = Fixture::new().await?;
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    fixture
        .seed_role(RoleSeed::new(1001, "native-leaf-role"))
        .await?;
    seed_menu(&fixture, 1101, 0).await?;
    fixture
        .relation(1001, "ROLE", 1101, "MENU", "contains")
        .await?;

    let ids = [1001_i32; 64];
    let input = role_ids(&owner, &ids)?;
    let input_live = original.used_bytes();
    let pressure = occupy(&original)?;
    let parts = input.into_parts();
    let error = fixture
        .reader
        .read(
            MenuSelection::Assigned {
                roles: parts.value,
                status: Status::Enabled,
            },
            parts.retention.storage_credit(),
            &mut |_| panic!("unadmitted native arguments delivered rows"),
        )
        .await
        .err()
        .ok_or("full original input domain admitted native argument copies")?;
    assert!(matches!(error, MenuReadError::Capacity));
    drop(error);
    drop(pressure);
    assert_eq!(original.used_bytes(), input_live);
    drop(parts.retention);
    assert_eq!(original.used_bytes(), baseline);
    let values = assigned_tree(&fixture, role_ids(&owner, &ids)?, Status::Enabled).await?;
    assert_eq!(tree_ids(&values)?, vec![1101]);
    drop(values);
    assert_eq!(original.used_bytes(), baseline);

    let entered = Arc::new(Notify::new());
    let finished = Arc::new(Notify::new());
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let (sender, receiver) = mpsc::channel();
    let mut release = ReleaseGate(Some(sender));
    let entering = Arc::clone(&entered);
    let retiring = Arc::clone(&finished);
    let calls = Arc::clone(&hook_calls);
    {
        let mut connection = fixture.db.get_sqlite_connection_pool().acquire().await?;
        let mut handle = connection.lock_handle().await?;
        let mut gate = Some(receiver);
        handle.set_progress_handler(1, move || {
            if let Some(receiver) = gate.take() {
                calls.fetch_add(1, Ordering::AcqRel);
                entering.notify_one();
                // Sender disconnection is this gate's normal release signal.
                // This public callback runs in the actual SQLite worker.
                let _released = receiver.recv();
                retiring.notify_one();
            }
            true
        });
    }
    let input = role_ids(&owner, &ids)?;
    let copied_bytes = ids
        .len()
        .checked_mul(size_of::<i32>())
        .ok_or("ID bytes overflow")?;
    let reader = Arc::clone(&fixture.reader);
    let waiter = rt::spawn(async move {
        let parts = input.into_parts();
        let rows = read_records(
            reader.as_ref(),
            MenuSelection::Assigned {
                roles: parts.value,
                status: Status::Enabled,
            },
            parts.retention.wrap(()),
        )
        .await?;
        let reply = receiver::render_accessible(rows);
        let request = TestRequest::get()
            .uri("/api/menu/accessable")
            .to_http_request();
        let response = reply.retain_response().respond_to(&request);
        assert_eq!(response.status(), StatusCode::OK);
        drop(response);
        Ok::<(), Box<dyn StdError>>(())
    });
    // No other SQL is submitted after the hook is armed. The pool's native
    // worker/storage domain is independent of the Web/input domain in Fixture,
    // so worker bookkeeping cannot mask premature input-credit retirement.
    let reached = timeout(DEADLOCK_GUARD, entered.notified()).await;
    waiter.abort();
    let joined = timeout(DEADLOCK_GUARD, waiter).await;
    let retained_after_abort = original.used_bytes();

    // Release and join the real worker before propagating assertions or errors.
    release.open();
    let retired = if reached.is_ok() {
        Some(timeout(DEADLOCK_GUARD, finished.notified()).await)
    } else {
        None
    };
    let closed = timeout(DEADLOCK_GUARD, fixture.close()).await;
    let final_bytes = original.used_bytes();

    reached.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "menu query never reached native progress callback",
        )
    })?;
    let joined = joined.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "menu waiter did not retire after abort",
        )
    })?;
    assert!(joined.is_err_and(|error| error.is_cancelled()));
    if let Some(retired) = retired {
        retired.map_err(|_| {
            IoError::new(
                StdErrorKind::TimedOut,
                "native menu callback did not retire",
            )
        })?;
    }
    closed.map_err(|_| {
        IoError::new(
            StdErrorKind::TimedOut,
            "menu pool/native scope did not close",
        )
    })??;
    assert_eq!(hook_calls.load(Ordering::Acquire), 1);
    assert!(
        retained_after_abort >= baseline + copied_bytes,
        "native parameter copies lost their original domain after waiter abort"
    );
    assert_eq!(final_bytes, baseline);
    owner.stop().await?;
    Ok(())
}
