//! Independent checks of the real SQLite directory shape and connection retirement.

use futures_util::TryStreamExt;
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, Statement,
    StreamTrait, TransactionTrait,
};
use std::{
    error::Error,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::time::timeout;

const SOURCE: &str = "2f5d592a-6d21-423e-9d13-cf518d5ea68a";
const DRAFT: &str = "361bd162-6546-4c0b-bc62-0c78e2ceff8e";
const QUOTA: usize = 256 * 1024;
const SCOPE:&str="FROM commissioning_candidate c
    JOIN commissioning_source s ON s.source_id=c.source_id
    LEFT JOIN commissioning_intent i ON i.draft_id=s.draft_id AND i.source_id=c.source_id AND i.block=(c.ordinal-1)/512
    WHERE s.draft_id=? AND s.sealed=1 AND c.source_id=? AND c.ordinal>? ORDER BY c.ordinal LIMIT 65";
const FIELDS: &str = "CASE WHEN (c.ordinal-1)%512>=i.first_slot THEN
    i.choices ->> (NULLIF(i.positions ->> (((c.ordinal-1)%512)-i.first_slot),0)-1) END";

fn select(columns: &str, after: i64) -> Statement {
    Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        format!("SELECT {columns} {SCOPE}"),
        [DRAFT.into(), SOURCE.into(), after.into()],
    )
}

async fn seed(db: &DatabaseConnection) -> Result<(), Box<dyn Error>> {
    db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "INSERT INTO commissioning_draft(draft_id,installation_id,owner,request_id,request_digest,protocol,revision,state,target,created_ms,expires_ms)
        SELECT ?,installation_id,1,?,zeroblob(32),'iec104',1,'editing','{}',1,9000000000000 FROM gateway_boot",
        [DRAFT.into(),DRAFT.into()])).await?;
    db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "INSERT INTO commissioning_source(source_id,draft_id,draft_revision,sealed,kind,label,digest,scope,entries,charged_bytes,complete,gaps,created_ms)
        VALUES(?,?,1,1,'manual','test',zeroblob(32),'{}',100000,1024,1,0,1)",
        [SOURCE.into(),DRAFT.into()])).await?;
    db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<100000)
        INSERT INTO commissioning_candidate(source_id,ordinal,parent,native_id,purpose,bulk_read,label,descriptor)
        SELECT ?,n,'1',cast(n AS TEXT),'point',1,'x',json_object('value',hex(zeroblob(CASE WHEN n>99900 THEN 30000 ELSE 128 END))) FROM ids",
        [SOURCE.into()])).await?;
    Ok(())
}

type Records = Vec<(i64, String, Option<String>)>;

async fn stream(tx: &DatabaseTransaction, after: i64) -> Result<Records, Box<dyn Error>> {
    let mut rows = tx
        .stream_raw(select(
            &format!("c.ordinal,c.descriptor,{FIELDS} AS choice"),
            after,
        ))
        .await?;
    let mut left = QUOTA;
    let mut result = Vec::new();
    while let Some(row) = rows.try_next().await? {
        let item: String = row.try_get_by_index(1)?;
        let choice: Option<String> = row.try_get_by_index(2)?;
        let needed = item.len() + choice.as_ref().map_or(0, String::len) + 96;
        if needed > left || result.len() >= 64 {
            break;
        }
        left -= needed;
        result.push((row.try_get_by_index(0)?, item, choice));
    }
    Ok(result)
}

