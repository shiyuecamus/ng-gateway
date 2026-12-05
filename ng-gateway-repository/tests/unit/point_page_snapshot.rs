//! Contend a real DELETE-journal writer while the ordinary point page counts its rows.

use super::read::PointSnapshot;
use ng_gateway_domain::{domain::point::PointPageQuery, ports::topology::PointRows};
use ng_gateway_runtime::{
    admission::{native::NativeJoinScope, ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
        Connection, SqliteConnection,
    },
    SqlxSqliteConnector,
};
use std::{
    error::Error as StdError,
    sync::{mpsc, Mutex},
    time::Duration,
};
use tempfile::tempdir;
use tokio::{runtime::Handle, sync::oneshot, time::timeout};

type TestResult<T = ()> = Result<T, Box<dyn StdError + Send + Sync>>;
const GUARD: Duration = Duration::from_secs(5);

fn query() -> PointPageQuery {
    PointPageQuery {
        key: Some("sensor".into()),
        name: None,
        device_id: None,
        r#type: None,
        data_type: None,
        access_mode: None,
        sort: Default::default(),
        window: Default::default(),
    }
}

#[tokio::test]
async fn point_page_count_and_rows_share_snapshot_through_pending_writer() -> TestResult {
    let directory = tempdir()?;
    let budget = ByteBudget::try_new(16 * 1024 * 1024)?;
    let native = NativeJoinScope::new(&Handle::current(), &budget, 2)?;
    let options = SqliteConnectOptions::new()
        .filename(directory.path().join("points.sqlite"))
        .create_if_missing(true)
        .admitted_on(&native)
        .row_data_budget(&budget)
        .journal_mode(SqliteJournalMode::Delete);
    let mut writer = SqliteConnection::connect_with(
        &options
            .clone()
            .busy_timeout(Duration::ZERO)
            .collation("page_probe", str::cmp),
    )
    .await?;
    sqlx::query(
        "CREATE TABLE point (id INTEGER PRIMARY KEY, device_id INTEGER DEFAULT 1, name TEXT DEFAULT 'p',
         key TEXT COLLATE page_probe, type INTEGER DEFAULT 0, data_type INTEGER DEFAULT 0,
         access_mode INTEGER DEFAULT 0, unit TEXT, min_value REAL, max_value REAL,
         transform_data_type INTEGER, transform_scale REAL, transform_offset REAL,
         transform_negate BOOLEAN DEFAULT 0, driver_config TEXT DEFAULT '{}')",
    )
    .execute(&mut writer)
    .await?;
    sqlx::query("INSERT INTO point(id,key) VALUES (1,'sensor')")
        .execute(&mut writer)
        .await?;
    let (entered, counting) = oneshot::channel();
    let (resume, released) = mpsc::channel();
    let gate = Mutex::new(Some((entered, released)));
    let options = options.collation("page_probe", move |left, right| {
        if let Some((entered, released)) = gate.lock().expect("exclusive comparison gate").take() {
            let _ = entered.send(());
            let _ = released.recv_timeout(GUARD);
        }
        left.cmp(right)
    });
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    let db = SqlxSqliteConnector::from_sqlx_sqlite_pool(pool);
    let receiving = Shared::try_new(&budget, || DataLease::from(ByteLease::new(budget.clone())))?;
    let page = PointSnapshot::page(db.clone(), query(), &receiving);
    let insert = async {
        timeout(GUARD, counting).await??;
        sqlx::query("BEGIN IMMEDIATE").execute(&mut writer).await?;
        sqlx::query("INSERT INTO point(id,key) VALUES (2,'sensor')")
            .execute(&mut writer)
            .await?;
        // The pending writer now prevents a fresh reader from starting. Only the reader
        // already holding its original snapshot can issue another SELECT of the old state.
        let blocked = sqlx::query("COMMIT")
            .execute(&mut writer)
            .await
            .expect_err("count holds a shared lock");
        assert!(blocked
            .as_database_error()
            .is_some_and(|cause| cause.code().as_deref() == Some("5")));
        sqlx::query("PRAGMA busy_timeout=4000")
            .execute(&mut writer)
            .await?;
        resume.send(())?;
        sqlx::query("COMMIT").execute(&mut writer).await?;
        Ok::<_, Box<dyn StdError + Send + Sync>>(())
    };
    let (first, inserted) = tokio::join!(page, insert);
    inserted?;
    let first = first?;
    assert_eq!(
        first
            .pagination()
            .ok_or("missing first page metadata")?
            .total,
        1
    );
    let mut decode = |bytes: &[u8]| Ok(serde_json::from_slice(bytes)?);
    assert_eq!(
        first
            .fields_at(0, &mut decode)
            .ok_or("missing original row")??
            .id,
        1
    );
    assert!(first.fields_at(1, &mut decode).is_none());
    let next = PointSnapshot::page(db.clone(), query(), &receiving).await?;
    assert_eq!(
        next.pagination().ok_or("missing next page metadata")?.total,
        2
    );
    assert_eq!(
        next.fields_at(0, &mut decode).ok_or("missing new row")??.id,
        2
    );
    assert_eq!(
        next.fields_at(1, &mut decode)
            .ok_or("missing retained row")??
            .id,
        1
    );
    assert!(next.fields_at(2, &mut decode).is_none());
    drop((first, next));
    db.close().await?;
    writer.close().await?;
    native.shutdown().await?;
    Ok(())
}
