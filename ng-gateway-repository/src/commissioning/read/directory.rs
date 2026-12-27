//! Use the installed file and SQLx's real SQLite VM to measure both views.
//! The statement must visit a bounded working set even when a plan says SEARCH.
use super::{directory, directory_statement, DraftPage, List};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{
    raw_sql, ConnectionTrait, DatabaseConnection, DatabaseTransaction, TransactionTrait,
};
use std::{
    error::Error,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};

type Outcome<T> = Result<T, Box<dyn Error>>;

#[derive(Default)]
struct Counter {
    active: AtomicBool,
    calls: AtomicUsize,
}

impl Counter {
    async fn attach(db: &DatabaseConnection) -> Outcome<Arc<Self>> {
        let mut connection = db.get_sqlite_connection_pool().acquire().await?;
        let mut guard = connection.lock_handle().await?;
        let meter = Arc::new(Self::default());
        let observed = Arc::clone(&meter);
        guard.set_progress_handler(1, move || {
            if observed.active.load(Ordering::Relaxed) {
                observed.calls.fetch_add(1, Ordering::Relaxed);
            }
            true
        });
        Ok(meter)
    }

    async fn inspect(
        &self,
        tx: &DatabaseTransaction,
        list: List,
        now: i64,
        label: &str,
    ) -> Outcome<DraftPage> {
        let mut statement = directory_statement(7, list, now)?;
        statement.sql.insert_str(0, "EXPLAIN QUERY PLAN ");
        let plan = tx
            .query_all_raw(statement)
            .await?
            .into_iter()
            .map(|row| row.try_get::<String>("", "detail"))
            .collect::<Result<Vec<_>, _>>()?;
        self.calls.store(0, Ordering::SeqCst);
        self.active.store(true, Ordering::SeqCst);
        let result = directory(tx, 7, list, now).await;
        self.active.store(false, Ordering::SeqCst);
        let steps = self.calls.load(Ordering::SeqCst);
        eprintln!("{label} {list:?} VM callbacks={steps} {plan:?}");
        assert!(
            steps > 0 && steps < 10_000,
            "walked historical or expired work: {steps} {plan:?}"
        );
        assert!(plan
            .iter()
            .any(|step| step.contains("commissioning_recent")));
        assert!(plan.iter().any(|step| step.contains("commissioning_open")));
        assert!(!plan.iter().any(|step| step == "SCAN commissioning_draft"));
        let page = result?;
        assert!(page
            .items
            .iter()
            .all(|entry| entry.name.as_deref() == Some("active")
                || entry.name.as_deref() == Some("publication")));
        Ok(page)
    }
}

async fn seed(tx: &DatabaseTransaction, kind: &str, first: i64, through: i64) -> Outcome<()> {
    let statement = raw_sql!(
        Sqlite,
        r#"
        WITH RECURSIVE entries(i) AS (
            VALUES({first}) UNION ALL SELECT i+1 FROM entries WHERE i<{through}
        )
        INSERT INTO commissioning_draft(
            draft_id,installation_id,owner,request_id,request_digest,protocol,revision,state,target,created_ms,expires_ms
        )
        SELECT printf('00000000-0000-4000-8000-%012d',i),b.installation_id,
               CASE WHEN {kind}='foreign' THEN 8 ELSE 7 END,
               printf('00000000-0000-4000-8100-%012d',i),zeroblob(32),
               CASE WHEN {kind}='hidden' OR ({kind}='mixed' AND i%2=0) THEN NULL ELSE 'iec104' END,
               1,CASE WHEN {kind} IN ('active','expired') THEN 'editing' ELSE 'published' END,
               json_object('channel',json_object('name', CASE WHEN {kind} IN ('mixed','visible') THEN 'publication' ELSE {kind} END)),
               1,CASE WHEN {kind}='expired' THEN 100 ELSE 1000 END
          FROM entries CROSS JOIN gateway_boot AS b
    "#
    );
    assert_eq!(
        tx.execute_raw(statement).await?.rows_affected(),
        u64::try_from(through - first + 1)?
    );
    Ok(())
}

