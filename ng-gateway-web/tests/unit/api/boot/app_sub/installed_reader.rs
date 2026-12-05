//! The Web decoder borrows the installed subscription projection without an app locator.

use super::{
    data,
    fixture::{receiving, web_owner, Fixture, OwnedSystem, Seed, TestResult},
    ids, params, receiver,
};
use crate::{
    api::boot::app_sub::{self, device_directory, AppSubReads},
    response::error::WebError,
};
use actix_web::web;
use ng_gateway_contracts::management::device_directory::DeviceDirectoryRequest;
use ng_gateway_domain::{
    error::storage::StorageError, lifecycle::ApplicationReadiness, ports::app_sub::AppSubRead,
};
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use ng_gateway_sdk::sdk::{SDK_BOOT_CONTRACT, SDK_VERSION};
use ng_gateway_test_support::sqlite::database_cause;
use sea_orm::{sqlx, ConnAcquireErr, DbErr};
use serde_json::json;
use web::Data;

#[actix_web::rt::test(system = "OwnedSystem")]
async fn installed_reads_without_application() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.seed(Seed::new(10, Some("[7,3,7]"))).await?;
    fixture
        .seed(Seed {
            app_id: 1002,
            ..Seed::new(20, Some("[]"))
        })
        .await?;

    let owner = web_owner()?;
    let input = receiving(&owner)?;
    let reader = fixture.reader();
    let row_baseline = fixture.rows.used_bytes();

    let mut list = None;
    reader
        .read(AppSubRead::List, input.storage_credit(), &mut |rows| {
            assert!(list.is_none());
            assert!(fixture.rows.used_bytes() > row_baseline);
            list = Some(receiver::receive_list(rows, input.context()));
        })
        .await?;
    assert_eq!(fixture.rows.used_bytes(), row_baseline);
    let reply = list.ok_or("installed reader omitted the complete list")?;
    assert!(Shared::ptr_eq(reply.origin(), input.origin()));
    assert!(Shared::ptr_eq(
        reply.storage_credit(),
        input.storage_credit()
    ));
    assert_eq!(ids(data(&reply)?), [10, 20]);
    assert_eq!(data(&reply)?[0].device_ids.as_deref(), Some(&[7, 3, 7][..]));
    drop(reply);

    let page_query = app_sub::page_query(
        params(1, 10, &[("app_id", json!(1001))])?,
        input.storage_credit(),
    )?;
    let mut page = None;
    reader
        .read(
            AppSubRead::Page(page_query),
            input.storage_credit(),
            &mut |rows| {
                assert!(page.is_none());
                assert!(fixture.rows.used_bytes() > row_baseline);
                page = Some(receiver::receive_page(rows, input.context()));
            },
        )
        .await?;
    assert_eq!(fixture.rows.used_bytes(), row_baseline);
    let reply = page.ok_or("installed reader omitted the complete page")?;
    assert!(Shared::ptr_eq(reply.origin(), input.origin()));
    assert!(Shared::ptr_eq(
        reply.storage_credit(),
        input.storage_credit()
    ));
    let result = data(&reply)?;
    assert_eq!(result.total, 1);
    assert_eq!(result.records[0].id, 10);
    assert_eq!(
        result.records[0].device_ids.as_deref(),
        Some(&[7, 3, 7][..])
    );
    drop((reply, input, reader));
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

/// Select the actual ready-only boundary independently of the SQLite fixture.
struct TreeReadiness(bool);

impl ApplicationReadiness for TreeReadiness {
    fn is_ready(&self) -> bool {
        self.0
    }
}

