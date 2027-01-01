//! Independent fixtures for set-based grant replacement on the installed DDL.
use super::{Grant, GrantPlan};
use crate::{
    commissioning::publication::effects::Effects,
    persistence::{access::Dependencies, topology::Batch},
    writer::fingerprint::Transcript,
};
use ng_gateway_domain::{
    domain::{
        commissioning::publication::Recipient,
        control::feedback::{Binding, Expected, Rule},
    },
    error::storage::StorageError,
};
use ng_gateway_models::{
    commissioning::EntryKind, sample::FeedbackBasis, value::data_type::DataType,
};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement, TransactionTrait};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    mem,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

async fn count(db: &DatabaseConnection, table: &str) -> Result<i64, Box<dyn Error>> {
    Ok(db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            format!("SELECT COUNT(*) AS n FROM {table}"),
        ))
        .await?
        .ok_or("missing cardinality")?
        .try_get("", "n")?)
}

fn requests(count: i32, replace: bool, application: bool) -> Vec<Grant> {
    (1..=count)
        .map(|id| Grant {
            device: 1,
            kind: EntryKind::Point,
            id,
            replace,
            applications: if application { vec![1] } else { vec![] },
            rules: vec![],
            feedback: if application {
                vec![Binding {
                    point_id: id.try_into().expect("positive generated feedback point"),
                    data_type: DataType::Boolean,
                    rule: Rule {
                        point_key: format!("k{id}"),
                        expected: Expected::Written,
                        basis: FeedbackBasis::SourceGood,
                        tolerance: None,
                        require_change: true,
                        stable_ms: 1,
                        timeout_ms: 1000,
                    },
                }]
            } else {
                vec![]
            },
        })
        .collect()
}

