//! Real SQLite persistence, concurrency, crash recovery and immutable audit tests.

#[path = "control_operation/physical_authority.rs"]
mod physical_authority;

#[path = "control_operation/partial_outcome.rs"]
mod partial_outcome;

#[path = "control_operation/completion_evidence.rs"]
mod completion_evidence;

#[path = "control_operation/driver_artifact.rs"]
mod driver_artifact;

#[path = "control_operation/principal_idempotency.rs"]
mod principal_idempotency;

#[path = "control_operation/discovery.rs"]
mod discovery;

#[path = "control_operation/operator_cancellation.rs"]
mod operator_cancellation;

use chrono::{Duration, Utc};
use ng_gateway_models::domain::control::{
    ControlCapacity, ControlOperation, ControlReconciliation, ControlRegistration,
    ControlRouteProposal, ControlTransition, ControlVerification,
};
use ng_gateway_repository::{
    control_authority::ControlAuthorityRepository as Authorities,
    control_operation::{
        ControlError, ControlOperationRepository as Repository, RegistrationOutcome,
    },
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use ng_gateway_sdk::{
    control::{ControlOutcome, ControlSendPhase as Phase},
    control_binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    control_operation::ControlOperationState as State,
};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, DbErr,
    Statement, TransactionTrait,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{error::Error, path::Path};
use tempfile::TempDir;
use uuid::Uuid;

fn limits() -> ControlCapacity {
    ControlCapacity {
        max_operations: 100,
        max_bytes: 16 * 1024 * 1024,
        max_event_bytes: 128 * 1024,
        max_request_bytes: 128 * 1024,
        max_json_depth: 32,
        max_json_nodes: 4096,
        max_footprints: 64,
        max_binding_bytes: 16 * 1024,
    }
}

fn authority_id() -> PhysicalAuthorityId {
    PhysicalAuthorityId::try_from(Uuid::from_u128(7)).expect("fixture authority UUID is non-nil")
}

fn verification() -> ControlVerification {
    ControlVerification {
        principal: "engineer:1".into(),
        reason: "Verified physical test fixture and its route aliases".into(),
        evidence: json!({"physicalAsset":"ied-test-7","verification":"independent fixture inspection"}),
    }
}

async fn remove_channel_one(
    db: &DatabaseConnection,
    receiving: &Shared<DataLease>,
) -> Result<(), Box<dyn Error>> {
    let transaction = db.begin().await?;
    Authorities::remove_routes(
        &transaction,
        &[7],
        "engineer:1",
        "Remove the disconnected test route",
        &limits(),
        receiving,
    )
    .await?;
    execute(&transaction, "DELETE FROM channel WHERE id=1").await?;
    transaction.commit().await?;
    Ok(())
}

fn request(key: &str, target: &str) -> ControlRegistration {
    ControlRegistration {
        session: None,
        operation_id: Uuid::new_v4(),
        principal: "app:42".into(),
        scope: "http:point-write".into(),
        idempotency_key: key.into(),
        client_request: json!({"pointId":7,"value":{"type":"bool","value":true}}),
        target_snapshot: json!({"pointId":7,"objectReference":"IED/CSWI1.Pos"}),
        channel_id: 1,
        device_id: 7,
        authority_binding_revision: 2,
        binding: ControlBinding {
            authority_id: authority_id(),
            footprints: vec![ControlFootprint::Object {
                space: "test-objects".into(),
                key: target.into(),
            }],
            requires_termination: true,
            requires_release: false,
        },
        configuration_revision: 1,
        deadline: Utc::now() + Duration::minutes(5),
    }
}

async fn execute<C: ConnectionTrait>(db: &C, sql: &str) -> Result<(), DbErr> {
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        sql.to_owned(),
    ))
    .await?;
    Ok(())
}

async fn connection(path: &Path) -> Result<DatabaseConnection, DbErr> {
    let mut options = ConnectOptions::new(format!("sqlite://{}?mode=rwc", path.display()));
    options.max_connections(1).sqlx_logging(false);
    let db = Database::connect(options).await?;
    execute(&db, "PRAGMA foreign_keys=ON").await?;
    execute(&db, "PRAGMA busy_timeout=5000").await?;
    Ok(db)
}

struct DatabaseFixture {
    directory: TempDir,
    db: DatabaseConnection,
    receiving: Shared<DataLease>,
}

impl DatabaseFixture {
    fn connection(&self) -> DatabaseConnection {
        self.db.clone()
    }

    fn directory(&self) -> &TempDir {
        &self.directory
    }
}

