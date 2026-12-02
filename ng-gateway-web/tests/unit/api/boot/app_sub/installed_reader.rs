//! The Web decoder borrows the installed subscription projection without an app locator.

use super::{
    data,
    fixture::{receiving, web_owner, Fixture, OwnedSystem, Seed, TestResult},
    ids, params, receiver,
};
use crate::response::error::WebError;
use actix_web::web;
use ng_gateway_domain::{
    domain::app_sub::{ChannelDeviceTree, DeviceTreeNode},
    error::storage::StorageError,
    lifecycle::ApplicationReadiness,
    ports::app_sub::AppSubRead,
};
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use ng_gateway_sdk::sdk::{SDK_BOOT_CONTRACT, SDK_VERSION};
use ng_gateway_test_support::{
    sqlite::database_cause,
    sqlite_rows::{ChannelRow, DeviceRow},
};
use sea_orm::{sqlx, ConnAcquireErr, DbErr};
use serde_json::json;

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

    let page_query = super::super::page_query(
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

/// Check the real joined rows, exact projection and storage errors over the installed pool.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn installed_tree_keeps_join() -> TestResult {
    let fixture = Fixture::new().await?;
    let pool = fixture.db.get_sqlite_connection_pool();
    sqlx::query(
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata)
         VALUES (1,'tree fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
    )
    .bind(SDK_BOOT_CONTRACT)
    .bind(SDK_VERSION)
    .bind("a".repeat(64))
    .execute(pool)
    .await?;
    // Parent identity, not insertion order or names, determines the old join order.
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
    let mut expected = Vec::new();
    for id in ChannelRow::ids(&fixture.db).await? {
        let channel = ChannelRow::read(&fixture.db, id).await?.ok_or("channel")?;
        let devices = DeviceRow::for_channel(&fixture.db, id).await?;
        expected.push(ChannelDeviceTree {
            id: channel.id,
            name: channel.name,
            devices: devices
                .into_iter()
                .map(|device| DeviceTreeNode {
                    id: device.id,
                    name: device.device_name,
                })
                .collect(),
        });
    }
    let budget = ByteBudget::try_new(64 * 1024)?;
    let reads = |ready| -> TestResult<_> {
        let readiness = Shared::try_new(&budget, || TreeReadiness(ready))?
            .map(|value| value as &dyn ApplicationReadiness);
        Ok(web::Data::new(super::super::AppSubReads::new(
            fixture.reader(),
            readiness,
        )))
    };
    let ready = reads(true)?;
    let stopped = reads(false)?;
    let response = super::super::device_tree(ready.clone()).await?;
    let rows = response.data.ok_or("tree response data missing")?;
    assert_eq!(rows, expected);
    assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), [12, 22]);
    assert_eq!(rows[0].devices.len(), 2);
    assert!(rows[0].devices.iter().any(|row| row.name == "disabled"));
    assert!(rows[1].devices.is_empty());

    fixture.close().await?;
    assert!(matches!(
        super::super::device_tree(stopped).await,
        Err(WebError::StorageError(StorageError::StorageUnavailable))
    ));
    assert!(matches!(
        super::super::device_tree(ready).await,
        Err(WebError::StorageError(error)) if matches!(database_cause(&error),
            Some(DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed)))
    ));
    Ok(())
}
