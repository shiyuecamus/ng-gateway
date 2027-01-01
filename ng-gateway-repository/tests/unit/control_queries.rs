//! Scoped observation of queries executed by the real writer. Only statement
//! shapes are retained. Values, user evidence and raw arguments are excluded.

use super::*;
use crate::{
    control_operation::{ControlError, RegistrationOutcome},
    registration_database::{
        self, cancellation, evidence, human_request, limits, operation, operator, request,
    },
};
use ng_gateway_domain::{
    domain::{
        commissioning::{limits::CommissioningSettings, Authority},
        control::{
            access::{Address, ControlObject, SetAccess},
            feedback::{Binding, Dispatch, Expected, Rule},
            ControlOperationEvent,
        },
    },
    error::NGError,
    json_copy,
};
use ng_gateway_models::{
    control::{phase::ControlSendPhase as Phase, state::ControlOperationState as State},
    identity::AppId,
    sample::FeedbackBasis,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_test_support::sqlite::control_registration;
use sea_orm::{
    sqlx::{self, sqlite::SqliteOperation, ConnectOptions},
    ConnectionTrait, DatabaseBackend, Statement,
};
use std::{
    cell::RefCell,
    error::Error,
    fmt::Debug,
    mem, ptr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    thread,
    time::Duration,
};
use tracing::{
    dispatcher::{self, DefaultGuard, Dispatch as TraceDispatch},
    field::{Field, Visit},
    span::{Attributes, Id, Record},
    subscriber::NoSubscriber,
    Event, Metadata, Subscriber,
};

#[derive(Default)]
struct Statements {
    sql: Vec<String>,
    operation_updates: usize,
    first: Option<Instant>,
    last: Option<Instant>,
}

impl Statements {
    fn full_reads(&self) -> usize {
        self.sql
            .iter()
            .filter(|s| s.starts_with("SELECT * FROM control_operation "))
            .count()
    }
}

/// A subscription exists only on the fixture's one SQLite thread. SQLx emits
/// the query at the end of the native iterator, including direct streams
/// outside the ORM. No bind values or arguments are collected.
#[derive(Clone, Default)]
struct Queries(Arc<Mutex<Statements>>);

thread_local! {
    static TRACE: RefCell<Option<(DefaultGuard, TraceDispatch)>> = const { RefCell::new(None) };
}

impl Queries {
    // A single registered dispatch lets tracing cache whichever thread first
    // reaches a callsite. Keep both policies live so that an unrelated SQLite
    // worker cannot disable the writer's query events for the whole process.
    fn dispatches(&self) -> (TraceDispatch, TraceDispatch) {
        (
            TraceDispatch::new(NoSubscriber::default()),
            TraceDispatch::new(self.clone()),
        )
    }

    async fn attach(&self, db: &DatabaseConnection) -> Result<(), Box<dyn Error>> {
        let pool = db.get_sqlite_connection_pool();
        // SQLx disables both levels and sets the slow threshold to zero.
        // Restore both routes on this fixture only, retaining the pool limits.
        if !cfg!(debug_assertions) {
            let level = "info".parse()?;
            let options = pool
                .connect_options()
                .as_ref()
                .clone()
                .log_statements(level)
                .log_slow_statements(level, Duration::from_secs(1));
            pool.set_connect_options(options);
            pool.acquire().await?.close().await?;
        }
        let mut dispatches = Some(self.dispatches());
        let mut connection = pool.acquire().await?;
        connection
            .lock_handle()
            .await?
            .set_progress_handler(1, move || {
                if let Some((background, writer)) = dispatches.take() {
                    TRACE.with(|trace| {
                        assert!(trace.borrow().is_none());
                        trace.replace(Some((dispatcher::set_default(&writer), background)));
                    });
                }
                true
            });
        sqlx::query("SELECT 1").execute(&mut *connection).await?;
        let mut handle = connection.lock_handle().await?;
        handle.remove_progress_handler();
        let physical = Arc::clone(&self.0);
        handle.set_update_hook(move |row| {
            if matches!(
                (row.database, row.table, row.operation),
                ("main", "control_operation", SqliteOperation::Update)
            ) {
                physical.lock().expect("physical update").operation_updates += 1;
            }
        });
        drop(handle);
        const PROBE: &str = "SELECT 1 AS physical_trace_ready WHERE 1";
        sqlx::query(PROBE).execute(&mut *connection).await?;
        drop(connection.lock_handle().await?);
        assert_eq!(self.take().sql, ["SELECT 1", PROBE]);
        Ok(())
    }

    async fn detach(&self, db: &DatabaseConnection) -> Result<(), Box<dyn Error>> {
        let mut connection = db.get_sqlite_connection_pool().acquire().await?;
        connection.lock_handle().await?.remove_update_hook();
        connection.lock_handle().await?.set_progress_handler(1, || {
            TRACE.with(|trace| drop(trace.take()));
            true
        });
        sqlx::query("SELECT 1").execute(&mut *connection).await?;
        connection.lock_handle().await?.remove_progress_handler();
        Ok(())
    }

    fn take(&self) -> Statements {
        mem::take(&mut *self.0.lock().expect("statement observation"))
    }
}

impl Subscriber for Queries {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        // SQLx first asks enabled! with hint metadata, then emits the actual event.
        meta.target() == "sqlx::query" && !meta.is_span()
    }

    fn event(&self, event: &Event<'_>) {
        let mut fields = QueryText::default();
        event.record(&mut fields);
        let sql = fields
            .statement
            .or(fields.summary)
            .expect("SQLx query identity");
        let mut records = self.0.lock().expect("statement observation");
        let now = Instant::now();
        records.first.get_or_insert(now);
        records.last = Some(now);
        records.sql.push(sql);
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        unreachable!("SQL observer accepts events only")
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

// SQLx uses just the summary for short statements, including a parameterized
// INSERT. Longer queries supply db.statement as well, in either field order.
#[derive(Default)]
struct QueryText {
    statement: Option<String>,
    summary: Option<String>,
}

impl Visit for QueryText {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "db.statement" if !value.is_empty() => {
                self.statement = Some(value.split_whitespace().collect::<Vec<_>>().join(" "));
            }
            "summary" => self.summary = Some(value.to_owned()),
            _ => {}
        }
    }

    fn record_debug(&mut self, _: &Field, _: &dyn Debug) {}
}