async fn database() -> Result<DatabaseFixture, Box<dyn Error>> {
    let directory = TempDir::new()?;
    let db = connection(&directory.path().join("control.db")).await?;
    // One original receiving domain belongs to this existing database fixture.
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    ng_gateway_storage::boot::initialize(&db).await?;
    for id in [1, 2] {
        let bytes = format!("fixture-driver-image-{id}");
        let checksum = hex::encode(Sha256::digest(bytes.as_bytes()));
        db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(?,?,?,0,'0.0.0-boot',?, ?,2,1,?, ?,?,'{}')",
            vec![id.into(),format!("fixture-{id}").into(),format!("fixture-protocol-{id}").into(),ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.into(),ng_gateway_sdk::sdk::SDK_VERSION.into(),
                (bytes.len() as i64).into(),format!("/fixture/driver-{id}").into(),checksum.into()],
        )).await?;
    }
    execute(&db, "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'channel-1','{}','{}'),(2,1,'channel-2','{}','{}')").await?;
    execute(&db, "INSERT INTO device(id,channel_id,device_name,device_type,driver_config) VALUES(7,1,'device-7','fixture','{}'),(8,2,'device-8','fixture','{}')").await?;
    Authorities::create(
        &db,
        authority_id(),
        "test physical IED".into(),
        "engineer:1",
        &limits(),
        &receiving,
    )
    .await?;
    Authorities::verify(
        &db,
        authority_id(),
        1,
        verification(),
        &limits(),
        &receiving,
    )
    .await?;
    for (channel_id, device_id) in [(1, 7), (2, 8)] {
        Authorities::propose_route(
            &db,
            ControlRouteProposal {
                authority_id: authority_id(),
                channel_id,
                device_id,
                expected_revision: None,
                route_snapshot: json!({"verifiedAccessPoint":channel_id}),
            },
            "engineer:1",
            "Declare a route alias",
            &limits(),
            &receiving,
        )
        .await?;
        Authorities::verify_route(&db, device_id, 1, verification(), &limits(), &receiving).await?;
    }
    Ok(DatabaseFixture {
        directory,
        db,
        receiving,
    })
}

fn operation(outcome: RegistrationOutcome) -> BackingOwner<ControlOperation, ByteLease> {
    match outcome {
        RegistrationOutcome::Created(value) | RegistrationOutcome::Existing(value) => value,
    }
}

fn evidence(state: State) -> ControlTransition {
    ControlTransition {
        state,
        reason: "Correlated test protocol response".into(),
        evidence: Some(json!({"association":1,"ctlNum":17})),
    }
}

async fn number(db: &DatabaseConnection, sql: &str, column: &str) -> Result<i64, Box<dyn Error>> {
    Ok(db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            sql.to_owned(),
        ))
        .await?
        .ok_or("missing scalar row")?
        .try_get("", column)?)
}

