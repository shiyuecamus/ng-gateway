//! Check the exact query sent by the repository, including the generated bind order.

use super::Candidates;
use ng_gateway_domain::domain::commissioning::candidate::CandidateFilter;
use ng_gateway_models::commissioning::EntryKind;
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{ConnectionTrait, DatabaseBackend, TransactionTrait};
use std::error::Error;
use uuid::Uuid;

#[tokio::test]
async fn generated_range_seeks_and_combined_binding_values_have_distinct_meanings(
) -> Result<(), Box<dyn Error>> {
    let fixture = InstalledSqlite::new().await?;
    let db = InstalledSqlite::fixture_connection(&InstalledSqlite::config(fixture.path())?).await?;
    db.execute_unprepared(r#"
        INSERT INTO commissioning_draft
            (draft_id,installation_id,owner,request_id,request_digest,protocol,revision,state,target,created_ms,expires_ms)
        SELECT '00000000-0000-4000-8000-000000000001',installation_id,1,'00000000-0000-4000-8000-000000000001',
            zeroblob(32),'iec104',1,'editing',json_object(),1,9000000000000 FROM gateway_boot;
        INSERT INTO commissioning_source
            (source_id,draft_id,draft_revision,sealed,kind,label,digest,scope,entries,charged_bytes,complete,gaps,created_ms)
        SELECT '00000000-0000-4000-8000-000000000002',draft_id,1,1,'manual','test',zeroblob(32),'{}',100000,1024,1,0,1
          FROM commissioning_draft;
        WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<100000)
        INSERT INTO commissioning_candidate(source_id,ordinal,parent,native_id,purpose,bulk_read,label,descriptor)
        SELECT '00000000-0000-4000-8000-000000000002',n,'station A',cast(n AS TEXT),'point',1,'Signal_%',json_object('ordinal',n)
          FROM ids;
    "#).await?;
    let mut scope = Candidates::new(
        Uuid::parse_str("00000000-0000-4000-8000-000000000001")?,
        Uuid::parse_str("00000000-0000-4000-8000-000000000002")?,
    );
    let mut filtered = scope.clone();
    filtered.filter(&CandidateFilter {
        parent: Some("station A".into()),
        search: Some("nAL_%".into()),
        purpose: Some(EntryKind::Point),
        ..Default::default()
    })?;
    filtered.telemetry();
    filtered.exclude(&[88_002, 88_004])?;
    filtered.include(&[88_001, 88_002, 88_003, 88_004, 89_000])?;
    let tx = db.begin().await?;
    for (name, query) in [("directory", scope.clone()), ("filtered", filtered.clone())] {
        let mut sql = DatabaseBackend::Sqlite.build(&query.page(88_000, 65));
        sql.sql.insert_str(0, "EXPLAIN QUERY PLAN ");
        let plan = tx
            .query_all_raw(sql)
            .await?
            .into_iter()
            .map(|row| row.try_get_by_index::<String>(3))
            .collect::<Result<Vec<_>, _>>()?;
        eprintln!("{name} actual plan {plan:?}");
        assert!(plan.iter().any(|step| step.contains("SEARCH c USING")
            && step.contains("source_id=?")
            && step.contains("ordinal")));
        assert!(!plan
            .iter()
            .any(|step| step.starts_with("SCAN c ") || step.contains("TEMP B-TREE")));
    }
    assert_eq!(
        filtered.matching(&tx, 88_000, 88_004).await?,
        [88_001, 88_003]
    );
    scope.include(&[88_002, 88_004])?;
    assert_eq!(scope.matching(&tx, 88_000, 88_004).await?, [88_002, 88_004]);
    tx.commit().await?;
    db.close().await?;
    Ok(())
}
