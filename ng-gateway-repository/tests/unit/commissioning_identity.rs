//! The publication proof runs both in a read snapshot and under the writer.
//! Exercise the actual installed SQLite file and the exact production SELECT.
use super::SELECTED;
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use std::{
    error::Error,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

const DRAFT: &str = "00000000-0000-4000-8000-000000000001";

async fn measure(
    db: &DatabaseConnection,
    sql: &str,
) -> Result<(Vec<(i32, bool)>, u64), Box<dyn Error>> {
    let calls = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&calls);
    let pool = db.get_sqlite_connection_pool();
    {
        let mut connection = pool.acquire().await?;
        connection
            .lock_handle()
            .await?
            .set_progress_handler(1, move || {
                count.fetch_add(1, Ordering::Relaxed);
                true
            });
    }
    let results = db
        .query_all_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            sql,
            [DRAFT.into(), "".into(), 0.into(), 0.into(), 512.into()],
        ))
        .await;
    {
        let mut connection = pool.acquire().await?;
        connection.lock_handle().await?.remove_progress_handler();
    }
    let mut rows = Vec::new();
    for row in results? {
        rows.push((row.try_get("", "ordinal")?, row.try_get("", "observed")?));
    }
    Ok((rows, calls.load(Ordering::Relaxed)))
}

#[tokio::test]
async fn observed_proof_seeks_by_native_identity_for_an_entire_source() -> Result<(), Box<dyn Error>>
{
    let fixture = InstalledSqlite::new().await?;
    let db = InstalledSqlite::fixture_connection(&InstalledSqlite::config(fixture.path())?).await?;
    db.execute_unprepared(r#"
        INSERT INTO commissioning_draft
            (draft_id,installation_id,owner,request_id,request_digest,protocol,revision,state,target,created_ms,expires_ms)
        SELECT '00000000-0000-4000-8000-000000000001',installation_id,1,'00000000-0000-4000-8000-000000000001',
            zeroblob(32),'iec104',1,'editing',json_object(),1,9000000000000 FROM gateway_boot;
        INSERT INTO commissioning_source
            (source_id,draft_id,draft_revision,sealed,kind,label,digest,scope,entries,charged_bytes,complete,gaps,created_ms)
        SELECT '00000000-0000-4000-8000-000000000002',draft_id,1,1,'observation','test',zeroblob(32),'{}',100000,1024,1,0,1
          FROM commissioning_draft;
        INSERT INTO commissioning_intent(draft_id,source_id,block,selected,first_slot,positions,choices)
        SELECT draft_id,source_id,0,4,0,'[1,1,1,1]','[{}]' FROM commissioning_source;
    "#).await?;
    let mut previous = 0;
    let mut first = None;
    let mut expected = Vec::new();
    for n in 1..=4 {
        expected.push((n, n == 2));
    }
    for total in [1_000, 100_000] {
        db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "WITH RECURSIVE ids(n) AS (SELECT ? UNION ALL SELECT n+1 FROM ids WHERE n<?)
             INSERT INTO commissioning_candidate(source_id,ordinal,parent,native_id,purpose,bulk_read,label,descriptor)
             SELECT '00000000-0000-4000-8000-000000000002',n,'station',CAST(n AS TEXT),'point',1,'Label',
                    json_object('sample',json_object('value_present',CAST(n=2 AS INTEGER))) FROM ids",
            [(previous+1_i32).into(),total.into()])).await?;
        previous = total;
        let baseline = SELECTED.replace(" INDEXED BY commissioning_identity", "");
        let (old, original) = measure(&db, &baseline).await?;
        let (rows, optimized) = measure(&db, SELECTED).await?;
        assert_eq!(old, expected);
        assert_eq!(rows, expected);
        let plan = db
            .query_all_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                format!("EXPLAIN QUERY PLAN {SELECTED}"),
                [DRAFT.into(), "".into(), 0.into(), 0.into(), 512.into()],
            ))
            .await?;
        let details = plan
            .iter()
            .map(|row| row.try_get::<String>("", "detail"))
            .collect::<Result<Vec<_>, _>>()?;
        let seek = details
            .iter()
            .find(|d| d.contains("SEARCH seen "))
            .ok_or("missing observation seek")?;
        assert!(seek.contains("source_id=? AND native_id=? AND purpose=?"));
        assert!(original > 0 && optimized > 0);
        if let Some(before) = first {
            assert!(optimized <= before * 2);
        } else {
            first = Some(optimized);
        }
    }
    db.close().await?;
    Ok(())
}
