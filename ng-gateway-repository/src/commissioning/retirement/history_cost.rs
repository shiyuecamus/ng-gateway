//! Fixed historical populations, no active drafts. The negative control
//! preserves the earlier admission and cleanup query shapes on the same file.
use super::{Retirement, ABANDONED, EXPIRED_PREVIEW, HIDDEN};
use crate::{
    commissioning::{
        statement,
        storage::{Storage, CURRENT},
    },
    persistence::begin_writer,
};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{
    raw_sql, ConnectionTrait, DatabaseConnection, DatabaseTransaction, Statement, TransactionTrait,
};
use std::{
    error::Error,
    time::{Duration, Instant},
};

type Outcome<T> = Result<T, Box<dyn Error>>;

// Only the resident history table and empty preview projection have changed
// column names. The same four unindexed populations are enumerated.
const BEFORE: &str = "
    SELECT coalesce(sum(charged_bytes),0)
        + (SELECT coalesce(sum(length(CAST(proposal AS BLOB))),0) FROM commissioning_iec61850)
        + (SELECT coalesce(sum(length(CAST(impact AS BLOB))),0) FROM commissioning_preview)
        + (SELECT coalesce(sum(length(command)),0) FROM commissioning_edit)
        + coalesce((SELECT history FROM commissioning_storage WHERE singleton=1),0) AS used
    FROM commissioning_source";
const BEFORE_PRUNE: &str = r#"
        SELECT q.source_id,q.high,q.remaining,s.entries,s.retired,s.charged_bytes,
               length(CAST(s.label AS BLOB))+length(CAST(s.scope AS BLOB))+256 AS metadata
          FROM commissioning_prune AS q
          JOIN commissioning_source AS s ON s.source_id=q.source_id
          JOIN commissioning_draft AS d ON d.draft_id=s.draft_id
         WHERE d.state='published' AND s.sealed=1
           AND (s.asset_digest IS NOT NULL OR s.kind='revision')
         ORDER BY q.source_id LIMIT 1
"#;
const BEFORE_CLEAN:&str="
    SELECT s.source_id FROM commissioning_source s JOIN commissioning_draft d ON d.draft_id=s.draft_id
    WHERE d.state='closed' OR (d.state='editing' AND d.expires_ms<=?)
       OR (s.sealed=0 AND (? OR s.retired>0 OR s.draft_revision<>d.revision OR d.state<>'editing')) LIMIT 1";