async fn measured_page(tx: &DatabaseTransaction, after: i64) -> Result<Records, Box<dyn Error>> {
    let records=tx.query_all_raw(select(&format!("c.ordinal,length(CAST(c.descriptor AS BLOB))+coalesce(length(CAST({FIELDS} AS BLOB)),0)+96"),after)).await?;
    let mut left = QUOTA;
    let mut ordinals = Vec::<i64>::new();
    for row in records {
        let needed = usize::try_from(row.try_get_by_index::<i64>(1)?)?;
        if needed > left || ordinals.len() >= 64 {
            break;
        }
        left -= needed;
        ordinals.push(row.try_get_by_index(0)?);
    }
    let values=tx.query_all_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        format!("SELECT c.ordinal,c.descriptor,{FIELDS} AS choice FROM commissioning_candidate c LEFT JOIN commissioning_intent i
            ON i.draft_id=? AND i.source_id=c.source_id AND i.block=(c.ordinal-1)/512
            WHERE c.source_id=? AND c.ordinal IN (SELECT value FROM json_each(?)) ORDER BY c.ordinal"),
        [DRAFT.into(), SOURCE.into(),serde_json::to_string(&ordinals)?.into()])).await?;
    let mut result = Vec::new();
    for row in values {
        result.push((
            row.try_get_by_index(0)?,
            row.try_get_by_index(1)?,
            row.try_get_by_index(2)?,
        ));
    }
    Ok(result)
}

#[tokio::test]
async fn keyset_pages_preserve_order_and_budgets_and_release_the_last_connection(
) -> Result<(), Box<dyn Error>> {
    let fixture = InstalledSqlite::new().await?;
    let config = InstalledSqlite::config(fixture.path())?;
    let setup = InstalledSqlite::fixture_connection(&config).await?;
    seed(&setup).await?;
    let (repo, reader) = InstalledSqlite::open_at_with_reader_pool(fixture.path()).await?;
    let mut plan = select(&format!("c.ordinal,c.descriptor,{FIELDS}"), 99900);
    plan.sql.insert_str(0, "EXPLAIN QUERY PLAN ");
    let plan = reader
        .query_all_raw(plan)
        .await?
        .into_iter()
        .map(|row| row.try_get_by_index::<String>(3))
        .collect::<Result<Vec<_>, _>>()?;
    eprintln!("commissioning directory plan {plan:?}");
    assert!(plan
        .iter()
        .any(|s| s.contains("SEARCH c USING PRIMARY KEY") && s.contains("ordinal>")));
    assert!(!plan
        .iter()
        .any(|s| s.contains("TEMP B-TREE") || s.starts_with("SCAN c")));
    for after in [0, 88_000, 99_900] {
        let mut streamed = Vec::new();
        let mut measured = Vec::new();
        for round in 0..22 {
            let mut prior = None;
            for use_stream in [round % 2 == 0, round % 2 != 0] {
                let start = Instant::now();
                let tx = reader.begin().await?;
                let rows = if use_stream {
                    stream(&tx, after).await?
                } else {
                    measured_page(&tx, after).await?
                };
                tx.commit().await?;
                let elapsed = start.elapsed();
                assert_eq!(rows.len(), if after == 99_900 { 4 } else { 64 });
                assert!(rows
                    .iter()
                    .enumerate()
                    .all(|(n, row)| row.0 == after + 1 + n as i64));
                if let Some(first) = prior {
                    assert_eq!(rows, first);
                }
                prior = Some(rows);
                if round > 1 {
                    if use_stream {
                        streamed.push(elapsed);
                    } else {
                        measured.push(elapsed);
                    }
                }
            }
        }
        streamed.sort_unstable();
        measured.sort_unstable();
        eprintln!(
            "after={after} read transaction stream p50/p95 {:?}/{:?}, sizes then data {:?}/{:?}",
            streamed[9], streamed[18], measured[9], measured[18]
        );
    }
    // This setup has a single real reader. An abandoned stream must release the
    // transaction so a waiting writer can commit and that exact pool can read again.
    let tx = reader.begin().await?;
    let mut held = tx
        .stream_raw(select("c.ordinal,c.descriptor", 99_900))
        .await?;
    assert!(held.try_next().await?.is_some());
    {
        let blocked = setup.execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "UPDATE commissioning_draft SET revision=2 WHERE revision=1",
        ));
        tokio::pin!(blocked);
        assert!(timeout(Duration::from_millis(30), &mut blocked)
            .await
            .is_err());
        drop(held);
        drop(tx);
        let (written, observed) = timeout(Duration::from_secs(3), async {
            tokio::join!(
                blocked,
                reader.query_one_raw(Statement::from_string(DatabaseBackend::Sqlite, "SELECT 1"))
            )
        })
        .await?;
        assert_eq!(written?.rows_affected(), 1);
        assert!(observed?.is_some());
    }
    drop(reader);
    setup.close().await?;
    repo.close().await?;
    Ok(())
}

