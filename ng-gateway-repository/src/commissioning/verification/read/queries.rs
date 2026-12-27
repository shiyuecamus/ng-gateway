//! The exact bound statements must seek the current window and read bodies only after admission.
use super::{destinations, observations, Member, Originals};
use ng_gateway_domain::{
    domain::commissioning::verification::{Query, Scope, Summary},
    ports::channel_activation::Attempt,
};
use ng_gateway_models::commissioning::VerificationState;
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseTransaction, Statement, TransactionTrait};
use std::error::Error;
use uuid::Uuid;

async fn plan(
    db: &DatabaseTransaction,
    mut statement: Statement,
) -> Result<Vec<String>, Box<dyn Error>> {
    statement.sql.insert_str(0, "EXPLAIN QUERY PLAN ");
    Ok(db
        .query_all_raw(statement)
        .await?
        .into_iter()
        .map(|row| row.try_get_by_index::<String>(3))
        .collect::<Result<Vec<_>, _>>()?)
}

#[tokio::test]
async fn proof_pages_seek_sparse_members_and_fetch_only_admitted_bodies(
) -> Result<(), Box<dyn Error>> {
    let fixture = InstalledSqlite::new().await?;
    let db = InstalledSqlite::fixture_connection(&InstalledSqlite::config(fixture.path())?).await?;
    let run_id = Uuid::new_v4().try_into()?;
    let summary = Summary {
        run_id,
        change_id: Uuid::new_v4().try_into()?,
        attempt: Attempt {
            boot_id: Uuid::new_v4(),
            channel_id: 3,
            revision: 2,
            number: 1,
        },
        predecessor: None,
        started_ms: 1000,
        deadline_ms: 5000,
        finished_ms: None,
        expected: 100000,
        observed: 73000,
        qualified: 70000,
        gaps: 0,
        state: VerificationState::Active,
        activated: true,
    };
    let members = [91001, 91999, 99999].map(|target_id| Member {
        target_id,
        device_id: 9,
        source_id: None,
        ordinal: None,
        business_key: format!("signal_{target_id}"),
        initial: None,
        good: None,
        subsequent: None,
        outputs: Vec::new(),
        more_outputs: false,
    });
    let tx = db.begin().await?;
    for app_id in [None, Some(12)] {
        let query = Query {
            run_id,
            after: 91000,
            limit: 64,
            point_id: None,
            app_id,
        };
        let scope = Scope {
            applications: vec![7, 12],
            points: Vec::new(),
        };
        let select = DatabaseBackend::Sqlite.build(&observations(&summary, &scope, &query)?);
        let outputs = DatabaseBackend::Sqlite.build(&destinations(&query, &members)?);
        // A prefetching worker must never materialize unadmitted BLOBs.
        for statement in [&select, &outputs] {
            assert!(!statement.sql.contains("\"fact\""));
            assert!(statement.sql.contains("content_bytes"));
        }
        let input_plan = plan(&tx, select).await?;
        let output_plan = plan(&tx, outputs).await?;
        eprintln!(
            "verification app={app_id:?} members={input_plan:?} destinations={output_plan:?}"
        );
        assert!(input_plan
            .iter()
            .any(|step| step.contains("SEARCH m USING") && step.contains("target_id>")));
        for alias in ["f", "q"] {
            assert!(input_plan
                .iter()
                .any(|step| step.contains(&format!("SEARCH {alias} USING"))
                    && step.contains("point_id=?")));
        }
        assert!(output_plan.iter().any(
            |step| step.contains("SEARCH verification_evidence") && step.contains("point_id=?")
        ));
        assert!(input_plan
            .iter()
            .chain(&output_plan)
            .all(|step| !step.contains("TEMP B-TREE")));
    }
    let body_plan = plan(&tx, Originals::statement(run_id, &[70003, 100027, 283006])?).await?;
    eprintln!("verification originals={body_plan:?}");
    assert!(body_plan
        .iter()
        .any(|step| step.contains("SEARCH e USING INTEGER PRIMARY KEY")));
    assert!(body_plan
        .iter()
        .all(|step| !step.starts_with("SCAN e ") && !step.contains("TEMP B-TREE")));
    tx.commit().await?;
    db.close().await?;
    Ok(())
}