async fn seed(db: &DatabaseConnection, start: i64, through: i64) -> Outcome<()> {
    let tx = db.begin().await?;
    let mut first = start;
    while first <= through {
        let last = (first + 499).min(through);
        let lower = format!("00000000-0000-4000-8000-{first:012}");
        let upper = format!("00000000-0000-4000-8000-{last:012}");
        let expected = u64::try_from(last - first + 1)?;
        let inserted=tx.execute_raw(raw_sql!(Sqlite,r#"
            WITH RECURSIVE ids(n) AS (SELECT {first} UNION ALL SELECT n+1 FROM ids WHERE n<{last})
            INSERT INTO commissioning_draft(draft_id,installation_id,owner,request_id,request_digest,
                protocol,revision,state,target,created_ms,expires_ms)
            SELECT printf('00000000-0000-4000-8000-%012d',n),installation_id,1,
                   printf('00000000-0000-4000-8000-%012d',n),zeroblob(32),'iec104',1,'published',json_object(),1,2
              FROM gateway_boot,ids
        "#)).await?;
        assert_eq!(inserted.rows_affected(), expected);
        let sources=tx.execute_raw(raw_sql!(Sqlite,r#"
            INSERT INTO commissioning_source(source_id,draft_id,draft_revision,sealed,kind,label,digest,scope,
                entries,charged_bytes,complete,gaps,created_ms)
            SELECT draft_id,draft_id,1,1,'manual','x',zeroblob(32),json_object(),1,512,1,0,1
              FROM commissioning_draft WHERE draft_id BETWEEN {lower} AND {upper}
        "#)).await?;
        assert_eq!(sources.rows_affected(), expected);
        let candidates=tx.execute_raw(raw_sql!(Sqlite,r#"
            INSERT INTO commissioning_candidate(source_id,ordinal,parent,native_id,purpose,bulk_read,label,descriptor)
            SELECT source_id,1,'s','k','point',1,'x',json_object('x',printf('%0112d',1))
              FROM commissioning_source WHERE source_id BETWEEN {lower} AND {upper}
        "#)).await?;
        assert_eq!(candidates.rows_affected(), expected);
        first = last + 1;
    }
    tx.commit().await?;
    Ok(())
}

fn original_clean() -> Statement {
    statement(BEFORE_CLEAN, [100_i64.into(), false.into()])
}

async fn plans(tx: &DatabaseTransaction) -> Outcome<()> {
    for (tag, mut input, required) in [
        (
            "prior-accounting",
            statement(BEFORE, []),
            "SCAN commissioning_source",
        ),
        ("prior-idle", original_clean(), "SCAN s"),
        ("prior-prune", statement(BEFORE_PRUNE, []), "commissioning_"),
        (
            "pending-prune",
            statement(crate::commissioning::prune::NEXT_JOB, []),
            "SEARCH s USING PRIMARY KEY",
        ),
        (
            "accounting",
            statement(CURRENT, []),
            "SEARCH commissioning_storage USING INTEGER PRIMARY KEY",
        ),
        (
            "closed-or-expired",
            statement(ABANDONED, [100_i64.into()]),
            "commissioning_expiry",
        ),
        (
            "hidden",
            statement(HIDDEN, [false.into()]),
            "commissioning_source_hidden",
        ),
        (
            "preview",
            statement(EXPIRED_PREVIEW, [100_i64.into()]),
            "commissioning_preview_deadline",
        ),
    ] {
        input.sql.insert_str(0, "EXPLAIN QUERY PLAN ");
        let program = tx
            .query_all_raw(input)
            .await?
            .into_iter()
            .map(|row| row.try_get_by_index::<String>(3))
            .collect::<Result<Vec<_>, _>>()?;
        eprintln!("storage-plan {tag}: {program:?}");
        assert!(program.iter().any(|s| s.contains(required)), "{tag}");
        if !tag.starts_with("prior-") {
            assert!(
                program.iter().all(|plan| !plan.contains("TEMP B-TREE")
                    && (!plan.starts_with("SCAN ")
                        || plan.contains("commissioning_source_hidden")
                        || (tag == "pending-prune" && plan == "SCAN q"))),
                "{tag}"
            );
        }
    }
    Ok(())
}

async fn duration(tx: &DatabaseTransaction, case: usize, count: i64) -> Outcome<Duration> {
    let at = Instant::now();
    match case {
        0 => {
            let used = tx
                .query_one_raw(statement(BEFORE, []))
                .await?
                .ok_or("prior accounting")?
                .try_get::<i64>("", "used")?;
            assert_eq!(used, 512 * count);
        }
        1 => assert_eq!(Storage::read(tx).await?.sources, 512 * count),
        2 => assert!(tx.query_one_raw(original_clean()).await?.is_none()),
        3 => assert!(!Retirement::Expired.page(tx, 256, 100).await?),
        _ => return Err("unknown probe".into()),
    }
    Ok(at.elapsed())
}

fn percentiles(tag: &str, count: i64, samples: &mut [Duration]) {
    samples.sort_unstable();
    assert_eq!(samples.len(), 20);
    eprintln!(
        "storage history={count} {tag} p50_us={:.3} p95_us={:.3}",
        samples[9].as_secs_f64() * 1e6,
        samples[18].as_secs_f64() * 1e6
    );
}

#[tokio::test]
async fn quota_and_idle_sweeps_do_not_walk_published_sources() -> Outcome<()> {
    let installed = InstalledSqlite::new().await?;
    let config = InstalledSqlite::config(installed.path())?;
    let db = InstalledSqlite::fixture_connection(&config).await?;
    let version = db
        .query_one_raw(raw_sql!(Sqlite, "SELECT sqlite_version() AS version"))
        .await?
        .ok_or("SQLite version")?
        .try_get::<String>("", "version")?;
    eprintln!("storage file SQLite {version}");
    let mut start = 1;
    for count in [1_i64, 1_000, 10_000, 50_000] {
        seed(&db, start, count).await?;
        start = count + 1;
        let tx = begin_writer(&db).await?;
        if count == 1 {
            plans(&tx).await?;
            let total=tx.query_one_raw(raw_sql!(Sqlite,
                "SELECT charge+(SELECT length(label)+length(scope)+256 FROM commissioning_source) AS bytes FROM commissioning_candidate"))
                .await?.ok_or("one real candidate")?.try_get::<i64>("","bytes")?;
            assert_eq!(total, 512);
        }
        let mut samples: [Vec<Duration>; 4] = std::array::from_fn(|_| Vec::new());
        for round in 0..23 {
            let order = if round % 2 == 0 {
                [0, 1, 2, 3]
            } else {
                [3, 2, 1, 0]
            };
            for item in order {
                let elapsed = duration(&tx, item, count).await?;
                if round >= 3 {
                    samples[item].push(elapsed);
                }
            }
        }
        tx.rollback().await?;
        for (tag, entries) in ["prior_usage", "meter", "prior_idle", "full_idle_page"]
            .into_iter()
            .zip(&mut samples)
        {
            percentiles(tag, count, entries);
        }
        let mut under_lock = Vec::new();
        for iteration in 0..23 {
            let writer = begin_writer(&db).await?;
            let at = Instant::now();
            Storage::reserve_source(&writer, 512, 512 * 1024 * 1024).await?;
            assert!(!Retirement::Expired.page(&writer, 256, 100).await?);
            writer.commit().await?;
            if iteration >= 3 {
                under_lock.push(at.elapsed());
            }
        }
        percentiles("meter_and_sweep_until_commit", count, &mut under_lock);
        let tx = begin_writer(&db).await?;
        let original = Storage::read(&tx).await?;
        tx.execute_unprepared(r#"
            INSERT INTO commissioning_draft(
                draft_id,installation_id,owner,request_id,request_digest,protocol,revision,state,target,created_ms,expires_ms)
            SELECT '00000000-0000-4000-8001-000000000000',installation_id,2,
                   '00000000-0000-4000-8001-000000000000',zeroblob(32),'iec104',1,'editing','{}',1,100 FROM gateway_boot;
            INSERT INTO commissioning_source(source_id,draft_id,draft_revision,sealed,kind,label,digest,scope,
                entries,charged_bytes,complete,gaps,created_ms)
            VALUES('00000000-0000-4000-8001-000000000000','00000000-0000-4000-8001-000000000000',1,1,'manual','x',zeroblob(32),'{}',0,259,1,0,1);
        "#).await?;
        assert!(!Retirement::Expired.page(&tx, 256, 99).await?);
        let at = Instant::now();
        assert!(Retirement::Expired.page(&tx, 256, 100).await?);
        assert!(Retirement::Expired.page(&tx, 256, 100).await?);
        assert!(!Retirement::Expired.page(&tx, 256, 100).await?);
        eprintln!(
            "storage history={count} retire_sparse_and_recheck_us={:.3}",
            at.elapsed().as_secs_f64() * 1e6
        );
        assert_eq!(Storage::read(&tx).await?, original);
        tx.commit().await?;
    }
    db.close().await?;
    Ok(())
}