/// Missing access paths are a catalogue violation, never an invitation
/// to scan durable history under the authenticated list transaction.
#[tokio::test]
async fn removing_either_directory_index_refuses_to_run_the_page() -> Outcome<()> {
    let fixture = InstalledSqlite::new().await?;
    let config = InstalledSqlite::config(fixture.path())?;
    let db = InstalledSqlite::fixture_connection(&config).await?;
    for ddl in [
        "DROP INDEX commissioning_recent",
        "DROP INDEX commissioning_open",
    ] {
        let tx = db.begin().await?;
        tx.execute_unprepared(ddl).await?;
        assert!(directory(&tx, 7, List::Recent, 100).await.is_err());
        assert!(directory(&tx, 7, List::Editable { before: None }, 100)
            .await
            .is_err());
        tx.rollback().await?;
    }
    db.close().await?;
    InstalledSqlite::initialize_at(fixture.path()).await?;
    Ok(())
}

#[tokio::test]
async fn neither_recent_nor_editable_visits_hidden_old_or_expired_entries() -> Outcome<()> {
    for case in ["hidden", "visible", "mixed", "expired", "foreign"] {
        let fixture = InstalledSqlite::new().await?;
        let cfg = InstalledSqlite::config(fixture.path())?;
        let db = InstalledSqlite::fixture_connection(&cfg).await?;
        let tx = db.begin().await?;
        seed(&tx, "active", 1, 35).await?;
        seed(&tx, case, 36, 50035).await?;
        tx.commit().await?;
        let meter = Counter::attach(&db).await?;
        for stats in [false, true] {
            let tx = db.begin().await?;
            if stats {
                tx.execute_unprepared("ANALYZE").await?;
            }
            let label = format!("{case} analyzed={stats}");
            let first = meter
                .inspect(&tx, List::Editable { before: None }, 100, &label)
                .await?;
            assert_eq!(first.items.len(), 32);
            assert_eq!(first.before, Some(4));
            assert!(first
                .items
                .iter()
                .all(|r| r.name.as_deref() == Some("active")));
            let next = meter
                .inspect(
                    &tx,
                    List::Editable {
                        before: first.before,
                    },
                    100,
                    &label,
                )
                .await?;
            assert_eq!(next.items.len(), 3);
            assert!(next.before.is_none());
            let recent = meter.inspect(&tx, List::Recent, 100, &label).await?;
            assert_eq!(recent.items.len(), 32);
            assert!(recent.before.is_none());
            let expected = if matches!(case, "visible" | "mixed") {
                "publication"
            } else {
                "active"
            };
            assert!(recent
                .items
                .iter()
                .all(|r| r.name.as_deref() == Some(expected)));
            let exact = meter
                .inspect(&tx, List::Editable { before: None }, 1000, &label)
                .await?;
            assert!(exact.items.is_empty());
            if case == "visible" && stats {
                // An installation can run ANALYZE before a long series of
                // direct edits. Its old statistics must not select a rowid scan.
                seed(&tx, "hidden", 50036, 100035).await?;
                let stale = meter
                    .inspect(&tx, List::Recent, 100, "visible-then-hidden stale stats")
                    .await?;
                assert_eq!(
                    stale.items.iter().map(|r| r.version).collect::<Vec<_>>(),
                    recent.items.iter().map(|r| r.version).collect::<Vec<_>>()
                );
                tx.execute_unprepared("ANALYZE").await?;
                let refreshed = meter
                    .inspect(&tx, List::Recent, 100, "visible-then-hidden fresh stats")
                    .await?;
                assert_eq!(refreshed.items[0].version, recent.items[0].version);
            }
            tx.commit().await?;
        }
        let mut connection = db.get_sqlite_connection_pool().acquire().await?;
        connection.lock_handle().await?.remove_progress_handler();
        drop(connection);
        db.close().await?;
    }
    Ok(())
}