#[tokio::test]
async fn grants_only_delete_replacements_and_late_revision_mismatch_rolls_back(
) -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let (repo, mut db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    for sql in [
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1','boot','0.0.0-boot',2,1,1,'/test','00','{}')",
        "INSERT INTO channel(id,name,driver_id,connection_policy,driver_config) VALUES(1,'line',1,'{}','{}')",
        "INSERT INTO device(id,channel_id,device_name,device_type) VALUES(1,1,'station','rtu')",
        "INSERT INTO plugin(id,name,plugin_type,version,boot_contract,sdk_version,size,path,checksum,metadata) VALUES(1,'recipient','recipient','1.0.0','boot','0.0.0-boot',0,'builtin://test','','{}')",
        "INSERT INTO app(id,plugin_id,name,config,retry_policy,queue_policy) VALUES(1,1,'test','{}','{}','{}')",
        "WITH RECURSIVE x(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM x WHERE n<1000) INSERT INTO point(id,device_id,key,name,access_mode,driver_config) SELECT n,1,'k'||n,'Label',2,'{}' FROM x",
    ] {db.execute_unprepared(sql).await?;}
    let mut effects = Effects::default();
    effects.recipients.insert(
        1,
        Recipient {
            id: 1,
            name: "test".into(),
            plugin: "fixture".into(),
            revision: 1,
            applied: None,
            enabled: true,
            all_devices: true,
        },
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let deletes = Arc::new(AtomicUsize::new(0));
    let observed = (Arc::clone(&calls), Arc::clone(&deletes));
    db.set_metric_callback(move |info| {
        let sql = &info.statement.sql;
        if sql.starts_with("DELETE FROM") {
            observed.1.fetch_add(1, Ordering::Relaxed);
        }
        if sql.starts_with("DELETE FROM")
            || sql.starts_with("WITH approved")
            || sql.starts_with("INSERT INTO feedback_definition")
        {
            observed.0.fetch_add(1, Ordering::Relaxed);
        }
    });
    let budget = ByteBudget::try_new(64 * 1024 * 1024)?;
    for (replace, admit, revision, expected) in [
        (false, true, 1, 1000),
        (true, true, 2, 1000),
        (true, false, 1, 0),
    ] {
        let mut credit = ByteLease::new(budget.clone());
        effects.recipients.get_mut(&1).ok_or("recipient")?.revision = revision;
        let plan = GrantPlan::prepare(requests(1000, replace, admit), &effects, &mut credit)?;
        let tx = db.begin().await?;
        let page = Batch::new(&tx, 4 * 1024 * 1024, 5000).await?;
        let result = plan.install(&page, 1, &[1; 32]).await;
        if revision == 2 {
            assert!(result.is_err());
            tx.rollback().await?;
        } else {
            result?;
            tx.commit().await?;
        }
        let sql = calls.swap(0, Ordering::Relaxed);
        let removed = deletes.swap(0, Ordering::Relaxed);
        assert!(sql > 0 && sql < 32);
        if replace {
            assert!(removed > 0 && removed < 16);
        } else {
            assert_eq!(removed, 0);
        }
        assert_eq!(count(&db, "control_exposure").await?, expected);
        assert_eq!(count(&db, "feedback_definition").await?, expected);
    }
    db.close().await?;
    repo.close().await?;
    Ok(())
}

/// A valid grant set may exceed a connection's per-statement row or byte
/// ceiling. Read the active grants and re-review both control directions.
#[tokio::test]
async fn grant_projection_and_second_review_cross_statement_limits() -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let config = InstalledSqlite::config(installed.path())?;
    let db = InstalledSqlite::fixture_connection(&config).await?;
    for sql in [
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1','boot','0.0.0-boot',2,1,1,'/test','00','{}')",
        "INSERT INTO channel(id,name,driver_id,connection_policy,driver_config) VALUES(1,'line',1,'{}','{}')",
        "INSERT INTO device(id,channel_id,device_name,device_type) VALUES(1,1,'station','rtu')",
        "INSERT INTO plugin(id,name,plugin_type,version,boot_contract,sdk_version,size,path,checksum,metadata) VALUES(1,'recipient','recipient','1.0.0','boot','0.0.0-boot',0,'builtin://test','','{}')",
        "INSERT INTO app(id,plugin_id,name,config,retry_policy,queue_policy) VALUES(1,1,'test','{}','{}','{}')",
        "WITH RECURSIVE x(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM x WHERE n<1001) INSERT INTO point(id,device_id,key,name,access_mode,driver_config) SELECT n,1,'k'||n,'Label',2,'{}' FROM x",
    ] {db.execute_unprepared(sql).await?;}

    for sql in [
        "INSERT INTO channel_configuration(channel_id,desired_revision,applied_revision,state) VALUES(1,1,1,'active')",
        "INSERT INTO app_sub(app_id,all_devices) VALUES(1,1)",
        "INSERT INTO control_exposure(device_id,target_kind,target_id,application_id,app_revision,revision,binding_digest)
         SELECT 1,'point',id,1,1,1,zeroblob(32) FROM point",
        "INSERT INTO feedback_definition(device_id,target_kind,target_id,point_id,condition,stale)
         SELECT 1,'point',id,id,json_object('point_key',key),0 FROM point",
    ]{db.execute_unprepared(sql).await?;}
    db.close().await?;
    let mut expected = None;
    for (rows, bytes) in [
        (100_000, 16 * 1024 * 1024),
        (1_000, 16 * 1024 * 1024),
        (100_000, 32 * 1024),
        (61, 65536),
    ] {
        let mut settings = config.clone();
        settings.max_result_rows = rows;
        settings.max_result_bytes = bytes;
        settings.max_value_bytes = u32::try_from(bytes)?;
        let budget = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (repo, db) =
            InstalledSqlite::open_with_reader_pool(&settings, budget.clone(), [0x41; 32].into())
                .await?;
        let store = repo.channel_activation_store();
        let grants = store.grants(1, 1).await?;
        assert_eq!(grants.entries.len(), 1001);
        assert!(grants.entries.windows(2).all(|pair| pair[0] < pair[1]));
        let tx = db.begin().await?;
        let mut hash = Transcript::new(4 * 1024 * 1024);
        let mut retained = ByteLease::new(budget.clone());
        let effects = Effects::read(&tx, Some(1), &mut hash, Some(&mut retained)).await?;
        assert_eq!(
            (effects.controls.len(), effects.feedback.len()),
            (1001, 1001)
        );
        assert_eq!(
            effects.controls.last().ok_or("missing control")?.target,
            1001
        );
        assert_eq!(
            effects.feedback.last().ok_or("missing feedback")?.observes,
            1001
        );
        let baseline = hash.finish();
        assert_eq!(*expected.get_or_insert(baseline), baseline);
        let mut proof = Transcript::new(4 * 1024 * 1024);
        Effects::read(&tx, Some(1), &mut proof, None).await?;
        assert_eq!(proof.finish(), baseline);
        tx.commit().await?;
        drop(store);
        drop(db);
        repo.close().await?;
    }
    Ok(())
}

