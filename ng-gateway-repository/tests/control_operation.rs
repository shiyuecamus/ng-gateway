//! Real SQLite persistence, concurrency, crash recovery and immutable audit tests.

#[path = "control_operation/physical_authority.rs"]
mod physical_authority;

#[path = "control_operation/partial_outcome.rs"]
mod partial_outcome;

#[path = "control_operation/completion_evidence.rs"]
mod completion_evidence;

#[path = "control_operation/principal_idempotency.rs"]
mod principal_idempotency;

#[path = "control_operation/discovery.rs"]
mod discovery;

#[path = "control_operation/operator_cancellation.rs"]
mod operator_cancellation;

#[path = "control_operation/registration_database.rs"]
mod registration_database;

use self::registration_database::{
    authority_id, channel_occupied, database, evidence, execute, limits, number, operation,
    request, verification,
};

use chrono::{Duration, Utc};
use ng_gateway_domain::{
    authentication::{ControlRegistrationSession, DispatchAuthorization},
    domain::control::{
        feedback::Dispatch, ControlCancellation, ControlOperation, ControlReconciliation,
        ControlRegistration, ControlRouteProposal, ControlTransition,
    },
};
use ng_gateway_models::control::{
    binding::{ControlFootprint, PhysicalAuthorityId},
    phase::ControlSendPhase as Phase,
    state::ControlOperationState as State,
};
use ng_gateway_repository::{
    control_operation::{ControlError, RegistrationOutcome, SqliteControlOperations},
    installation::SqliteRepository,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use ng_gateway_sdk::control::ControlOutcome;
use ng_gateway_test_support::sqlite::{self, InstalledSqlite};
use sea_orm::{
    sqlx, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, RuntimeErr, Statement,
    TransactionTrait,
};
use serde::de::value::Error as ValueError;
use serde_json::{json, Value};
use std::error::Error;
use uuid::Uuid;

/// Independently observe the revision before testing the control writer's checks.
async fn observed_policy_revision(db: &DatabaseConnection) -> Result<i64, DbErr> {
    db.query_one_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "SELECT revision FROM auth_policy_state WHERE id=1",
    ))
    .await?
    .ok_or_else(|| DbErr::RecordNotFound("control fixture policy revision".into()))?
    .try_get("", "revision")
}

// Keep the integration assertions on the actual SQLite pool, independent of the writer.
struct OperationObservation {
    completion_fingerprint: Option<String>,
    cancellation: Option<ControlCancellation>,
    state: State,
    phase: Option<Phase>,
    phase_mask: u8,
    event_count: u64,
}

async fn observed_operation(
    db: &DatabaseConnection,
    operation_id: Uuid,
) -> Result<Option<OperationObservation>, ControlError> {
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT completion_fingerprint,cancellation_json,state,phase,phase_mask,event_count
             FROM control_operation WHERE operation_id=?",
            [operation_id.to_string().into()],
        ))
        .await?;
    row.map(|row| {
        Ok(OperationObservation {
            completion_fingerprint: row.try_get("", "completion_fingerprint")?,
            cancellation: row
                .try_get::<Option<String>>("", "cancellation_json")?
                .map(|text| serde_json::from_str(&text))
                .transpose()?,
            state: row
                .try_get::<String>("", "state")?
                .parse()
                .map_err(|error: ValueError| DbErr::Type(error.to_string()))?,
            phase: row
                .try_get::<Option<String>>("", "phase")?
                .map(|text| text.parse())
                .transpose()
                .map_err(|error: ValueError| DbErr::Type(error.to_string()))?,
            phase_mask: u8::try_from(row.try_get::<i32>("", "phase_mask")?)
                .map_err(|_| ControlError::InvalidInput("invalid stored phase mask".into()))?,
            event_count: u64::try_from(row.try_get::<i64>("", "event_count")?).map_err(|_| {
                ControlError::InvalidInput("negative persisted control counter".into())
            })?,
        })
    })
    .transpose()
}

struct EventObservation {
    completion_fingerprint: Option<String>,
    cancellation: Option<ControlCancellation>,
    previous_state: Option<State>,
    state: State,
    phase: Option<Phase>,
    actor: Option<String>,
    evidence: Option<Value>,
}

async fn observed_events(
    db: &DatabaseConnection,
    operation_id: Uuid,
) -> Result<Vec<EventObservation>, ControlError> {
    db.query_all_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "SELECT completion_fingerprint,cancellation_json,previous_state,state,phase,actor,evidence
         FROM control_operation_event WHERE operation_id=? ORDER BY sequence",
        [operation_id.to_string().into()],
    ))
    .await?
    .into_iter()
    .map(|row| {
        Ok(EventObservation {
            completion_fingerprint: row.try_get("", "completion_fingerprint")?,
            cancellation: row
                .try_get::<Option<String>>("", "cancellation_json")?
                .map(|text| serde_json::from_str(&text))
                .transpose()?,
            previous_state: row
                .try_get::<Option<String>>("", "previous_state")?
                .map(|text| text.parse())
                .transpose()
                .map_err(|error: ValueError| DbErr::Type(error.to_string()))?,
            state: row
                .try_get::<String>("", "state")?
                .parse()
                .map_err(|error: ValueError| DbErr::Type(error.to_string()))?,
            phase: row
                .try_get::<Option<String>>("", "phase")?
                .map(|text| text.parse())
                .transpose()
                .map_err(|error: ValueError| DbErr::Type(error.to_string()))?,
            actor: row.try_get("", "actor")?,
            evidence: row
                .try_get::<Option<String>>("", "evidence")?
                .map(|text| serde_json::from_str(&text))
                .transpose()?,
        })
    })
    .collect()
}