/// Keep the affected set constant while the rest of the installed catalogue grows.
async fn populate_feedback(
    db: &DatabaseConnection,
    width: i32,
    through: i32,
) -> Result<(), Box<dyn Error>> {
    let prior = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT coalesce(max(target_id),0) AS n FROM feedback_definition",
        ))
        .await?
        .ok_or("missing feedback count")?
        .try_get::<i32>("", "n")?;
    let first = prior + 1;
    let batch = db.begin().await?;
    for sql in [
        "WITH RECURSIVE seq(n) AS (VALUES (?1) UNION ALL SELECT n+1 FROM seq WHERE n<?2)
        INSERT INTO device(id,channel_id,device_name,device_type) SELECT 1+(n-1)/?3,1,'device-'||(1+(n-1)/?3),'meter' FROM seq WHERE (n-1)%?3=0",
        "WITH RECURSIVE seq(n) AS (VALUES (?1) UNION ALL SELECT n+1 FROM seq WHERE n<?2)
        INSERT INTO point(id,device_id,name,key,access_mode,driver_config) SELECT n,1+(n-1)/?3,'Value','p'||n,2,'{}' FROM seq",
        "WITH RECURSIVE seq(n) AS (VALUES (?1) UNION ALL SELECT n+1 FROM seq WHERE n<?2)
        INSERT INTO action(id,device_id,name,command,inputs,target) SELECT n,1+(n-1)/?3,'action-'||n,'action-'||n,'[]','{}' FROM seq",
        "WITH RECURSIVE seq(n) AS (VALUES (?1) UNION ALL SELECT n+1 FROM seq WHERE n<?2)
        INSERT INTO feedback_definition(device_id,target_kind,target_id,point_id,condition)
        SELECT 1+(n-1)/?3,'point',n,n,'{}' FROM seq",
    ] {
        batch.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,sql,[first.into(),through.into(),width.into()])).await?;
    }
    batch.commit().await?;
    Ok(())
}

async fn instructions(db: &DatabaseConnection, sql: &'static str) -> Result<u64, Box<dyn Error>> {
    db.execute_unprepared("BEGIN IMMEDIATE").await?;
    let calls = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&calls);
    {
        let mut connection = db.get_sqlite_connection_pool().acquire().await?;
        connection
            .lock_handle()
            .await?
            .set_progress_handler(1, move || {
                count.fetch_add(1, Ordering::Relaxed);
                true
            });
    }
    let changes = db.execute_unprepared(sql).await;
    {
        let mut connection = db.get_sqlite_connection_pool().acquire().await?;
        connection.lock_handle().await?.remove_progress_handler();
    }
    assert_eq!(changes?.rows_affected(), 100);
    let rows = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT target_id,point_id FROM feedback_definition WHERE stale=1 ORDER BY target_id",
        ))
        .await?;
    assert_eq!(rows.len(), 100);
    for (expected, row) in (1..=100).zip(rows) {
        assert_eq!(row.try_get::<i32>("", "target_id")?, expected);
        assert_eq!(row.try_get::<i32>("", "point_id")?, expected);
    }
    db.execute_unprepared("ROLLBACK").await?;
    let steps = calls.load(Ordering::Relaxed);
    assert!(steps > 0);
    Ok(steps)
}