#[test]
fn first_use_on_an_unobserved_worker_keeps_the_writer_visible() {
    fn statement(summary: &str) {
        tracing::info!(target: "sqlx::query", summary);
    }

    let events = Queries::default();
    let (background, writer) = events.dispatches();
    thread::scope(|scope| {
        scope
            .spawn(|| dispatcher::with_default(&background, || statement("unrelated")))
            .join()
            .expect("background worker finished");
        dispatcher::with_default(&writer, || statement("writer"));
        dispatcher::with_default(&background, || statement("unrelated"));
    });
    assert_eq!(events.take().sql, ["writer"]);
}

#[tokio::test]
async fn one_reviewed_target_batches_subscribers_and_preserves_order_and_rollback(
) -> Result<(), Box<dyn Error>> {
    let fixture = registration_database::database().await?;
    let db = fixture.connection();
    let (principal, grant) = operator(&db).await?;
    let owner = Authority {
        session: (&principal).try_into()?,
        policy_revision: grant.policy_revision,
        deadline: None,
    };
    for sql in [
        "INSERT INTO channel_configuration(channel_id,desired_revision,applied_revision,state) VALUES(1,1,1,'active')",
        "INSERT INTO plugin(id,name,plugin_type,version,boot_contract,sdk_version,size,path,checksum,metadata) VALUES(1,'recipient','recipient','1.0.0','boot','0.0.0-boot',0,'builtin://test','','{}')",
        "WITH RECURSIVE x(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM x WHERE n<128)
         INSERT INTO app(id,plugin_id,name,config,retry_policy,queue_policy) SELECT n,1,'app'||n,'{}','{}','{}' FROM x",
        "INSERT INTO app_sub(app_id,all_devices) SELECT id,1 FROM app",
        "WITH RECURSIVE x(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM x WHERE n<9)
         INSERT INTO point(id,device_id,key,name,access_mode,driver_config) SELECT n,7,'k'||n,'Label',2,'{}' FROM x",
    ] {
        db.execute_unprepared(sql).await?;
    }
    let store = fixture
        .installed
        .commissioning_store(Arc::new(CommissioningSettings::default()));
    let address = Address {
        channel_id: 1.try_into()?,
        device_id: 7.try_into()?,
        target: ControlObject::Point(9.try_into()?),
    };
    let before = store.control_access(owner, address).await?;
    assert_eq!(before.applications.len(), 128);
    let apps = (1_i32..=128)
        .map(AppId::try_from)
        .collect::<Result<Vec<_>, _>>()?;
    let rules = (1..=8)
        .rev()
        .map(|id| Rule {
            point_key: format!("k{id}"),
            expected: Expected::Written,
            basis: FeedbackBasis::SourceGood,
            tolerance: None,
            require_change: true,
            stable_ms: 1,
            timeout_ms: 1000,
        })
        .collect::<Vec<_>>();
    let request = |expected, applications, feedback| SetAccess {
        address,
        expected,
        applications,
        feedback,
        reason: "reviewed access fixture".into(),
    };
    let observed = Queries::default();
    observed.attach(&fixture.writer_for_faults).await?;
    // Attach only to the original single writer, never the independent seed connection.
    let instructions = Arc::new(AtomicU64::new(0));
    {
        let counter = Arc::clone(&instructions);
        let mut writer = fixture
            .writer_for_faults
            .get_sqlite_connection_pool()
            .acquire()
            .await?;
        writer
            .lock_handle()
            .await?
            .set_progress_handler(1, move || {
                counter.fetch_add(1, Ordering::Relaxed);
                true
            });
    }
    let begin = Instant::now();
    let updated = store
        .update_access(
            owner,
            request(before.digest, apps.clone(), Some(rules.clone())),
        )
        .await;
    let elapsed = begin.elapsed();
    {
        let mut writer = fixture
            .writer_for_faults
            .get_sqlite_connection_pool()
            .acquire()
            .await?;
        writer.lock_handle().await?.remove_progress_handler();
    }
    observed.detach(&fixture.writer_for_faults).await?;
    let updated = updated?;
    let steps = instructions.load(Ordering::Relaxed);
    assert!(steps > 0);
    // The transaction is IMMEDIATE. The first and last statement callbacks
    // give a lower bound on the lock interval, separately from total latency.
    let (queries, locked) = {
        let data = observed.take();
        let first = data.first.ok_or("first statement missing")?;
        let last = data.last.ok_or("last statement missing")?;
        (data.sql, last.duration_since(first))
    };
    assert!(locked <= elapsed);
    let count = |needle: &str| queries.iter().filter(|sql| sql.contains(needle)).count();
    let app_writes = count("INSERT INTO control_exposure(");
    let feedback_writes = count("INSERT INTO feedback_definition(");
    let reads = count("AS logical FROM point") + count("AS logical FROM json_each");
    assert_eq!(
        updated
            .applications
            .iter()
            .filter(|app| app.granted)
            .count(),
        128
    );
    assert_eq!(
        updated
            .feedback
            .iter()
            .map(|b| i32::from(b.point_id))
            .collect::<Vec<_>>(),
        (1..=8).collect::<Vec<_>>()
    );
    let audit = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT feedback FROM control_exposure_event WHERE device_id=7 AND target_id=9",
        ))
        .await?
        .ok_or("missing audit")?
        .try_get::<String>("", "feedback")?;
    let order: Vec<Binding> = serde_json::from_str(&audit)?;
    assert_eq!(
        order
            .iter()
            .map(|b| i32::from(b.point_id))
            .collect::<Vec<_>>(),
        (1..=8).rev().collect::<Vec<_>>()
    );
    let mut missing = rules;
    missing[7].point_key = "missing".into();
    assert!(store
        .update_access(owner, request(updated.digest, Vec::new(), Some(missing)))
        .await
        .is_err());
    assert_eq!(
        store.control_access(owner, address).await?.digest,
        updated.digest
    );
    // The trigger belongs exclusively to the physical writer. Fail after both sets were written.
    fixture.writer_for_faults.execute_unprepared("CREATE TEMP TRIGGER fail_access_event BEFORE INSERT ON control_exposure_event BEGIN SELECT RAISE(ABORT,'fixture audit refusal'); END").await?;
    let failed = store
        .update_access(owner, request(updated.digest, vec![apps[0]], Some(vec![])))
        .await;
    fixture
        .writer_for_faults
        .execute_unprepared("DROP TRIGGER temp.fail_access_event")
        .await?;
    let error = failed.expect_err("audit insertion must abort both replacements");
    assert!(
        format!("{error:?}").contains("fixture audit refusal"),
        "{error:?}"
    );
    let intact = store.control_access(owner, address).await?;
    assert_eq!(intact.digest, updated.digest);
    assert_eq!(intact.feedback, updated.feedback);
    let preserved = store
        .update_access(owner, request(updated.digest, Vec::new(), None))
        .await?;
    assert_eq!(preserved.feedback, updated.feedback);
    assert!(preserved.applications.iter().all(|app| !app.granted));
    let cleared = store
        .update_access(owner, request(preserved.digest, Vec::new(), Some(vec![])))
        .await?;
    assert!(cleared.feedback.is_empty());
    db.execute_unprepared("DELETE FROM app_sub WHERE app_id=128")
        .await?;
    let stale = store
        .update_access(owner, request(cleared.digest, apps.clone(), None))
        .await;
    assert!(matches!(stale, Err(NGError::ConfigurationConflict(_))));
    let latest = store.control_access(owner, address).await?;
    assert!(store
        .update_access(owner, request(latest.digest, apps, None))
        .await
        .is_err());
    assert_eq!(store.control_access(owner, address).await?, latest);
    let events = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT count(*) AS n FROM control_exposure_event WHERE device_id=7 AND target_id=9",
        ))
        .await?
        .ok_or("missing event count")?
        .try_get::<i64>("", "n")?;
    assert_eq!(events, 3);
    fixture.close().await?;
    assert_eq!((app_writes, feedback_writes, reads), (1, 1, 2));
    Ok(())
}

