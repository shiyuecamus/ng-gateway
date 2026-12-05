//! Commit failure and sweep boundary controls with the real boot schema.

use super::{statement, AppAlarmSweepCursor, SqliteQuotaAlarms};
use crate::writer::SqliteWriter;
use ng_gateway_domain::{domain::resource_alarm::AppAlarmClock, error::NGError};
use ng_gateway_runtime::admission::{native::NativeJoinScope, ByteBudget};
use ng_gateway_storage::writer_identity;
use ng_gateway_test_support::sqlite::{database_cause, InstalledSqlite};
use sea_orm::{
    sqlx::{
        sqlite::{SqliteConnectOptions, SqlitePoolOptions},
        ConnectOptions,
    },
    ConnectionTrait, DatabaseConnection, DbErr, SqlErr, SqlxSqliteConnector,
};
use std::{error::Error as StdError, io::Error as IoError};
use tokio::runtime::Handle;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn StdError + Send + Sync>>;

async fn boot_database() -> TestResult<(
    InstalledSqlite,
    DatabaseConnection,
    NativeJoinScope,
    ByteBudget,
)> {
    let native_budget = ByteBudget::try_new(64 * 1024 * 1024)?;
    let native = NativeJoinScope::new(&Handle::current(), &native_budget, 2)?;
    let rows = ByteBudget::try_new(16 * 1024 * 1024)?;
    let installed = InstalledSqlite::new().await?;
    let options = SqliteConnectOptions::new()
        .filename(installed.path())
        .admitted_on(&native)
        .row_data_budget(&rows)
        .max_value_bytes(8 * 1024 * 1024)
        .max_result_rows(2048)
        .max_result_bytes(8 * 1024 * 1024)
        .foreign_keys(true)
        .disable_statement_logging();
    let pool = SqlitePoolOptions::new()
        .after_connect(|connection, _| Box::pin(writer_identity::install(connection)))
        .max_connections(1)
        .connect_with(options)
        .await?;
    let db = SqlxSqliteConnector::from_sqlx_sqlite_pool(pool);
    Ok((installed, db, native, rows))
}

async fn sample_ids(db: &DatabaseConnection) -> TestResult<Vec<i32>> {
    let samples = db
        .query_all_raw(statement(
            "SELECT app_id FROM quota_alarm_app_sample ORDER BY app_id",
            [],
        ))
        .await?;
    Ok(samples
        .iter()
        .map(|row| row.try_get("", "app_id"))
        .collect::<Result<Vec<_>, _>>()?)
}

fn clock(elapsed_ms: u64) -> AppAlarmClock {
    AppAlarmClock {
        id: Uuid::from_u128(17),
        elapsed_ms,
        persistence_unavailable: false,
    }
}

fn continuation(
    cursor: Option<AppAlarmSweepCursor>,
    after: i32,
    through: i32,
) -> TestResult<AppAlarmSweepCursor> {
    let cursor = cursor.ok_or_else(|| IoError::other("missing app sweep continuation"))?;
    assert_eq!((cursor.after_app, cursor.through_app), (after, through));
    Ok(cursor)
}

#[tokio::test]
async fn failed_page_commit_preserves_previous_pages_and_retries_the_same_sweep() -> TestResult {
    let (_installed, db, native, rows) = boot_database().await?;
    let alarms = SqliteQuotaAlarms::new(
        db.clone(),
        SqliteWriter::start(
            db.clone(),
            db.clone(),
            Default::default(),
            &ByteBudget::try_new(4 * 1024 * 1024)?,
        )?,
    );
    db.execute_raw(statement(
        "INSERT INTO plugin
             (id,name,plugin_type,version,boot_contract,sdk_version,size,path,checksum,metadata)
         VALUES (1,'alarm fixture','alarm_fixture','1.0.0','boot','0.0.0-boot',0,
                 'builtin://alarm_fixture','','{}')",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "WITH RECURSIVE ids(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM ids WHERE id<129)
         INSERT INTO app(id,plugin_id,name,config,retry_policy,queue_policy)
         SELECT id,1,'fixture-'||id,'{}','{}','{}' FROM ids",
        [],
    ))
    .await?;
    let cursor = continuation(
        alarms.observe_app_page(None, clock(1000), |_| None).await?,
        32,
        129,
    )?;
    assert_eq!(sample_ids(&db).await?, (1..=32).collect::<Vec<_>>());
    db.execute_raw(statement(
        "INSERT INTO app(id,plugin_id,name,config,retry_policy,queue_policy)
         VALUES (130,1,'late fixture','{}','{}','{}')",
        [],
    ))
    .await?;

    for sql in [
        "CREATE TABLE fixture_commit_parent (id INTEGER PRIMARY KEY)",
        "CREATE TABLE fixture_commit_child (
             app_id INTEGER PRIMARY KEY,
             missing_parent INTEGER REFERENCES fixture_commit_parent(id) DEFERRABLE INITIALLY DEFERRED
         )",
        "CREATE TRIGGER fixture_reject_page_commit AFTER INSERT ON quota_alarm_app_sample
         WHEN NEW.app_id=48 BEGIN INSERT INTO fixture_commit_child VALUES (48,1); END",
    ] {
        db.execute_raw(statement(sql, [])).await?;
    }
    let failed = alarms
        .observe_app_page(Some(cursor), clock(1100), |_| None)
        .await;
    assert!(matches!(
        failed,
        Err(NGError::StorageError(ref error))
            if matches!(database_cause(error).and_then(DbErr::sql_err), Some(SqlErr::ForeignKeyConstraintViolation(_)))
    ));
    assert_eq!(sample_ids(&db).await?, (1..=32).collect::<Vec<_>>());
    let marker = db
        .query_one_raw(statement(
            "SELECT count(*) AS rows FROM fixture_commit_child",
            [],
        ))
        .await?
        .ok_or_else(|| IoError::other("missing fixture commit marker count"))?;
    assert_eq!(marker.try_get::<i64>("", "rows")?, 0);
    drop(marker);
    db.execute_raw(statement("DROP TRIGGER fixture_reject_page_commit", []))
        .await?;
    let mut next = alarms
        .observe_app_page(Some(cursor), clock(1200), |_| None)
        .await?;
    continuation(next, 64, 129)?;
    assert_eq!(sample_ids(&db).await?, (1..=64).collect::<Vec<_>>());
    for expected in [96, 128] {
        let cursor = continuation(next, expected - 32, 129)?;
        next = alarms
            .observe_app_page(Some(cursor), clock(1230 + u64::try_from(expected)?), |_| {
                None
            })
            .await?;
    }
    let tail = continuation(next, 128, 129)?;
    let wrapped = alarms
        .observe_app_page(Some(tail), clock(1400), |_| None)
        .await?;
    assert!(wrapped.is_none());
    assert_eq!(sample_ids(&db).await?, (1..=129).collect::<Vec<_>>());
    continuation(
        alarms.observe_app_page(None, clock(2000), |_| None).await?,
        32,
        130,
    )?;

    let database = db.close().await;
    let joined = native.shutdown().await;
    database?;
    joined?;
    assert_eq!(rows.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}