#[tokio::test]
async fn concurrent_idempotency_is_atomic_and_excludes_server_derived_fields(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let other = &fixture.installed;
    let other_store = other.control_operations();
    let first = request("same-key", "object:7");
    let mut retry = first.clone();
    retry.operation_id = Uuid::new_v4();
    retry.configuration_revision = 19;
    retry.binding.footprints = vec![ControlFootprint::Object {
        space: "test-objects".into(),
        key: "resolved-again".into(),
    }];
    retry.target_snapshot = json!({"newRuntime":true});
    let capacity = limits();
    let (one, two) = tokio::join!(
        store.register(
            sqlite::control_registration(&first, &receiving)?,
            &capacity,
            &receiving
        ),
        other_store.register(
            sqlite::control_registration(&retry, &receiving)?,
            &capacity,
            &receiving
        )
    );
    let (one, two) = (one?, two?);
    assert!(matches!(
        (&one, &two),
        (
            RegistrationOutcome::Created(_),
            RegistrationOutcome::Existing(_)
        ) | (
            RegistrationOutcome::Existing(_),
            RegistrationOutcome::Created(_)
        )
    ));
    let one = operation(one);
    let two = operation(two);
    assert_eq!(one.operation_id, two.operation_id);
    assert_eq!(one.target_snapshot, two.target_snapshot);
    assert_eq!(observed_events(&db, one.operation_id).await?.len(), 1);
    assert_eq!(
        number(
            &db,
            "SELECT used_operations AS n FROM control_operation_capacity",
            "n"
        )
        .await?,
        1
    );
    let mut conflict = first;
    conflict.client_request = json!({"pointId":7,"value":false});
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&conflict, &receiving)?,
                &capacity,
                &receiving
            )
            .await,
        Err(ControlError::IdempotencyConflict)
    ));
    let mut collision = request("different-key", "object:8");
    collision.operation_id = one.operation_id;
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&collision, &receiving)?,
                &capacity,
                &receiving
            )
            .await,
        Err(ControlError::OperationIdConflict(_))
    ));
    Ok(())
}