/// Verify cursor ordering, empty channels, name-only reads and original receiving backing.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn installed_directory_bounds_names_and_preserves_cursor_order() -> TestResult {
    let fixture = Fixture::new().await?;
    let pool = fixture.seed_db.get_sqlite_connection_pool();
    sqlx::query(
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata)
         VALUES (1,'tree fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
    )
    .bind(SDK_BOOT_CONTRACT)
    .bind(SDK_VERSION)
    .bind("a".repeat(64))
    .execute(pool)
    .await?;
    // The driver JSON is deliberately irrelevant to this directory projection.
    sqlx::query(
        "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config)
         VALUES (22,1,'empty','{}','{}'),(12,1,'selected','{}','{}')",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO device(id,channel_id,device_name,device_type,status,driver_config)
         VALUES (9,12,'disabled','fixture',1,'{}'),(3,12,'enabled','fixture',0,'{}')",
    )
    .execute(pool)
    .await?;
    sqlx::query("WITH RECURSIVE seq(i) AS (VALUES(1000) UNION ALL SELECT i+1 FROM seq WHERE i<2200) INSERT INTO device(id,channel_id,device_name,device_type,status,driver_config) SELECT i,12,printf('meter-%d',i),'fixture',0,'{}' FROM seq")
        .execute(pool).await?;
    sqlx::query("UPDATE device SET device_name=printf('%060000d',2199) WHERE id=2199")
        .execute(pool)
        .await?;
    let budget = ByteBudget::try_new(64 * 1024)?;
    let reads = |ready| -> TestResult<_> {
        let readiness = Shared::try_new(&budget, || TreeReadiness(ready))?
            .map(|value| value as &dyn ApplicationReadiness);
        Ok(Data::new(AppSubReads::new(fixture.reader(), readiness)))
    };
    let ready = reads(true)?;
    let stopped = reads(false)?;
    let owner = web_owner()?;
    let query = |channel_id, after_id, page_size| -> TestResult<_> {
        Ok(receiving(&owner)?.map(|()| DeviceDirectoryRequest {
            channel_id,
            after_id,
            page_size,
        }))
    };
    let directory = device_directory::receive;
    let response = directory(query(None, None, Some(1))?, &ready).await;
    let first = data(&response)?;
    assert_eq!(
        (
            first.records[0].id,
            first.records[0].name.as_str(),
            first.next_after_id
        ),
        (12, "selected", Some(12))
    );
    drop(response);
    let response = directory(query(None, Some(12), Some(1))?, &ready).await;
    let last = data(&response)?;
    assert_eq!((last.records[0].id, last.next_after_id), (22, None));
    drop(response);
    let response = directory(query(Some(22), None, None)?, &ready).await;
    assert!(data(&response)?.records.is_empty());
    let baseline = fixture.rows.used_bytes();
    drop(response);
    let mut cursor = None;
    let mut ids = Vec::new();
    loop {
        let response = directory(query(Some(12), cursor, Some(500))?, &ready).await;
        let page = data(&response)?;
        assert!(page.records.len() <= 500);
        ids.extend(page.records.iter().map(|node| node.id));
        cursor = page.next_after_id;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(
        ids,
        [3, 9].into_iter().chain(1000..=2200).collect::<Vec<_>>()
    );
    let tiny = query(Some(12), Some(2197), Some(1))?;
    let original = tiny.origin().allocation_budget().clone();
    let pressure = original
        .reserve(original.limit() - original.used_bytes() - 8192)
        .ok_or("request pressure")?;
    // The oversized name belongs to the lookahead and must not affect the visible row.
    let small = directory(tiny, &ready).await;
    assert_eq!(data(&small)?.next_after_id, Some(2198));
    drop(small);
    let refused = directory(query(Some(12), Some(2198), Some(1))?, &ready).await;
    assert!(matches!(
        refused.into_parts().value,
        Err(WebError::TooManyRequests)
    ));
    drop(pressure);
    assert_eq!(fixture.rows.used_bytes(), baseline);
    fixture.close().await?;
    let unavailable = directory(query(None, None, None)?, &stopped).await;
    assert!(matches!(
        unavailable.into_parts().value,
        Err(WebError::StorageError(StorageError::StorageUnavailable))
    ));
    let closed = directory(query(None, None, None)?, &ready).await;
    assert!(
        matches!(closed.into_parts().value, Err(WebError::StorageError(error)) if matches!(database_cause(&error),Some(DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed))))
    );
    owner.stop().await?;
    Ok(())
}