/// Measure the installed database, not a second interpretation of the page query.
/// This uses a single physical reader, so every page and every shrink retry is observed.
#[tokio::test]
async fn dependency_visits_seek_within_a_skewed_device_and_across_sparse_devices(
) -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let initial = InstalledSqlite::config(installed.path())?;
    let setup = InstalledSqlite::fixture_connection(&initial).await?;
    for sql in [
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1','boot','0.0.0-boot',2,1,1,'/test','00','{}')",
        "INSERT INTO channel(id,name,driver_id,connection_policy,driver_config) VALUES(1,'line',1,'{}','{}'),(2,'other',1,'{}','{}')",
        "WITH RECURSIVE x(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM x WHERE n<257) INSERT INTO device(id,channel_id,device_name,device_type,status) SELECT n,iif(n=256,2,1),'station'||n,'rtu',iif(n=255,1,0) FROM x",
        "INSERT INTO plugin(id,name,plugin_type,version,boot_contract,sdk_version,size,path,checksum,metadata) VALUES(1,'recipient','recipient','1.0.0','boot','0.0.0-boot',0,'builtin://test','','{}')",
        "INSERT INTO app(id,plugin_id,name,config,retry_policy,queue_policy) VALUES(1,1,'test','{}','{}','{}'),(2,1,'second','{}','{}','{}')",
        "INSERT INTO channel_configuration(channel_id,desired_revision,applied_revision,state) VALUES(1,1,1,'active'),(2,1,1,'active')",
        "INSERT INTO app_sub(app_id,all_devices) VALUES(1,1),(2,1)",
        "WITH RECURSIVE x(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM x WHERE n<16000)
         INSERT INTO point(id,device_id,key,name,access_mode,driver_config) SELECT n,1,'k'||n,'Label',2,'{}' FROM x",
        "INSERT INTO point(id,device_id,key,name,access_mode,driver_config) SELECT 20000+id,id,'s'||id,'s',2,'{}' FROM device WHERE id IN (2,99,255,256,257)",
    ]{setup.execute_unprepared(sql).await?;}
    let mut problems = Vec::new();
    let mut costs = BTreeMap::new();
    for (n, stats) in [(1000, false), (4000, false), (16000, false), (16000, true)] {
        let tx = setup.begin().await?;
        tx.execute_unprepared("DELETE FROM control_exposure; DELETE FROM feedback_definition")
            .await?;
        for (table, last) in [
            ("control_exposure", "1,1,1,zeroblob(32)"),
            ("feedback_definition", "id,'{}',0"),
        ] {
            tx.execute_unprepared(&format!("INSERT INTO {table} SELECT device_id,'point',id,{last} FROM point WHERE id<={n} OR device_id<>1")).await?;
        }
        for sql in [
            "INSERT INTO control_exposure SELECT 1,'point',id,2,1,1,zeroblob(32) FROM point WHERE id IN (32,64,256)",
            "INSERT INTO feedback_definition SELECT 1,'point',id,id+1,'{}',0 FROM point WHERE id IN (32,64,256)",
        ]{tx.execute_unprepared(sql).await?;}
        if stats {
            tx.execute_unprepared("ANALYZE").await?;
            // The published statistics may predate commissioning of an unrelated site.
            tx.execute_unprepared("WITH RECURSIVE d(n) AS(VALUES(258) UNION ALL SELECT n+1 FROM d WHERE n<100257)
              INSERT INTO device(id,channel_id,device_name,device_type) SELECT n,2,'unrelated'||n,'rtu' FROM d").await?;
        }
        tx.commit().await?;
        for ceiling in [1000, 64, 32] {
            let mut config = initial.clone();
            config.max_result_rows = ceiling;
            let (repo, mut db) = InstalledSqlite::open_with_reader_pool(
                &config,
                ByteBudget::try_new(128 * 1024 * 1024)?,
                [0x41; 32].into(),
            )
            .await?;
            let seen = Arc::new(Mutex::new(Vec::<Statement>::new()));
            let witness = Arc::clone(&seen);
            db.set_metric_callback(move |info| {
                let sql = &info.statement.sql;
                if sql.contains("JOIN control_exposure") || sql.contains("JOIN feedback_definition")
                {
                    let mut samples = witness.lock().expect("metric lock");
                    if samples.iter().all(|sample| sample.sql != *sql) {
                        samples.push(info.statement.clone());
                    }
                }
            });
            for (label, query) in [
                ("effective", Dependencies::Effective(1)),
                ("exposure", Dependencies::Exposure),
                ("feedback", Dependencies::Feedback),
            ] {
                let pool = db.get_sqlite_connection_pool();
                let calls = Arc::new(AtomicUsize::new(0));
                let events = Arc::clone(&calls);
                {
                    let mut connection = pool.acquire().await?;
                    connection
                        .lock_handle()
                        .await?
                        .set_progress_handler(100, move || {
                            events.fetch_add(1, Ordering::Relaxed);
                            true
                        });
                }
                let tx = db.begin().await?;
                let mut actual = Vec::new();
                let outcome = query
                    .visit(&tx, 1, |row| {
                        actual.push((
                            row.try_get_by_index::<i32>(0)
                                .map_err(StorageError::database)?,
                            row.try_get_by_index::<String>(1)
                                .map_err(StorageError::database)?,
                            row.try_get_by_index::<i32>(2)
                                .map_err(StorageError::database)?,
                            row.try_get_by_index::<i32>(3)
                                .map_err(StorageError::database)?,
                        ));
                        Ok(())
                    })
                    .await;
                tx.commit().await?;
                {
                    let mut connection = pool.acquire().await?;
                    connection.lock_handle().await?.remove_progress_handler();
                }
                outcome?;
                let steps = calls.load(Ordering::Relaxed) * 100;
                let mut expected = BTreeSet::new();
                for id in 1..=n {
                    expected.insert((
                        1,
                        "point".to_owned(),
                        id,
                        if label == "feedback" { id } else { 1 },
                    ));
                    if [32, 64, 256].contains(&id) {
                        expected.insert((
                            1,
                            "point".to_owned(),
                            id,
                            if label == "feedback" { id + 1 } else { 2 },
                        ));
                    }
                }
                for device in [2, 99, 255, 257] {
                    if label == "effective" && device == 255 {
                        continue;
                    }
                    expected.insert((
                        device,
                        "point".to_owned(),
                        20000 + device,
                        if label == "feedback" {
                            20000 + device
                        } else {
                            1
                        },
                    ));
                }
                assert_eq!(actual.len(), expected.len());
                assert!(actual.iter().eq(expected.iter()));
                let reference = *costs.entry((label, n)).or_insert(steps);
                if steps == 0 || steps > reference * 2 || steps > 160 * n as usize + 40_000 {
                    problems.push((label, n, stats, ceiling, steps));
                }
            }
            let plans = mem::take(&mut *seen.lock().map_err(|_| "metric lock")?);
            assert!(!plans.is_empty());
            if n == 16000 && ceiling == 64 {
                for mut statement in plans {
                    let within_device = statement.sql.contains("AND e.device_id=?");
                    statement.sql.insert_str(0, "EXPLAIN QUERY PLAN ");
                    let mut plan = Vec::new();
                    for row in setup.query_all_raw(statement).await? {
                        plan.push(row.try_get::<String>("", "detail")?);
                    }
                    assert!(plan.iter().all(|step| !step.contains("TEMP B-TREE")));
                    assert!(plan
                        .iter()
                        .any(|step| step.contains("idx_device_channel_id")));
                    if within_device {
                        assert!(plan
                            .iter()
                            .any(|step| step.contains("(target_kind,target_id,")));
                    }
                }
            }
            drop(db);
            repo.close().await?;
        }
    }
    setup.close().await?;
    assert!(
        problems.is_empty(),
        "superlinear dependency scans or missing trace: {problems:?}"
    );
    Ok(())
}