#[tokio::test]
async fn dispatch_cas_grants_once_and_sbo_unknown_history_has_the_reserved_complete_path(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let operation = operation(
        store
            .register(
                sqlite::control_registration(&request("sbo", "object:7"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let id = operation.operation_id;
    let (one, two) = tokio::join!(
        store.record_dispatch(
            id,
            State::Registered,
            None,
            Phase::Select,
            Dispatch::default(),
            &receiving
        ),
        store.record_dispatch(
            id,
            State::Registered,
            None,
            Phase::Select,
            Dispatch::default(),
            &receiving
        )
    );
    assert_eq!(usize::from(one.is_ok()) + usize::from(two.is_ok()), 1);
    assert!(matches!(
        if one.is_err() { one } else { two },
        Err(ControlError::StateConflict { .. })
    ));
    assert!(store
        .record_transition(
            id,
            State::Dispatching,
            Some(Phase::Select),
            evidence(State::Dispatching),
            &receiving
        )
        .await
        .is_err());
    store
        .record_transition(
            id,
            State::Dispatching,
            Some(Phase::Select),
            evidence(State::Selected),
            &receiving,
        )
        .await?;
    assert!(matches!(
        store
            .record_dispatch(
                id,
                State::Selected,
                Some(Phase::SelectWithValue),
                Phase::Operate,
                Dispatch::default(),
                &receiving
            )
            .await,
        Err(ControlError::StateConflict { .. })
    ));
    assert!(store
        .record_dispatch(
            id,
            State::Selected,
            Some(Phase::Select),
            Phase::Select,
            Dispatch::default(),
            &receiving
        )
        .await
        .is_err());
    store
        .record_dispatch(
            id,
            State::Selected,
            Some(Phase::Select),
            Phase::Operate,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    assert!(store
        .record_transition(
            id,
            State::Dispatching,
            Some(Phase::Operate),
            evidence(State::FailedBeforeDispatch),
            &receiving
        )
        .await
        .is_err());
    store
        .record_transition(
            id,
            State::Dispatching,
            Some(Phase::Operate),
            evidence(State::AwaitingTermination),
            &receiving,
        )
        .await?;
    store
        .record_transition(
            id,
            State::AwaitingTermination,
            Some(Phase::Operate),
            evidence(State::Indeterminate),
            &receiving,
        )
        .await?;
    assert!(store
        .record_transition(
            id,
            State::Indeterminate,
            Some(Phase::Operate),
            evidence(State::ProtocolSucceeded),
            &receiving
        )
        .await
        .is_err());
    let resolved = store
        .reconcile_unresolved(
            id,
            ControlReconciliation::VerifiedCompletion {
                state: State::ProtocolSucceeded,
                reason: "Verified late termination".into(),
                evidence: json!({"association":1,"ctlNum":17,"late":true}),
            },
            &receiving,
        )
        .await?;
    assert_eq!(resolved.state, State::ProtocolSucceeded);
    assert_eq!(resolved.event_count, 7);
    assert_eq!(
        resolved.phase_mask,
        Phase::Select.bit() | Phase::Operate.bit()
    );
    let events = observed_events(&db, id).await?;
    assert_eq!(
        events.iter().map(|event| event.state).collect::<Vec<_>>(),
        vec![
            State::Registered,
            State::Dispatching,
            State::Selected,
            State::Dispatching,
            State::AwaitingTermination,
            State::Indeterminate,
            State::ProtocolSucceeded
        ]
    );
    assert!(!channel_occupied(&db, 1).await?);
    let completed = store
        .record_completion_evidence(
            id,
            json!({"driver":"completed after late termination"}),
            &receiving,
        )
        .await?;
    assert_eq!(completed.event_count, 8);
    assert_eq!(completed.state, State::ProtocolSucceeded);
    assert!(completed.completion_fingerprint.is_some());
    Ok(())
}

#[tokio::test]
async fn crash_recovery_cancels_only_never_sent_work_and_preserves_unknown_occupancy(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let directory = fixture.directory();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let registered = operation(
        store
            .register(
                sqlite::control_registration(&request("registered", "object:1"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let mut expired_request = request("expired", "object:2");
    expired_request.deadline = Utc::now() + Duration::seconds(1);
    let expired = operation(
        store
            .register(
                sqlite::control_registration(&expired_request, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let selected = operation(
        store
            .register(
                sqlite::control_registration(&request("selected", "object:3"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    store
        .record_dispatch(
            selected.operation_id,
            State::Registered,
            None,
            Phase::SelectWithValue,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    store
        .record_transition(
            selected.operation_id,
            State::Dispatching,
            Some(Phase::SelectWithValue),
            evidence(State::Selected),
            &receiving,
        )
        .await?;
    let dispatching = operation(
        store
            .register(
                sqlite::control_registration(&request("dispatching", "object:4"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    store
        .record_dispatch(
            dispatching.operation_id,
            State::Registered,
            None,
            Phase::ParameterWrite,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    let awaiting = operation(
        store
            .register(
                sqlite::control_registration(&request("awaiting", "object:5"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    store
        .record_dispatch(
            awaiting.operation_id,
            State::Registered,
            None,
            Phase::Operate,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    store
        .record_transition(
            awaiting.operation_id,
            State::Dispatching,
            Some(Phase::Operate),
            evidence(State::AwaitingTermination),
            &receiving,
        )
        .await?;
    db.close().await?;
    fixture.installed.close().await?;
    let (installed, db) =
        InstalledSqlite::open_at_with_pool(&directory.path().join("control.db")).await?;
    let store = installed.control_operations();
    let recovery = installed.control_recovery();
    let summary = recovery
        .recover_after_restart(Utc::now() + Duration::seconds(2), &receiving)
        .await?;
    assert_eq!(
        (summary.cancelled, summary.expired, summary.indeterminate),
        (1, 1, 3)
    );
    assert_eq!(
        observed_operation(&db, registered.operation_id)
            .await?
            .ok_or("missing registered")?
            .state,
        State::Cancelled
    );
    assert_eq!(
        observed_operation(&db, expired.operation_id)
            .await?
            .ok_or("missing expired")?
            .state,
        State::Expired
    );
    for value in [&selected, &dispatching, &awaiting] {
        assert_eq!(
            observed_operation(&db, value.operation_id)
                .await?
                .ok_or("missing unknown")?
                .state,
            State::Indeterminate
        );
    }
    assert_eq!(
        recovery
            .recover_after_restart(Utc::now(), &receiving)
            .await?
            .indeterminate,
        0
    );
    assert!(channel_occupied(&db, 1).await?);
    store
        .reconcile_unresolved(
            selected.operation_id,
            ControlReconciliation::Operator {
                principal: "user:supervisor".into(),
                reason: "IED selection cleared and confirmed by operator".into(),
                evidence: json!({"inspection":"work-order-123"}),
            },
            &receiving,
        )
        .await?;
    let events = observed_events(&db, selected.operation_id).await?;
    assert_eq!(events[3].state, State::Indeterminate);
    assert_eq!(events[4].state, State::ResolvedByOperator);
    assert_eq!(events[4].actor.as_deref(), Some("user:supervisor"));
    installed.close().await?;
    Ok(())
}

#[tokio::test]
async fn readonly_and_real_sqlite_full_errors_never_issue_a_dispatch_grant_or_lose_unknown_evidence(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let registered = operation(
        store
            .register(
                sqlite::control_registration(&request("readonly", "object:7"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    execute(&fixture.writer_for_faults, "PRAGMA query_only=ON").await?;
    let readonly_dispatch = store
        .record_dispatch(
            registered.operation_id,
            State::Registered,
            None,
            Phase::Operate,
            Dispatch::default(),
            &receiving,
        )
        .await
        .expect_err("the read-only writer must not issue a dispatch grant");
    assert_eq!(
        sqlite_control_result_code(&readonly_dispatch).map(|code| code & 255),
        Some(8)
    );
    let readonly_registration = store
        .register(
            sqlite::control_registration(&request("new-readonly", "object:8"), &receiving)?,
            &limits(),
            &receiving,
        )
        .await
        .expect_err("the read-only writer must not create a control operation");
    assert_eq!(
        sqlite_control_result_code(&readonly_registration).map(|code| code & 255),
        Some(8)
    );
    assert_eq!(
        observed_operation(&db, registered.operation_id)
            .await?
            .ok_or("missing operation")?
            .state,
        State::Registered
    );
    execute(&fixture.writer_for_faults, "PRAGMA query_only=OFF").await?;
    store
        .record_dispatch(
            registered.operation_id,
            State::Registered,
            None,
            Phase::Operate,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    let witness_sql = "SELECT receipt FROM gateway_writer_witness WHERE singleton=1";
    let witness: Vec<u8> = sqlx::query_scalar(witness_sql)
        .fetch_one(db.get_sqlite_connection_pool())
        .await?;
    let pages = number(&db, "PRAGMA page_count", "page_count").await?;
    execute(
        &fixture.writer_for_faults,
        &format!("PRAGMA max_page_count={pages}"),
    )
    .await?;
    let result = store
        .record_transition(
            registered.operation_id,
            State::Dispatching,
            Some(Phase::Operate),
            ControlTransition {
                state: State::ProtocolSucceeded,
                reason: "Large retained protocol evidence".into(),
                evidence: Some(json!({"raw":"x".repeat(96*1024)})),
            },
            &receiving,
        )
        .await;
    let error = result.expect_err("the physical writer must report SQLITE_FULL");
    assert_eq!(
        sqlite_control_result_code(&error),
        Some(13),
        "expected SQLITE_FULL: {error:?}"
    );
    let retained_witness: Vec<u8> = sqlx::query_scalar(witness_sql)
        .fetch_one(db.get_sqlite_connection_pool())
        .await?;
    assert_eq!(retained_witness, witness);
    assert_eq!(
        observed_operation(&db, registered.operation_id)
            .await?
            .ok_or("missing operation")?
            .state,
        State::Dispatching
    );
    assert_eq!(
        observed_events(&db, registered.operation_id).await?.len(),
        2
    );
    assert!(channel_occupied(&db, 1).await?);
    let path = fixture.directory().path().join("control.db");
    db.close().await?;
    fixture.close().await?;
    let (restarted, db) = InstalledSqlite::open_at_with_pool(&path).await?;
    let durable_witness: Vec<u8> = sqlx::query_scalar(witness_sql)
        .fetch_one(db.get_sqlite_connection_pool())
        .await?;
    assert_eq!(durable_witness, witness);
    let recovery = restarted
        .control_recovery()
        .recover_after_restart(Utc::now(), &receiving)
        .await?;
    assert_eq!(recovery.indeterminate, 1);
    let retained = observed_operation(&db, registered.operation_id)
        .await?
        .ok_or("recovered operation is missing")?;
    assert_eq!(
        (retained.state, retained.phase, retained.event_count),
        (State::Indeterminate, Some(Phase::Operate), 3)
    );
    assert!(channel_occupied(&db, 1).await?);
    db.close().await?;
    restarted.close().await?;
    Ok(())
}

/// The transparent repository variant retains the concrete SQLite result.
fn sqlite_control_result_code(error: &ControlError) -> Option<i32> {
    let ControlError::Database(
        DbErr::Exec(RuntimeErr::SqlxError(error)) | DbErr::Query(RuntimeErr::SqlxError(error)),
    ) = error
    else {
        return None;
    };
    error.as_database_error()?.code()?.parse().ok()
}

#[tokio::test]
async fn capacity_is_durable_and_existing_results_use_their_reserved_budget(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let mut capacity = limits();
    capacity.max_event_bytes = 1024;
    let mut normal_request = request("reserved", "object:7");
    normal_request.binding.requires_termination = false;
    let registered = operation(
        store
            .register(
                sqlite::control_registration(&normal_request, &receiving)?,
                &capacity,
                &receiving,
            )
            .await?,
    );
    let used = number(
        &db,
        "SELECT used_bytes AS n FROM control_operation_capacity",
        "n",
    )
    .await?;
    capacity.max_bytes = used as u64;
    capacity.max_request_bytes = 1024;
    capacity.max_binding_bytes = 1024;
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&request("over-capacity", "object:8"), &receiving)?,
                &capacity,
                &receiving
            )
            .await,
        Err(ControlError::CapacityExhausted)
    ));
    store
        .record_dispatch(
            registered.operation_id,
            State::Registered,
            None,
            Phase::Action,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    store
        .record_transition(
            registered.operation_id,
            State::Dispatching,
            Some(Phase::Action),
            evidence(State::ServiceAccepted),
            &receiving,
        )
        .await?;
    assert!(
        number(
            &db,
            "SELECT used_bytes AS n FROM control_operation_capacity",
            "n"
        )
        .await?
            < used
    );
    assert_eq!(
        number(
            &db,
            "SELECT used_operations AS n FROM control_operation_capacity",
            "n"
        )
        .await?,
        1
    );
    capacity.max_operations = 1;
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&request("count-full", "object:8"), &receiving)?,
                &capacity,
                &receiving
            )
            .await,
        Err(ControlError::CapacityExhausted)
    ));
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&request("reserved", "object:7"), &receiving)?,
                &capacity,
                &receiving
            )
            .await?,
        RegistrationOutcome::Existing(_)
    ));
    Ok(())
}

#[tokio::test]
async fn audit_and_identity_cannot_be_erased_or_mutated_outside_append_transition(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let registered = operation(
        store
            .register(
                sqlite::control_registration(&request("immutable", "object:7"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    for sql in [
        "DELETE FROM control_operation",
        "DELETE FROM control_operation_event",
        "UPDATE control_operation_event SET reason='rewrite'",
        "UPDATE control_operation SET state='dispatching'",
        "UPDATE control_operation SET principal='impostor'",
        "UPDATE control_operation SET event_count=99",
        "DELETE FROM control_operation_capacity",
    ] {
        assert!(
            execute(&db, sql).await.is_err(),
            "accepted audit mutation: {sql}"
        );
    }
    fixture.installed.close().await?;
    InstalledSqlite::initialize_at(&fixture.directory().path().join("control.db")).await?;
    assert_eq!(
        observed_events(&db, registered.operation_id).await?.len(),
        1
    );
    assert_eq!(
        number(
            &db,
            "SELECT used_operations AS n FROM control_operation_capacity",
            "n"
        )
        .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn canonical_order_and_individual_request_work_limits_are_enforced(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let mut first = request("canonical", "object:7");
    first.client_request = serde_json::from_str(r#"{"b":2,"a":{"y":1,"x":0}}"#)?;
    let registered = operation(
        store
            .register(
                sqlite::control_registration(&first, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    first.operation_id = Uuid::new_v4();
    first.client_request = serde_json::from_str(r#"{"a":{"x":0,"y":1},"b":2}"#)?;
    assert_eq!(
        operation(
            store
                .register(
                    sqlite::control_registration(&first, &receiving)?,
                    &limits(),
                    &receiving
                )
                .await?
        )
        .operation_id,
        registered.operation_id
    );
    let mut capacity = limits();
    capacity.max_request_bytes = 1024;
    capacity.max_binding_bytes = 1024;
    capacity.max_json_depth = 3;
    capacity.max_json_nodes = 16;
    let mut oversized = request("combined", "object:8");
    oversized.client_request = json!({"v":"x".repeat(600)});
    oversized.target_snapshot = json!({"v":"y".repeat(600)});
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&oversized, &receiving)?,
                &capacity,
                &receiving
            )
            .await,
        Err(ControlError::InvalidInput(_))
    ));
    let mut deep = request("deep", "object:8");
    deep.client_request = json!({"a":{"b":{"c":true}}});
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&deep, &receiving)?,
                &capacity,
                &receiving
            )
            .await,
        Err(ControlError::InvalidInput(_))
    ));
    let mut wide = request("wide", "object:8");
    wide.client_request = json!({"a":vec![0;17]});
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&wide, &receiving)?,
                &capacity,
                &receiving
            )
            .await,
        Err(ControlError::InvalidInput(_))
    ));
    assert_eq!(
        number(
            &db,
            "SELECT used_operations AS n FROM control_operation_capacity",
            "n"
        )
        .await?,
        1
    );
    let serialized = serde_json::to_value(&*registered)?;
    assert!(serialized["configurationRevision"].is_string());
    assert!(serialized["eventCount"].is_string());
    Ok(())
}

#[tokio::test]
async fn selection_cancel_has_its_own_grant_and_cannot_release_without_protocol_evidence(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let registered = operation(
        store
            .register(
                sqlite::control_registration(&request("cancel", "object:7"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let id = registered.operation_id;
    assert!(store
        .record_dispatch(
            id,
            State::Registered,
            None,
            Phase::Cancel,
            Dispatch::default(),
            &receiving
        )
        .await
        .is_err());
    store
        .record_dispatch(
            id,
            State::Registered,
            None,
            Phase::Select,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    assert!(store
        .record_transition(
            id,
            State::Dispatching,
            Some(Phase::Select),
            evidence(State::ServiceAccepted),
            &receiving
        )
        .await
        .is_err());
    store
        .record_transition(
            id,
            State::Dispatching,
            Some(Phase::Select),
            evidence(State::Selected),
            &receiving,
        )
        .await?;
    assert!(store
        .record_transition(
            id,
            State::Selected,
            Some(Phase::Select),
            evidence(State::Expired),
            &receiving
        )
        .await
        .is_err());
    store
        .record_dispatch(
            id,
            State::Selected,
            Some(Phase::Select),
            Phase::Cancel,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    assert!(store
        .record_transition(
            id,
            State::Dispatching,
            Some(Phase::Cancel),
            ControlTransition {
                state: State::Cancelled,
                reason: "Unverified local timeout".into(),
                evidence: None,
            },
            &receiving
        )
        .await
        .is_err());
    assert!(channel_occupied(&db, 1).await?);
    store
        .record_transition(
            id,
            State::Dispatching,
            Some(Phase::Cancel),
            evidence(State::Cancelled),
            &receiving,
        )
        .await?;
    assert!(!channel_occupied(&db, 1).await?);
    assert_eq!(observed_events(&db, id).await?.len(), 5);
    Ok(())
}

#[tokio::test]
async fn late_cancel_response_resolves_only_its_selected_granted_operation(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let operation = operation(
        store
            .register(
                sqlite::control_registration(
                    &request("late-cancel", "object:late-cancel"),
                    &receiving,
                )?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let id = operation.operation_id;
    store
        .record_dispatch(
            id,
            State::Registered,
            None,
            Phase::Select,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    store
        .record_transition(
            id,
            State::Dispatching,
            Some(Phase::Select),
            evidence(State::Selected),
            &receiving,
        )
        .await?;
    store
        .record_dispatch(
            id,
            State::Selected,
            Some(Phase::Select),
            Phase::Cancel,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    store
        .record_transition(
            id,
            State::Dispatching,
            Some(Phase::Cancel),
            evidence(State::Indeterminate),
            &receiving,
        )
        .await?;
    assert!(store
        .reconcile_unresolved(
            id,
            ControlReconciliation::VerifiedCompletion {
                state: State::Cancelled,
                reason: "Forged termination kind".into(),
                evidence: json!({"service":"CancelAccepted"}),
            },
            &receiving,
        )
        .await
        .is_err());
    let resolved = store
        .reconcile_unresolved(
            id,
            ControlReconciliation::VerifiedCancelResponse {
                reason: "Original association confirmed Cancel".into(),
                evidence: json!({"service":"CancelAccepted","invokeId":17}),
            },
            &receiving,
        )
        .await?;
    assert_eq!(resolved.state, State::Cancelled);
    assert!(!channel_occupied(&db, 1).await?);
    assert!(observed_events(&db, id)
        .await?
        .iter()
        .any(|event| event.state == State::Indeterminate));
    Ok(())
}

#[tokio::test]
async fn operate_many_retains_each_result_until_a_separate_cancel_grant(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    for (label, select, requires_termination) in [
        ("normal", Phase::Select, false),
        ("enhanced", Phase::SelectWithValue, true),
    ] {
        let mut input = request(label, &format!("object:{label}"));
        input.binding.requires_termination = requires_termination;
        input.binding.requires_release = true;
        let registered = operation(
            store
                .register(
                    sqlite::control_registration(&input, &receiving)?,
                    &limits(),
                    &receiving,
                )
                .await?,
        );
        let id = registered.operation_id;
        store
            .record_dispatch(
                id,
                State::Registered,
                None,
                select,
                Dispatch::default(),
                &receiving,
            )
            .await?;
        store
            .record_transition(
                id,
                State::Dispatching,
                Some(select),
                evidence(State::Selected),
                &receiving,
            )
            .await?;
        store
            .record_dispatch(
                id,
                State::Selected,
                Some(select),
                Phase::Operate,
                Dispatch::default(),
                &receiving,
            )
            .await?;
        if requires_termination {
            store
                .record_transition(
                    id,
                    State::Dispatching,
                    Some(Phase::Operate),
                    evidence(State::AwaitingTermination),
                    &receiving,
                )
                .await?;
        }
        let result = if requires_termination {
            ControlOutcome::ProtocolSucceeded {
                evidence: json!({"termination":"matched"}),
                response: None,
            }
        } else {
            ControlOutcome::ServiceAccepted {
                response: Some(json!({"service":"OperateAccepted"})),
            }
        };
        let terminal = if requires_termination {
            State::ProtocolSucceeded
        } else {
            State::ServiceAccepted
        };
        let source = if requires_termination {
            State::AwaitingTermination
        } else {
            State::Dispatching
        };
        store
            .record_transition(
                id,
                source,
                Some(Phase::Operate),
                ControlTransition {
                    state: State::ReleasePending,
                    reason: "Operate result retained under remote selection".into(),
                    evidence: Some(json!({"operateOutcome":result})),
                },
                &receiving,
            )
            .await?;
        assert_eq!(store.retained_outcome_state(id).await?, terminal);
        assert!(channel_occupied(&db, 1).await?);
        assert!(store
            .record_transition(
                id,
                State::ReleasePending,
                Some(Phase::Operate),
                evidence(terminal),
                &receiving,
            )
            .await
            .is_err());
        store
            .record_dispatch(
                id,
                State::ReleasePending,
                Some(Phase::Operate),
                Phase::Cancel,
                Dispatch::default(),
                &receiving,
            )
            .await?;
        store
            .record_transition(
                id,
                State::Dispatching,
                Some(Phase::Cancel),
                ControlTransition {
                    state: terminal,
                    reason: "Cancel released selected object".into(),
                    evidence: Some(json!({"cancel":"accepted"})),
                },
                &receiving,
            )
            .await?;
        assert!(!channel_occupied(&db, 1).await?);
    }
    Ok(())
}

#[tokio::test]
async fn late_operate_many_result_retains_occupancy_without_authorizing_cancel(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let mut input = request("late-release", "object:late-release");
    input.binding.requires_release = true;
    let registered = operation(
        store
            .register(
                sqlite::control_registration(&input, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let id = registered.operation_id;
    store
        .record_dispatch(
            id,
            State::Registered,
            None,
            Phase::SelectWithValue,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    store
        .record_transition(
            id,
            State::Dispatching,
            Some(Phase::SelectWithValue),
            evidence(State::Selected),
            &receiving,
        )
        .await?;
    store
        .record_dispatch(
            id,
            State::Selected,
            Some(Phase::SelectWithValue),
            Phase::Operate,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    store
        .record_transition(
            id,
            State::Dispatching,
            Some(Phase::Operate),
            evidence(State::AwaitingTermination),
            &receiving,
        )
        .await?;
    store
        .record_transition(
            id,
            State::AwaitingTermination,
            Some(Phase::Operate),
            evidence(State::Indeterminate),
            &receiving,
        )
        .await?;
    let retained = store
        .reconcile_unresolved(
            id,
            ControlReconciliation::VerifiedRetainedOutcome {
                reason: "Late negative termination, selection remains".into(),
                evidence: json!({"operateOutcome":ControlOutcome::ProtocolRejected {
                    evidence:json!({"termination":"negative"})
                }}),
            },
            &receiving,
        )
        .await?;
    assert_eq!(retained.state, State::ReleasePendingLate);
    assert!(store
        .record_dispatch(
            id,
            State::ReleasePendingLate,
            Some(Phase::Operate),
            Phase::Cancel,
            Dispatch::default(),
            &receiving
        )
        .await
        .is_err());
    assert!(channel_occupied(&db, 1).await?);
    store
        .reconcile_unresolved(
            id,
            ControlReconciliation::Operator {
                principal: "engineer:1".into(),
                reason: "Physical selection independently cleared".into(),
                evidence: json!({"fieldVerification":"confirmed"}),
            },
            &receiving,
        )
        .await?;
    assert!(!channel_occupied(&db, 1).await?);
    Ok(())
}

#[tokio::test]
async fn late_cancel_response_releases_only_the_original_retained_result(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    for (label, select, enhanced) in [
        ("normal-late-cancel", Phase::Select, false),
        ("enhanced-late-cancel", Phase::SelectWithValue, true),
    ] {
        let mut input = request(label, &format!("object:{label}"));
        input.binding.requires_termination = enhanced;
        input.binding.requires_release = true;
        let registered = operation(
            store
                .register(
                    sqlite::control_registration(&input, &receiving)?,
                    &limits(),
                    &receiving,
                )
                .await?,
        );
        let id = registered.operation_id;
        store
            .record_dispatch(
                id,
                State::Registered,
                None,
                select,
                Dispatch::default(),
                &receiving,
            )
            .await?;
        store
            .record_transition(
                id,
                State::Dispatching,
                Some(select),
                evidence(State::Selected),
                &receiving,
            )
            .await?;
        store
            .record_dispatch(
                id,
                State::Selected,
                Some(select),
                Phase::Operate,
                Dispatch::default(),
                &receiving,
            )
            .await?;
        if enhanced {
            store
                .record_transition(
                    id,
                    State::Dispatching,
                    Some(Phase::Operate),
                    evidence(State::AwaitingTermination),
                    &receiving,
                )
                .await?;
        }
        let outcome = if enhanced {
            ControlOutcome::ProtocolRejected {
                evidence: json!({"termination":"negative"}),
            }
        } else {
            ControlOutcome::ServiceAccepted {
                response: Some(json!({"write":"accepted"})),
            }
        };
        let terminal = if enhanced {
            State::ProtocolRejected
        } else {
            State::ServiceAccepted
        };
        store
            .record_transition(
                id,
                if enhanced {
                    State::AwaitingTermination
                } else {
                    State::Dispatching
                },
                Some(Phase::Operate),
                ControlTransition {
                    state: State::ReleasePending,
                    reason: "Correlated Operate result retains selection".into(),
                    evidence: Some(json!({"operateOutcome":outcome})),
                },
                &receiving,
            )
            .await?;
        store
            .record_dispatch(
                id,
                State::ReleasePending,
                Some(Phase::Operate),
                Phase::Cancel,
                Dispatch::default(),
                &receiving,
            )
            .await?;
        store
            .record_transition(
                id,
                State::Dispatching,
                Some(Phase::Cancel),
                evidence(State::Indeterminate),
                &receiving,
            )
            .await?;
        assert!(channel_occupied(&db, 1).await?);
        assert!(store
            .reconcile_unresolved(
                id,
                ControlReconciliation::VerifiedCompletion {
                    state: State::ProtocolSucceeded,
                    reason: "forged termination after Cancel".into(),
                    evidence: json!({"forged":true}),
                },
                &receiving,
            )
            .await
            .is_err());
        assert!(store
            .reconcile_unresolved(
                id,
                ControlReconciliation::VerifiedReleaseResponse {
                    state: State::ProtocolSucceeded,
                    reason: "wrong retained result".into(),
                    evidence: json!({"cancel":"accepted"}),
                },
                &receiving,
            )
            .await
            .is_err());
        let released = store
            .reconcile_unresolved(
                id,
                ControlReconciliation::VerifiedReleaseResponse {
                    state: terminal,
                    reason: "Original association confirmed Cancel".into(),
                    evidence: json!({"cancel":"accepted","operateResultState":terminal}),
                },
                &receiving,
            )
            .await?;
        assert_eq!(released.state, terminal);
        assert!(!channel_occupied(&db, 1).await?);
        assert!(observed_events(&db, id)
            .await?
            .iter()
            .any(|event| event.state == State::Indeterminate));
    }
    Ok(())
}

#[tokio::test]
async fn verified_security_model_prevents_service_acceptance_from_completing_enhanced_control(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let mut normal = request("normal", "object:normal");
    normal.binding.requires_termination = false;
    let normal = operation(
        store
            .register(
                sqlite::control_registration(&normal, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let enhanced = operation(
        store
            .register(
                sqlite::control_registration(&request("enhanced", "object:enhanced"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    for value in [&normal, &enhanced] {
        store
            .record_dispatch(
                value.operation_id,
                State::Registered,
                None,
                Phase::Operate,
                Dispatch::default(),
                &receiving,
            )
            .await?;
    }
    assert!(store
        .record_transition(
            enhanced.operation_id,
            State::Dispatching,
            Some(Phase::Operate),
            evidence(State::ServiceAccepted),
            &receiving
        )
        .await
        .is_err());
    assert!(
        execute(&db, "UPDATE control_operation SET requires_termination=0")
            .await
            .is_err()
    );
    assert!(execute(&db, &format!("INSERT INTO control_operation_event(operation_id,sequence,previous_state,state,phase,phase_mask,reason,recorded_at,encoded_bytes) VALUES('{}',3,'dispatching','serviceAccepted','operate',16,'ordinary positive response',CURRENT_TIMESTAMP,128)", enhanced.operation_id)).await.is_err());
    store
        .record_transition(
            normal.operation_id,
            State::Dispatching,
            Some(Phase::Operate),
            evidence(State::ServiceAccepted),
            &receiving,
        )
        .await?;
    assert!(channel_occupied(&db, 1).await?);
    store
        .record_transition(
            enhanced.operation_id,
            State::Dispatching,
            Some(Phase::Operate),
            evidence(State::AwaitingTermination),
            &receiving,
        )
        .await?;
    store
        .record_transition(
            enhanced.operation_id,
            State::AwaitingTermination,
            Some(Phase::Operate),
            evidence(State::ProtocolSucceeded),
            &receiving,
        )
        .await?;
    assert!(!channel_occupied(&db, 1).await?);
    Ok(())
}

#[tokio::test]
async fn failed_registration_rolls_back_identity_occupancy_capacity_and_initial_audit_together(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let initial_bytes = number(
        &db,
        "SELECT used_bytes AS n FROM control_operation_capacity",
        "n",
    )
    .await?;
    let mut missing_channel = request("missing-channel", "object:7");
    missing_channel.channel_id = 999;
    let id = missing_channel.operation_id;
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&missing_channel, &receiving)?,
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::RouteBindingUnverified(7))
    ));
    assert!(observed_operation(&db, id).await?.is_none());
    let mut insufficient_event = limits();
    insufficient_event.max_event_bytes = 16;
    assert!(store
        .register(
            sqlite::control_registration(&request("insufficient-audit", "object:7"), &receiving)?,
            &insufficient_event,
            &receiving
        )
        .await
        .is_err());
    for table in [
        "control_operation",
        "control_operation_event",
        "control_operation_occupancy",
    ] {
        assert_eq!(
            number(&db, &format!("SELECT COUNT(*) AS n FROM {table}"), "n").await?,
            0
        );
    }
    assert_eq!(
        number(
            &db,
            "SELECT used_operations AS n FROM control_operation_capacity",
            "n"
        )
        .await?,
        0
    );
    assert_eq!(
        number(
            &db,
            "SELECT used_bytes AS n FROM control_operation_capacity",
            "n"
        )
        .await?,
        initial_bytes
    );
    Ok(())
}

#[tokio::test]
async fn stronger_verified_outcomes_are_allowed_when_termination_is_not_required(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    for wait in [false, true] {
        let mut input = request(
            if wait {
                "wait-stronger"
            } else {
                "direct-stronger"
            },
            "object:7",
        );
        input.binding.requires_termination = false;
        let operation = operation(
            store
                .register(
                    sqlite::control_registration(&input, &receiving)?,
                    &limits(),
                    &receiving,
                )
                .await?,
        );
        store
            .record_dispatch(
                operation.operation_id,
                State::Registered,
                None,
                Phase::Operate,
                Dispatch::default(),
                &receiving,
            )
            .await?;
        let expected = if wait {
            store
                .record_transition(
                    operation.operation_id,
                    State::Dispatching,
                    Some(Phase::Operate),
                    evidence(State::AwaitingTermination),
                    &receiving,
                )
                .await?;
            State::AwaitingTermination
        } else {
            State::Dispatching
        };
        store
            .record_transition(
                operation.operation_id,
                expected,
                Some(Phase::Operate),
                evidence(State::ProtocolSucceeded),
                &receiving,
            )
            .await?;
        assert!(!channel_occupied(&db, 1).await?);
    }
    Ok(())
}

#[tokio::test]
async fn driver_contract_violation_before_a_grant_is_unknown_and_only_operator_resolvable(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let operation = operation(
        store
            .register(
                sqlite::control_registration(&request("broken-driver", "object:7"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let id = operation.operation_id;
    assert!(store
        .record_transition(
            id,
            State::Registered,
            None,
            ControlTransition {
                state: State::Indeterminate,
                reason: "driver skipped dispatch permission".into(),
                evidence: None,
            },
            &receiving
        )
        .await
        .is_err());
    store.record_transition(id,
        State::Registered,
        None,
        ControlTransition {
            state: State::Indeterminate,
            reason: "driver returned a result without requesting durable dispatch permission"
                .into(),
            evidence: Some(
                json!({"contractViolation":"missingSendGrant","claimedOutcome":"serviceAccepted"}),
            ),
        },
        &receiving,
    )
    .await?;
    let unknown = observed_operation(&db, id)
        .await?
        .ok_or("missing unknown")?;
    assert_eq!(unknown.phase, None);
    assert_eq!(unknown.phase_mask, 0);
    assert!(channel_occupied(&db, 1).await?);
    for state in [State::ProtocolSucceeded, State::ProtocolRejected] {
        assert!(store
            .reconcile_unresolved(
                id,
                ControlReconciliation::VerifiedCompletion {
                    state,
                    reason: "cannot correlate a grant that never existed".into(),
                    evidence: json!({"ctlNum":17}),
                },
                &receiving
            )
            .await
            .is_err());
    }
    fixture.installed.close().await?;
    let installed =
        InstalledSqlite::open_at(&fixture.directory().path().join("control.db")).await?;
    assert_eq!(
        installed
            .control_recovery()
            .recover_after_restart(Utc::now(), &receiving)
            .await?
            .indeterminate,
        0
    );
    installed
        .control_operations()
        .reconcile_unresolved(
            id,
            ControlReconciliation::Operator {
                principal: "user:supervisor".into(),
                reason: "Physically verified object and disabled faulty driver".into(),
                evidence: json!({"inspection":"inspection-7"}),
            },
            &receiving,
        )
        .await?;
    let events = observed_events(&db, id).await?;
    assert_eq!(events.len(), 3);
    assert_eq!(events[1].state, State::Indeterminate);
    assert!(events.iter().all(|event| event.phase.is_none()));
    installed.close().await?;
    Ok(())
}

#[tokio::test]
async fn changed_policy_cannot_use_a_previous_authorization_decision_to_grant_sending(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    execute(&db, "INSERT INTO user(id,username,password,nickname,status) VALUES(42,'operator','not-used-in-this-dispatch-test','Operator',0)").await?;
    execute(
        &db,
        "UPDATE auth_user_state SET bootstrap_required=0 WHERE user_id=42",
    )
    .await?;
    let mut registration = request("policy-race", "object-policy-race");
    registration.principal = "user:42".into();
    let session_id = Uuid::new_v4();
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO auth_session VALUES(?,?,42,1,unixepoch(),unixepoch()+3600,NULL)",
        [
            session_id.to_string().into(),
            Uuid::new_v4().to_string().into(),
        ],
    ))
    .await?;
    registration.session = Some(ControlRegistrationSession {
        session_id,
        user_id: 42,
        credential_generation: 1,
    });
    let id = registration.operation_id;
    store
        .register(
            sqlite::control_registration(&registration, &receiving)?,
            &limits(),
            &receiving,
        )
        .await?;
    let revision = observed_policy_revision(&db).await?;
    let witness = DispatchAuthorization {
        user_id: 42,
        credential_generation: 1,
        policy_revision: revision,
    };
    execute(
        &db,
        "INSERT INTO role(id,name,code,status) VALUES(7,'Operator','OPERATOR',1)",
    )
    .await?;
    assert!(
        store
            .record_dispatch(
                id,
                State::Registered,
                None,
                Phase::Select,
                Dispatch {
                    authorization: Some(witness),
                    baselines: Vec::new()
                },
                &receiving
            )
            .await
            .is_err(),
        "a stale authorization revision must not grant a send"
    );
    assert_eq!(
        observed_operation(&db, id)
            .await?
            .ok_or("operation missing")?
            .state,
        State::Registered
    );
    let revision = observed_policy_revision(&db).await?;
    let witness = DispatchAuthorization {
        policy_revision: revision,
        ..witness
    };
    execute(&db, "UPDATE auth_session SET revoked_at=unixepoch()").await?;
    store
        .record_dispatch(
            id,
            State::Registered,
            None,
            Phase::Select,
            Dispatch {
                authorization: Some(witness),
                baselines: Vec::new(),
            },
            &receiving,
        )
        .await?;
    let mut late = request("after-logout", "another-object");
    late.principal = "user:42".into();
    late.session = Some(ControlRegistrationSession {
        session_id,
        user_id: 42,
        credential_generation: 1,
    });
    assert!(
        store
            .register(
                sqlite::control_registration(&late, &receiving)?,
                &limits(),
                &receiving
            )
            .await
            .is_err(),
        "logout must reject a new registration while preserving the existing one"
    );
    Ok(())
}