#[tokio::test]
async fn concurrent_idempotency_is_atomic_and_excludes_server_derived_fields(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let directory = fixture.directory();
    let db = fixture.connection();
    let other = connection(&directory.path().join("control.db")).await?;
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
        Repository::register(&db, &first, &capacity, &receiving),
        Repository::register(&other, &retry, &capacity, &receiving)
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
    assert_eq!(
        Repository::get_events(&db, one.operation_id).await?.len(),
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
    let mut conflict = first;
    conflict.client_request = json!({"pointId":7,"value":false});
    assert!(matches!(
        Repository::register(&db, &conflict, &capacity, &receiving).await,
        Err(ControlError::IdempotencyConflict)
    ));
    let mut collision = request("different-key", "object:8");
    collision.operation_id = one.operation_id;
    assert!(matches!(
        Repository::register(&db, &collision, &capacity, &receiving).await,
        Err(ControlError::OperationIdConflict(_))
    ));
    Ok(())
}

#[tokio::test]
async fn object_occupancy_blocks_competing_requests_and_channel_deletion(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let first = operation(
        Repository::register(&db, &request("one", "object:7"), &limits(), &receiving).await?,
    );
    assert!(
        matches!(Repository::register(&db,&request("two","object:7"),&limits(), &receiving).await,Err(ControlError::TargetBusy{operation_id,..}) if operation_id==first.operation_id)
    );
    let separate = operation(
        Repository::register(&db, &request("three", "object:8"), &limits(), &receiving).await?,
    );
    assert!(Repository::has_unresolved_channel(&db, 1).await?);
    assert!(execute(&db, "DELETE FROM channel WHERE id=1")
        .await
        .is_err());
    assert!(execute(&db, "DELETE FROM control_operation_occupancy")
        .await
        .is_err());
    for value in [first, separate] {
        Repository::record_transition(
            &db,
            value.operation_id,
            State::Registered,
            None,
            evidence(State::Cancelled),
            &receiving,
        )
        .await?;
    }
    assert!(!Repository::has_unresolved_channel(&db, 1).await?);
    remove_channel_one(&db, &receiving).await?;
    assert_eq!(
        number(&db, "SELECT COUNT(*) AS n FROM control_operation", "n").await?,
        2
    );
    assert_eq!(
        number(
            &db,
            "SELECT COUNT(*) AS n FROM control_operation_event",
            "n"
        )
        .await?,
        4
    );
    Ok(())
}

#[tokio::test]
async fn dispatch_cas_grants_once_and_sbo_unknown_history_has_the_reserved_complete_path(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let operation = operation(
        Repository::register(&db, &request("sbo", "object:7"), &limits(), &receiving).await?,
    );
    let id = operation.operation_id;
    let (one, two) = tokio::join!(
        Repository::record_dispatch(
            &db,
            id,
            State::Registered,
            None,
            Phase::Select,
            None,
            &receiving
        ),
        Repository::record_dispatch(
            &db,
            id,
            State::Registered,
            None,
            Phase::Select,
            None,
            &receiving
        )
    );
    assert_eq!(usize::from(one.is_ok()) + usize::from(two.is_ok()), 1);
    assert!(matches!(
        if one.is_err() { one } else { two },
        Err(ControlError::StateConflict { .. })
    ));
    assert!(Repository::record_transition(
        &db,
        id,
        State::Dispatching,
        Some(Phase::Select),
        evidence(State::Dispatching),
        &receiving
    )
    .await
    .is_err());
    Repository::record_transition(
        &db,
        id,
        State::Dispatching,
        Some(Phase::Select),
        evidence(State::Selected),
        &receiving,
    )
    .await?;
    assert!(matches!(
        Repository::record_dispatch(
            &db,
            id,
            State::Selected,
            Some(Phase::SelectWithValue),
            Phase::Operate,
            None,
            &receiving
        )
        .await,
        Err(ControlError::StateConflict { .. })
    ));
    assert!(Repository::record_dispatch(
        &db,
        id,
        State::Selected,
        Some(Phase::Select),
        Phase::Select,
        None,
        &receiving
    )
    .await
    .is_err());
    Repository::record_dispatch(
        &db,
        id,
        State::Selected,
        Some(Phase::Select),
        Phase::Operate,
        None,
        &receiving,
    )
    .await?;
    assert!(Repository::record_transition(
        &db,
        id,
        State::Dispatching,
        Some(Phase::Operate),
        evidence(State::FailedBeforeDispatch),
        &receiving
    )
    .await
    .is_err());
    Repository::record_transition(
        &db,
        id,
        State::Dispatching,
        Some(Phase::Operate),
        evidence(State::AwaitingTermination),
        &receiving,
    )
    .await?;
    Repository::record_transition(
        &db,
        id,
        State::AwaitingTermination,
        Some(Phase::Operate),
        evidence(State::Indeterminate),
        &receiving,
    )
    .await?;
    assert!(Repository::record_transition(
        &db,
        id,
        State::Indeterminate,
        Some(Phase::Operate),
        evidence(State::ProtocolSucceeded),
        &receiving
    )
    .await
    .is_err());
    let resolved = Repository::reconcile_unresolved(
        &db,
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
    let events = Repository::get_events(&db, id).await?;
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
    assert!(!Repository::has_unresolved_channel(&db, 1).await?);
    let completed = Repository::record_completion_evidence(
        &db,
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
    let registered = operation(
        Repository::register(
            &db,
            &request("registered", "object:1"),
            &limits(),
            &receiving,
        )
        .await?,
    );
    let mut expired_request = request("expired", "object:2");
    expired_request.deadline = Utc::now() + Duration::seconds(1);
    let expired =
        operation(Repository::register(&db, &expired_request, &limits(), &receiving).await?);
    let selected = operation(
        Repository::register(&db, &request("selected", "object:3"), &limits(), &receiving).await?,
    );
    Repository::record_dispatch(
        &db,
        selected.operation_id,
        State::Registered,
        None,
        Phase::SelectWithValue,
        None,
        &receiving,
    )
    .await?;
    Repository::record_transition(
        &db,
        selected.operation_id,
        State::Dispatching,
        Some(Phase::SelectWithValue),
        evidence(State::Selected),
        &receiving,
    )
    .await?;
    let dispatching = operation(
        Repository::register(
            &db,
            &request("dispatching", "object:4"),
            &limits(),
            &receiving,
        )
        .await?,
    );
    Repository::record_dispatch(
        &db,
        dispatching.operation_id,
        State::Registered,
        None,
        Phase::ParameterWrite,
        None,
        &receiving,
    )
    .await?;
    let awaiting = operation(
        Repository::register(&db, &request("awaiting", "object:5"), &limits(), &receiving).await?,
    );
    Repository::record_dispatch(
        &db,
        awaiting.operation_id,
        State::Registered,
        None,
        Phase::Operate,
        None,
        &receiving,
    )
    .await?;
    Repository::record_transition(
        &db,
        awaiting.operation_id,
        State::Dispatching,
        Some(Phase::Operate),
        evidence(State::AwaitingTermination),
        &receiving,
    )
    .await?;
    db.close().await?;
    let db = connection(&directory.path().join("control.db")).await?;
    let summary =
        Repository::recover_after_restart(&db, Utc::now() + Duration::seconds(2), &receiving)
            .await?;
    assert_eq!(
        (summary.cancelled, summary.expired, summary.indeterminate),
        (1, 1, 3)
    );
    assert_eq!(
        Repository::get(&db, registered.operation_id)
            .await?
            .ok_or("missing registered")?
            .state,
        State::Cancelled
    );
    assert_eq!(
        Repository::get(&db, expired.operation_id)
            .await?
            .ok_or("missing expired")?
            .state,
        State::Expired
    );
    for value in [&selected, &dispatching, &awaiting] {
        assert_eq!(
            Repository::get(&db, value.operation_id)
                .await?
                .ok_or("missing unknown")?
                .state,
            State::Indeterminate
        );
    }
    assert_eq!(
        Repository::recover_after_restart(&db, Utc::now(), &receiving)
            .await?
            .indeterminate,
        0
    );
    assert!(Repository::has_unresolved_channel(&db, 1).await?);
    Repository::reconcile_unresolved(
        &db,
        selected.operation_id,
        ControlReconciliation::Operator {
            principal: "user:supervisor".into(),
            reason: "IED selection cleared and confirmed by operator".into(),
            evidence: json!({"inspection":"work-order-123"}),
        },
        &receiving,
    )
    .await?;
    let events = Repository::get_events(&db, selected.operation_id).await?;
    assert_eq!(events[3].state, State::Indeterminate);
    assert_eq!(events[4].state, State::ResolvedByOperator);
    assert_eq!(events[4].actor.as_deref(), Some("user:supervisor"));
    Ok(())
}

#[tokio::test]
async fn readonly_and_real_sqlite_full_errors_never_issue_a_dispatch_grant_or_lose_unknown_evidence(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let registered = operation(
        Repository::register(&db, &request("readonly", "object:7"), &limits(), &receiving).await?,
    );
    execute(&db, "PRAGMA query_only=ON").await?;
    assert!(matches!(
        Repository::record_dispatch(
            &db,
            registered.operation_id,
            State::Registered,
            None,
            Phase::Operate,
            None,
            &receiving
        )
        .await,
        Err(ControlError::Database(_))
    ));
    assert!(matches!(
        Repository::register(
            &db,
            &request("new-readonly", "object:8"),
            &limits(),
            &receiving
        )
        .await,
        Err(ControlError::Database(_))
    ));
    assert_eq!(
        Repository::get(&db, registered.operation_id)
            .await?
            .ok_or("missing operation")?
            .state,
        State::Registered
    );
    execute(&db, "PRAGMA query_only=OFF").await?;
    Repository::record_dispatch(
        &db,
        registered.operation_id,
        State::Registered,
        None,
        Phase::Operate,
        None,
        &receiving,
    )
    .await?;
    let pages = number(&db, "PRAGMA page_count", "page_count").await?;
    execute(&db, &format!("PRAGMA max_page_count={pages}")).await?;
    let result = Repository::record_transition(
        &db,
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
    assert!(
        matches!(result,Err(ControlError::Database(ref error)) if error.to_string().contains("full")),
        "expected real SQLite SQLITE_FULL, got {result:?}"
    );
    assert_eq!(
        Repository::get(&db, registered.operation_id)
            .await?
            .ok_or("missing operation")?
            .state,
        State::Dispatching
    );
    assert_eq!(
        Repository::get_events(&db, registered.operation_id)
            .await?
            .len(),
        2
    );
    assert!(Repository::has_unresolved_channel(&db, 1).await?);
    Ok(())
}

#[tokio::test]
async fn capacity_is_durable_and_existing_results_use_their_reserved_budget(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let mut capacity = limits();
    capacity.max_event_bytes = 1024;
    let mut normal_request = request("reserved", "object:7");
    normal_request.binding.requires_termination = false;
    let registered =
        operation(Repository::register(&db, &normal_request, &capacity, &receiving).await?);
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
        Repository::register(
            &db,
            &request("over-capacity", "object:8"),
            &capacity,
            &receiving
        )
        .await,
        Err(ControlError::CapacityExhausted)
    ));
    Repository::record_dispatch(
        &db,
        registered.operation_id,
        State::Registered,
        None,
        Phase::Action,
        None,
        &receiving,
    )
    .await?;
    Repository::record_transition(
        &db,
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
        Repository::register(
            &db,
            &request("count-full", "object:8"),
            &capacity,
            &receiving
        )
        .await,
        Err(ControlError::CapacityExhausted)
    ));
    assert!(matches!(
        Repository::register(&db, &request("reserved", "object:7"), &capacity, &receiving).await?,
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
    let registered = operation(
        Repository::register(
            &db,
            &request("immutable", "object:7"),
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
    ng_gateway_storage::boot::initialize(&db).await?;
    assert_eq!(
        Repository::get_events(&db, registered.operation_id)
            .await?
            .len(),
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
    let mut first = request("canonical", "object:7");
    first.client_request = serde_json::from_str(r#"{"b":2,"a":{"y":1,"x":0}}"#)?;
    let registered = operation(Repository::register(&db, &first, &limits(), &receiving).await?);
    first.operation_id = Uuid::new_v4();
    first.client_request = serde_json::from_str(r#"{"a":{"x":0,"y":1},"b":2}"#)?;
    assert_eq!(
        operation(Repository::register(&db, &first, &limits(), &receiving).await?).operation_id,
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
        Repository::register(&db, &oversized, &capacity, &receiving).await,
        Err(ControlError::InvalidInput(_))
    ));
    let mut deep = request("deep", "object:8");
    deep.client_request = json!({"a":{"b":{"c":true}}});
    assert!(matches!(
        Repository::register(&db, &deep, &capacity, &receiving).await,
        Err(ControlError::InvalidInput(_))
    ));
    let mut wide = request("wide", "object:8");
    wide.client_request = json!({"a":vec![0;17]});
    assert!(matches!(
        Repository::register(&db, &wide, &capacity, &receiving).await,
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
async fn idempotent_result_survives_deleted_target_and_expired_server_resolution(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let original = request("deleted-target", "object:7");
    let registered = operation(Repository::register(&db, &original, &limits(), &receiving).await?);
    Repository::record_transition(
        &db,
        registered.operation_id,
        State::Registered,
        None,
        evidence(State::Cancelled),
        &receiving,
    )
    .await?;
    remove_channel_one(&db, &receiving).await?;
    let found = Repository::get_by_idempotency(
        &db,
        &original.principal,
        &original.scope,
        &original.idempotency_key,
        &original.client_request,
        &limits(),
        &receiving,
    )
    .await?
    .ok_or("idempotency identity lost")?;
    assert_eq!(found.operation_id, registered.operation_id);
    assert_eq!(found.state, State::Cancelled);
    assert!(Repository::get_by_idempotency(
        &db,
        "user:someone-else",
        &original.scope,
        &original.idempotency_key,
        &original.client_request,
        &limits(),
        &receiving,
    )
    .await?
    .is_none());
    let mut retry = original;
    retry.operation_id = Uuid::new_v4();
    retry.deadline = Utc::now() - Duration::days(1);
    retry.channel_id = -1;
    retry.configuration_revision = 0;
    retry.target_snapshot = serde_json::Value::Null;
    assert!(
        matches!(Repository::register(&db, &retry, &limits(), &receiving).await?, RegistrationOutcome::Existing(operation)
        if operation.operation_id == registered.operation_id)
    );
    Ok(())
}

#[tokio::test]
async fn selection_cancel_has_its_own_grant_and_cannot_release_without_protocol_evidence(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let registered = operation(
        Repository::register(&db, &request("cancel", "object:7"), &limits(), &receiving).await?,
    );
    let id = registered.operation_id;
    assert!(Repository::record_dispatch(
        &db,
        id,
        State::Registered,
        None,
        Phase::Cancel,
        None,
        &receiving
    )
    .await
    .is_err());
    Repository::record_dispatch(
        &db,
        id,
        State::Registered,
        None,
        Phase::Select,
        None,
        &receiving,
    )
    .await?;
    assert!(Repository::record_transition(
        &db,
        id,
        State::Dispatching,
        Some(Phase::Select),
        evidence(State::ServiceAccepted),
        &receiving
    )
    .await
    .is_err());
    Repository::record_transition(
        &db,
        id,
        State::Dispatching,
        Some(Phase::Select),
        evidence(State::Selected),
        &receiving,
    )
    .await?;
    assert!(Repository::record_transition(
        &db,
        id,
        State::Selected,
        Some(Phase::Select),
        evidence(State::Expired),
        &receiving
    )
    .await
    .is_err());
    Repository::record_dispatch(
        &db,
        id,
        State::Selected,
        Some(Phase::Select),
        Phase::Cancel,
        None,
        &receiving,
    )
    .await?;
    assert!(Repository::record_transition(
        &db,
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
    assert!(Repository::has_unresolved_channel(&db, 1).await?);
    Repository::record_transition(
        &db,
        id,
        State::Dispatching,
        Some(Phase::Cancel),
        evidence(State::Cancelled),
        &receiving,
    )
    .await?;
    assert!(!Repository::has_unresolved_channel(&db, 1).await?);
    assert_eq!(Repository::get_events(&db, id).await?.len(), 5);
    Ok(())
}

#[tokio::test]
async fn late_cancel_response_resolves_only_its_selected_granted_operation(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let operation = operation(
        Repository::register(
            &db,
            &request("late-cancel", "object:late-cancel"),
            &limits(),
            &receiving,
        )
        .await?,
    );
    let id = operation.operation_id;
    Repository::record_dispatch(
        &db,
        id,
        State::Registered,
        None,
        Phase::Select,
        None,
        &receiving,
    )
    .await?;
    Repository::record_transition(
        &db,
        id,
        State::Dispatching,
        Some(Phase::Select),
        evidence(State::Selected),
        &receiving,
    )
    .await?;
    Repository::record_dispatch(
        &db,
        id,
        State::Selected,
        Some(Phase::Select),
        Phase::Cancel,
        None,
        &receiving,
    )
    .await?;
    Repository::record_transition(
        &db,
        id,
        State::Dispatching,
        Some(Phase::Cancel),
        evidence(State::Indeterminate),
        &receiving,
    )
    .await?;
    assert!(Repository::reconcile_unresolved(
        &db,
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
    let resolved = Repository::reconcile_unresolved(
        &db,
        id,
        ControlReconciliation::VerifiedCancelResponse {
            reason: "Original association confirmed Cancel".into(),
            evidence: json!({"service":"CancelAccepted","invokeId":17}),
        },
        &receiving,
    )
    .await?;
    assert_eq!(resolved.state, State::Cancelled);
    assert!(!Repository::has_unresolved_channel(&db, 1).await?);
    assert!(Repository::get_events(&db, id)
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
    for (label, select, requires_termination) in [
        ("normal", Phase::Select, false),
        ("enhanced", Phase::SelectWithValue, true),
    ] {
        let mut input = request(label, &format!("object:{label}"));
        input.binding.requires_termination = requires_termination;
        input.binding.requires_release = true;
        let registered = operation(Repository::register(&db, &input, &limits(), &receiving).await?);
        let id = registered.operation_id;
        Repository::record_dispatch(&db, id, State::Registered, None, select, None, &receiving)
            .await?;
        Repository::record_transition(
            &db,
            id,
            State::Dispatching,
            Some(select),
            evidence(State::Selected),
            &receiving,
        )
        .await?;
        Repository::record_dispatch(
            &db,
            id,
            State::Selected,
            Some(select),
            Phase::Operate,
            None,
            &receiving,
        )
        .await?;
        if requires_termination {
            Repository::record_transition(
                &db,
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
        Repository::record_transition(
            &db,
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
        assert_eq!(Repository::retained_outcome_state(&db, id).await?, terminal);
        assert!(Repository::has_unresolved_channel(&db, 1).await?);
        assert!(Repository::record_transition(
            &db,
            id,
            State::ReleasePending,
            Some(Phase::Operate),
            evidence(terminal),
            &receiving,
        )
        .await
        .is_err());
        Repository::record_dispatch(
            &db,
            id,
            State::ReleasePending,
            Some(Phase::Operate),
            Phase::Cancel,
            None,
            &receiving,
        )
        .await?;
        Repository::record_transition(
            &db,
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
        assert!(!Repository::has_unresolved_channel(&db, 1).await?);
    }
    Ok(())
}

#[tokio::test]
async fn late_operate_many_result_retains_occupancy_without_authorizing_cancel(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let mut input = request("late-release", "object:late-release");
    input.binding.requires_release = true;
    let registered = operation(Repository::register(&db, &input, &limits(), &receiving).await?);
    let id = registered.operation_id;
    Repository::record_dispatch(
        &db,
        id,
        State::Registered,
        None,
        Phase::SelectWithValue,
        None,
        &receiving,
    )
    .await?;
    Repository::record_transition(
        &db,
        id,
        State::Dispatching,
        Some(Phase::SelectWithValue),
        evidence(State::Selected),
        &receiving,
    )
    .await?;
    Repository::record_dispatch(
        &db,
        id,
        State::Selected,
        Some(Phase::SelectWithValue),
        Phase::Operate,
        None,
        &receiving,
    )
    .await?;
    Repository::record_transition(
        &db,
        id,
        State::Dispatching,
        Some(Phase::Operate),
        evidence(State::AwaitingTermination),
        &receiving,
    )
    .await?;
    Repository::record_transition(
        &db,
        id,
        State::AwaitingTermination,
        Some(Phase::Operate),
        evidence(State::Indeterminate),
        &receiving,
    )
    .await?;
    let retained = Repository::reconcile_unresolved(
        &db,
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
    assert!(Repository::record_dispatch(
        &db,
        id,
        State::ReleasePendingLate,
        Some(Phase::Operate),
        Phase::Cancel,
        None,
        &receiving
    )
    .await
    .is_err());
    assert!(Repository::has_unresolved_channel(&db, 1).await?);
    Repository::reconcile_unresolved(
        &db,
        id,
        ControlReconciliation::Operator {
            principal: "engineer:1".into(),
            reason: "Physical selection independently cleared".into(),
            evidence: json!({"fieldVerification":"confirmed"}),
        },
        &receiving,
    )
    .await?;
    assert!(!Repository::has_unresolved_channel(&db, 1).await?);
    Ok(())
}

#[tokio::test]
async fn late_cancel_response_releases_only_the_original_retained_result(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    for (label, select, enhanced) in [
        ("normal-late-cancel", Phase::Select, false),
        ("enhanced-late-cancel", Phase::SelectWithValue, true),
    ] {
        let mut input = request(label, &format!("object:{label}"));
        input.binding.requires_termination = enhanced;
        input.binding.requires_release = true;
        let registered = operation(Repository::register(&db, &input, &limits(), &receiving).await?);
        let id = registered.operation_id;
        Repository::record_dispatch(&db, id, State::Registered, None, select, None, &receiving)
            .await?;
        Repository::record_transition(
            &db,
            id,
            State::Dispatching,
            Some(select),
            evidence(State::Selected),
            &receiving,
        )
        .await?;
        Repository::record_dispatch(
            &db,
            id,
            State::Selected,
            Some(select),
            Phase::Operate,
            None,
            &receiving,
        )
        .await?;
        if enhanced {
            Repository::record_transition(
                &db,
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
        Repository::record_transition(
            &db,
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
        Repository::record_dispatch(
            &db,
            id,
            State::ReleasePending,
            Some(Phase::Operate),
            Phase::Cancel,
            None,
            &receiving,
        )
        .await?;
        Repository::record_transition(
            &db,
            id,
            State::Dispatching,
            Some(Phase::Cancel),
            evidence(State::Indeterminate),
            &receiving,
        )
        .await?;
        assert!(Repository::has_unresolved_channel(&db, 1).await?);
        assert!(Repository::reconcile_unresolved(
            &db,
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
        assert!(Repository::reconcile_unresolved(
            &db,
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
        let released = Repository::reconcile_unresolved(
            &db,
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
        assert!(!Repository::has_unresolved_channel(&db, 1).await?);
        assert!(Repository::get_events(&db, id)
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
    let mut normal = request("normal", "object:normal");
    normal.binding.requires_termination = false;
    let normal = operation(Repository::register(&db, &normal, &limits(), &receiving).await?);
    let enhanced = operation(
        Repository::register(
            &db,
            &request("enhanced", "object:enhanced"),
            &limits(),
            &receiving,
        )
        .await?,
    );
    for value in [&normal, &enhanced] {
        Repository::record_dispatch(
            &db,
            value.operation_id,
            State::Registered,
            None,
            Phase::Operate,
            None,
            &receiving,
        )
        .await?;
    }
    assert!(Repository::record_transition(
        &db,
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
    Repository::record_transition(
        &db,
        normal.operation_id,
        State::Dispatching,
        Some(Phase::Operate),
        evidence(State::ServiceAccepted),
        &receiving,
    )
    .await?;
    assert!(Repository::has_unresolved_channel(&db, 1).await?);
    Repository::record_transition(
        &db,
        enhanced.operation_id,
        State::Dispatching,
        Some(Phase::Operate),
        evidence(State::AwaitingTermination),
        &receiving,
    )
    .await?;
    Repository::record_transition(
        &db,
        enhanced.operation_id,
        State::AwaitingTermination,
        Some(Phase::Operate),
        evidence(State::ProtocolSucceeded),
        &receiving,
    )
    .await?;
    assert!(!Repository::has_unresolved_channel(&db, 1).await?);
    Ok(())
}

#[tokio::test]
async fn failed_registration_rolls_back_identity_occupancy_capacity_and_initial_audit_together(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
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
        Repository::register(&db, &missing_channel, &limits(), &receiving).await,
        Err(ControlError::RouteBindingUnverified(7))
    ));
    assert!(Repository::get(&db, id).await?.is_none());
    let mut insufficient_event = limits();
    insufficient_event.max_event_bytes = 16;
    assert!(Repository::register(
        &db,
        &request("insufficient-audit", "object:7"),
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
        let operation = operation(Repository::register(&db, &input, &limits(), &receiving).await?);
        Repository::record_dispatch(
            &db,
            operation.operation_id,
            State::Registered,
            None,
            Phase::Operate,
            None,
            &receiving,
        )
        .await?;
        let expected = if wait {
            Repository::record_transition(
                &db,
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
        Repository::record_transition(
            &db,
            operation.operation_id,
            expected,
            Some(Phase::Operate),
            evidence(State::ProtocolSucceeded),
            &receiving,
        )
        .await?;
        assert!(!Repository::has_unresolved_channel(&db, 1).await?);
    }
    Ok(())
}

#[tokio::test]
async fn driver_contract_violation_before_a_grant_is_unknown_and_only_operator_resolvable(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let operation = operation(
        Repository::register(
            &db,
            &request("broken-driver", "object:7"),
            &limits(),
            &receiving,
        )
        .await?,
    );
    let id = operation.operation_id;
    assert!(Repository::record_transition(
        &db,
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
    Repository::record_transition(
        &db,
        id,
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
    let unknown = Repository::get(&db, id).await?.ok_or("missing unknown")?;
    assert_eq!(unknown.phase, None);
    assert_eq!(unknown.phase_mask, 0);
    assert!(Repository::has_unresolved_channel(&db, 1).await?);
    for state in [State::ProtocolSucceeded, State::ProtocolRejected] {
        assert!(Repository::reconcile_unresolved(
            &db,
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
    assert_eq!(
        Repository::recover_after_restart(&db, Utc::now(), &receiving)
            .await?
            .indeterminate,
        0
    );
    Repository::reconcile_unresolved(
        &db,
        id,
        ControlReconciliation::Operator {
            principal: "user:supervisor".into(),
            reason: "Physically verified object and disabled faulty driver".into(),
            evidence: json!({"inspection":"inspection-7"}),
        },
        &receiving,
    )
    .await?;
    let events = Repository::get_events(&db, id).await?;
    assert_eq!(events.len(), 3);
    assert_eq!(events[1].state, State::Indeterminate);
    assert!(events.iter().all(|event| event.phase.is_none()));
    Ok(())
}

#[tokio::test]
async fn changed_policy_cannot_use_a_previous_authorization_decision_to_grant_sending(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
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
    registration.session = Some(
        ng_gateway_models::authentication::ControlRegistrationSession {
            session_id,
            user_id: 42,
            credential_generation: 1,
        },
    );
    let id = registration.operation_id;
    Repository::register(&db, &registration, &limits(), &receiving).await?;
    let revision =
        ng_gateway_repository::auth_session::AuthSessionRepository::policy_revision(&db).await?;
    let witness = ng_gateway_models::authentication::DispatchAuthorization {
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
        Repository::record_dispatch(
            &db,
            id,
            State::Registered,
            None,
            Phase::Select,
            Some(witness),
            &receiving
        )
        .await
        .is_err(),
        "a stale authorization revision must not grant a send"
    );
    assert_eq!(
        Repository::get(&db, id)
            .await?
            .ok_or("operation missing")?
            .state,
        State::Registered
    );
    let revision =
        ng_gateway_repository::auth_session::AuthSessionRepository::policy_revision(&db).await?;
    let witness = ng_gateway_models::authentication::DispatchAuthorization {
        policy_revision: revision,
        ..witness
    };
    execute(&db, "UPDATE auth_session SET revoked_at=unixepoch()").await?;
    Repository::record_dispatch(
        &db,
        id,
        State::Registered,
        None,
        Phase::Select,
        Some(witness),
        &receiving,
    )
    .await?;
    let mut late = request("after-logout", "another-object");
    late.principal = "user:42".into();
    late.session = Some(
        ng_gateway_models::authentication::ControlRegistrationSession {
            session_id,
            user_id: 42,
            credential_generation: 1,
        },
    );
    assert!(
        Repository::register(&db, &late, &limits(), &receiving)
            .await
            .is_err(),
        "logout must reject a new registration while preserving the existing one"
    );
    Ok(())
}