#[tokio::test]
async fn journal_hot_path_measures_real_sql_without_redecoding_registered_graphs(
) -> Result<(), Box<dyn Error>> {
    let fixture = registration_database::database().await?;
    let store = fixture.installed.control_operations();
    let receiving = &fixture.receiving;
    let mut input = request("measure-reads", "meter-output");
    input.binding.requires_termination = false;
    let operation = operation(
        store
            .register(
                control_registration(&input, receiving)?,
                &limits(),
                receiving,
            )
            .await?,
    );
    let id = operation.operation_id;
    let measurements = Queries::default();
    measurements.attach(&fixture.writer_for_faults).await?;
    {
        let grant = store
            .record_dispatch(
                id,
                State::Registered,
                None,
                Phase::Operate,
                Dispatch::default(),
                receiving,
            )
            .await?;
        assert_eq!(grant.event_count, 2);
        let response = store
            .record_transition(
                id,
                grant.state,
                grant.phase,
                evidence(State::ProtocolSucceeded),
                receiving,
            )
            .await?;
        assert_eq!(response.event_count, 3);
        let complete = store
            .prepare_completion(
                id,
                json_copy::copy_value(receiving, &(serde_json::json!({"outcome":"ok"})))?,
                receiving,
            )?
            .persist()
            .await?;
        assert_eq!(complete.event_count, 4);
        assert_eq!(complete.state, State::ProtocolSucceeded);
    }
    measurements.detach(&fixture.writer_for_faults).await?;
    {
        let data = measurements.take();
        let queries = data
            .sql
            .iter()
            .filter(|s| s.contains(" FROM control_operation ") && s.starts_with("SELECT "))
            .collect::<Vec<_>>();
        let events = data
            .sql
            .iter()
            .filter(|s| s.starts_with("INSERT INTO control_operation_event"))
            .count();
        let wide = queries
            .iter()
            .filter(|sql| {
                [
                    "SELECT *",
                    "client_request",
                    "target_snapshot",
                    "binding_json",
                ]
                .iter()
                .any(|name| sql.contains(name))
            })
            .count();
        assert_eq!(events, 3, "{:?}", data.sql);
        assert_eq!(queries.len(), 6, "{:?}", data.sql);
        assert_eq!(wide, 0);
        assert_eq!(data.full_reads(), 0);
    }
    // A real read of stored intent and binding must fetch exactly one full original.
    let reader = fixture.installed.connection();
    measurements.attach(reader).await?;
    let final_result = store
        .read_operation(id, receiving)
        .await?
        .ok_or("absent operation")?;
    measurements.detach(reader).await?;
    assert_eq!(final_result.state, State::ProtocolSucceeded);
    assert_eq!(measurements.take().full_reads(), 1);
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn immutable_completion_reuses_one_seal_across_a_failed_write_and_replay(
) -> Result<(), Box<dyn Error>> {
    let fixture = registration_database::database().await?;
    let store = fixture.installed.control_operations();
    let receiving = &fixture.receiving;
    let db = fixture.connection();
    let binding = Binding {
        point_id: 7.try_into()?,
        data_type: DataType::Boolean,
        rule: Rule {
            point_key: "open".into(),
            expected: Expected::Constant {
                value: serde_json::json!(true),
            },
            basis: FeedbackBasis::SourceGood,
            tolerance: None,
            require_change: false,
            stable_ms: 0,
            timeout_ms: 1000,
        },
    };
    db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,"INSERT INTO point(id,device_id,name,key,type,data_type,access_mode,driver_config) VALUES(7,7,'open','open',1,0,2,'{}')")).await?;
    db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,"INSERT INTO feedback_definition(device_id,target_kind,target_id,point_id,condition) VALUES(7,'point',7,7,?)",[serde_json::to_string(&binding)?.into()])).await?;
    let input = request("cached-decision", "meter-output");
    let measurements = Queries::default();
    measurements.attach(&fixture.writer_for_faults).await?;
    let id = {
        let RegistrationOutcome::Created {
            operation,
            feedback,
        } = store
            .register(
                control_registration(&input, receiving)?,
                &limits(),
                receiving,
            )
            .await?
        else {
            return Err("missing new decision".into());
        };
        let decisions = feedback.ok_or("missing feedback")?;
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].expected, NGValue::Boolean(true));
        let retry = store
            .register(
                control_registration(&input, receiving)?,
                &limits(),
                receiving,
            )
            .await?;
        assert!(
            matches!(retry,RegistrationOutcome::Existing(existing) if existing.operation_id==operation.operation_id)
        );
        operation.operation_id
    };
    let report = store.prepare_completion(
        id,
        json_copy::copy_value(receiving, &serde_json::json!({"result":"complete"}))?,
        receiving,
    )?;
    let fault = &fixture.writer_for_faults;
    let denied=Statement::from_string(DatabaseBackend::Sqlite,"CREATE TEMP TRIGGER fail_completion_once BEFORE INSERT ON control_operation_event WHEN NEW.completion_fingerprint IS NOT NULL BEGIN SELECT RAISE(ABORT,'controlled completion failure'); END");
    fault.execute_raw(denied).await?;
    assert!(report.sealed_evidence().is_none());
    let failed = report.persist().await;
    fault
        .execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "DROP TRIGGER fail_completion_once",
        ))
        .await?;
    assert!(matches!(failed, Err(ControlError::Database(_))));
    let sealed = report
        .sealed_evidence()
        .ok_or("no sealed input after the failed insertion")?;
    assert_eq!(sealed, r#"{"result":"complete"}"#);
    let recorded = report.persist().await?;
    assert!(ptr::eq(
        sealed,
        report.sealed_evidence().ok_or("lost original on retry")?
    ));
    let replay = report.persist().await?;
    assert!(ptr::eq(
        sealed,
        report.sealed_evidence().ok_or("lost original on replay")?
    ));
    assert_eq!(recorded.event_count, replay.event_count);
    assert_eq!(
        recorded.completion_fingerprint,
        replay.completion_fingerprint
    );
    assert!(recorded.completion_fingerprint.is_some());
    measurements.detach(fault).await?;
    let observed = measurements.take();
    assert_eq!(
        observed
            .sql
            .iter()
            .filter(|q| q.contains("FROM feedback_definition "))
            .count(),
        1
    );
    let saved = db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "SELECT evidence FROM control_operation_event WHERE operation_id=? AND completion_fingerprint IS NOT NULL",
        [id.to_string().into()])).await?.ok_or("missing terminal evidence")?;
    assert_eq!(saved.try_get::<String>("", "evidence")?, sealed);
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn cancellation_uses_one_resolution_and_preserves_two_charged_originals(
) -> Result<(), Box<dyn Error>> {
    let fixture = registration_database::database().await?;
    let db = fixture.connection();
    let (principal, witness) = operator(&db).await?;
    let store = fixture.installed.control_operations();
    let receiving = &fixture.receiving;
    let input = human_request(&principal, "observe-cancel")?;
    let registered = operation(
        store
            .register(
                control_registration(&input, receiving)?,
                &limits(),
                receiving,
            )
            .await?,
    );
    let id = registered.operation_id;
    let mut request = cancellation(&registered, "operator-undo");
    request.reason = format!("{}{}", "点".repeat(170), "\"\\");
    assert_eq!(request.reason.len(), 512);
    let mut reads = Vec::new();
    let mut first = None;
    for replay in [false, true] {
        let measurements = Queries::default();
        measurements.attach(&fixture.writer_for_faults).await?;
        let op = store
            .request_cancellation(id, &request, &principal, witness.policy_revision, receiving)
            .await?;
        measurements.detach(&fixture.writer_for_faults).await?;
        let intent = op.cancellation.as_ref().ok_or("missing cancellation")?;
        assert_eq!(intent.reason, request.reason);
        assert_eq!(op.state, State::Cancelled);
        assert_eq!(op.event_count, registered.event_count + 1);
        if let Some(prior) = first.as_ref() {
            assert_eq!(intent, prior);
        } else {
            first = Some(intent.clone());
        }
        let row=db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "SELECT e.cancellation_json AS event_raw,o.cancellation_json AS op_raw,e.encoded_bytes,e.reason,o.remaining_bytes,e.recorded_at FROM control_operation_event e JOIN control_operation o ON o.operation_id=e.operation_id WHERE e.operation_id=? AND e.cancellation_json IS NOT NULL",
            [id.to_string().into()])).await?.ok_or("no cancellation event")?;
        let raw: String = row.try_get("", "event_raw")?;
        assert_eq!(raw, row.try_get::<String>("", "op_raw")?);
        assert_eq!(raw, serde_json::to_string(&serde_json::to_value(intent)?)?);
        let event = ControlOperationEvent {
            operation_id: id,
            sequence: op.event_count,
            completion_fingerprint: None,
            cancellation: Some(intent.clone()),
            previous_state: Some(State::Registered),
            state: op.state,
            phase: None,
            actor: Some("user:42".into()),
            reason: row.try_get("", "reason")?,
            evidence: None,
            recorded_at: row.try_get("", "recorded_at")?,
        };
        assert_eq!(event.recorded_at, op.updated_at);
        let bytes = serde_json::to_vec(&event)?.len() + raw.len();
        assert_eq!(
            i64::try_from(bytes)?,
            row.try_get::<i64>("", "encoded_bytes")?
        );
        assert_eq!(
            limits().max_event_bytes,
            row.try_get::<i64>("", "remaining_bytes")? as u64
        );
        let metric = measurements.take();
        let insertions = metric
            .sql
            .iter()
            .filter(|s| s.starts_with("INSERT INTO control_operation_event"))
            .count();
        // The AFTER INSERT trigger updates the operation on the same connection.
        assert_eq!(metric.operation_updates, usize::from(!replay));
        assert_eq!(insertions, usize::from(!replay));
        reads.push(metric.full_reads());
    }
    assert_eq!(
        reads,
        [1, 1],
        "only the first read may restore the full operation"
    );
    fixture.close().await?;
    Ok(())
}