#[tokio::test]
async fn feedback_target_work_is_independent_of_unrelated_devices() -> Result<(), Box<dyn Error>> {
    for width in [5, 100] {
        for stats in ["absent", "fresh", "stale"] {
            let fixture = InstalledSqlite::new().await?;
            let config = InstalledSqlite::config(fixture.path())?;
            let db = InstalledSqlite::fixture_connection(&config).await?;
            let mut first = None;
            for total in [1100, 5100, 20100] {
                populate_feedback(&db, width, total).await?;
                if stats == "fresh" || (stats == "stale" && first.is_none()) {
                    db.execute_unprepared("ANALYZE").await?;
                }
                for (sql,expected) in [
                    ("EXPLAIN QUERY PLAN UPDATE feedback_definition SET stale=1 WHERE device_id=2 AND target_kind='point' AND target_id=7 AND stale=0","PRIMARY KEY"),
                    ("EXPLAIN QUERY PLAN UPDATE feedback_definition SET stale=1 WHERE point_id=7 AND stale=0","feedback_sources")
                ] {
                    let rows = db.query_all_raw(Statement::from_string(DatabaseBackend::Sqlite,sql)).await?;
                    let detail = rows.iter().map(|r|r.try_get_by_index::<String>(3)).collect::<Result<Vec<_>,_>>()?;
                    assert!(detail.iter().any(|s|s.contains("SEARCH") && s.contains(expected)),"{detail:?}");
                    assert!(!detail.iter().any(|s|s.contains("SCAN feedback_definition")),"{detail:?}");
                }
                let steps =
                    instructions(&db, "UPDATE point SET unit='kW' WHERE id BETWEEN 1 AND 100")
                        .await?;
                let reference = first.get_or_insert(steps);
                assert!(
                    steps <= 2 * *reference,
                    "{width}/{stats}/{total}: {steps} against {reference}"
                );
            }
            db.close().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn feedback_rebinds_follow_the_target_and_keep_stale_sources_blocked(
) -> Result<(), Box<dyn Error>> {
    let fixture = InstalledSqlite::new().await?;
    let config = InstalledSqlite::config(fixture.path())?;
    let db = InstalledSqlite::fixture_connection(&config).await?;
    populate_feedback(&db, 5, 10).await?;
    for sql in [
        "INSERT INTO feedback_definition VALUES(2,'point',1,9,'{}',0)",
        "INSERT INTO feedback_definition VALUES(1,'action',1,9,'{}',0)",
        "UPDATE point SET key='p1' WHERE id=2",
    ] {
        assert!(db.execute_unprepared(sql).await.is_err());
    }
    db.execute_unprepared(
        "INSERT INTO feedback_definition VALUES(1,'action',1,2,'{}',0),(1,'point',1,2,'{}',0)",
    )
    .await?;
    db.execute_unprepared(
        "UPDATE point SET name='A' WHERE id=1; UPDATE point SET name='B' WHERE id=2;
        UPDATE point SET name=CASE id WHEN 1 THEN 'B' ELSE 'A' END WHERE id IN (1,2)",
    )
    .await?;
    let count = async |sql: &'static str| {
        db.query_one_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
            .await?
            .ok_or("missing count")?
            .try_get_by_index::<i64>(0)
            .map_err(Into::<Box<dyn Error>>::into)
    };
    assert_eq!(
        count("SELECT count(*) FROM feedback_definition WHERE stale=1").await?,
        0
    );
    db.execute_unprepared(
        "UPDATE point SET device_id=2 WHERE id=1; UPDATE action SET device_id=2 WHERE id=1",
    )
    .await?;
    assert_eq!(count("SELECT count(*) FROM feedback_definition WHERE device_id=2 AND target_id=1 AND stale=1").await?,3);
    assert!(db
        .execute_unprepared(
            "UPDATE feedback_definition SET stale=0 WHERE device_id=2 AND point_id=2"
        )
        .await
        .is_err());
    db.execute_unprepared("DELETE FROM point WHERE id=2")
        .await?;
    assert_eq!(
        count("SELECT count(*) FROM feedback_definition WHERE point_id=2 AND stale=1").await?,
        2
    );
    db.execute_unprepared("DELETE FROM action WHERE id=1; DELETE FROM point WHERE id=1")
        .await?;
    assert_eq!(
        count("SELECT count(*) FROM feedback_definition WHERE target_id=1").await?,
        0
    );
    db.close().await?;
    Ok(())
}
