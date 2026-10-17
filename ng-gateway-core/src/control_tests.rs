//! Actual SQLite and owned async dispatch: no field device or network is contacted.
use super::*;
use ng_gateway_models::domain::control::{ControlRouteProposal, ControlVerification};
use ng_gateway_repository::control_authority::ControlAuthorityRepository;
use ng_gateway_sdk::{
    control_binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    ingress::IngressGeneration,
};
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseBackend, Statement};
use std::{error::Error, sync::atomic::AtomicUsize};
use tempfile::TempDir;
use tokio::{
    runtime::Builder,
    sync::{mpsc, oneshot, watch},
};

/// The generic durable owner admits immediate and late definitive batch completion.
#[tokio::test]
async fn action_protocol_partial_completion_preserves_audit_and_late_acceptance_cannot_clear_unknown(
) -> Result<(), Box<dyn Error>> {
    for late in [false, true] {
        let fixture = Fixture::new().await?;
        let (retained, original) = oneshot::channel();
        let evidence = json!({"commands":[{"result":"protocolSucceeded","actCon":7,"actTerm":10},{"result":"notSent"}]});
        let native_evidence = evidence.clone();
        let operation=fixture.coordinator.launch(fixture.launch("definite-partial",true,Duration::from_secs(3)),move |context| async move {
            context.validate_completion_evidence(json!({"driverCompletion":{"kind":"partialProtocolCompletion","evidence":native_evidence}})).await?;
            context.before_send(ControlSendPhase::Action).await?;
            let _=retained.send(context.clone());
            if late { return Ok(ControlOutcome::Indeterminate {reason:"confirmation wait expired".into(),evidence:None}); }
            context.awaiting_termination(json!({"actCon":7})).await?;
            context.terminated(ProtocolCompletion::Partial,native_evidence.clone()).await?;
            Ok(ControlOutcome::PartialProtocolCompletion {evidence:native_evidence})
        }).await?;
        let context = original.await?;
        if late {
            assert_eq!(
                fixture.finished(operation.operation_id).await?.state,
                ControlOperationState::Indeterminate
            );
            context
                .awaiting_termination(json!({"lateActCon":7}))
                .await?;
            assert_eq!(
                fixture
                    .coordinator
                    .snapshot(operation.operation_id)
                    .await?
                    .ok_or("missing operation")?
                    .0
                    .state,
                ControlOperationState::Indeterminate
            );
            context
                .terminated(ProtocolCompletion::Partial, evidence)
                .await?;
        }
        assert_eq!(
            fixture.finished(operation.operation_id).await?.state,
            ControlOperationState::PartialProtocolCompleted
        );
        assert!(!ControlOperationRepository::has_unresolved_channel(&fixture.database(), 1).await?);
        fixture.coordinator.shutdown().await?;
    }
    Ok(())
}

/// Native zero-send proof after the caller deadline closes unknown without replay.
#[tokio::test]
async fn late_proven_zero_send_reconciles_the_original_dispatch_grant() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new().await?;
    let (release, held) = oneshot::channel();
    let operation = fixture
        .coordinator
        .launch(
            fixture.launch("native-zero-send", true, Duration::from_millis(80)),
            move |context| async move {
                context
                    .before_send(ControlSendPhase::ParameterWrite)
                    .await?;
                held.await
                    .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
                Ok(ControlOutcome::NotSent {
                    reason: "native queue expired before writer claim".into(),
                    evidence: json!({"sent":0}),
                })
            },
        )
        .await?;
    assert_eq!(
        fixture.finished(operation.operation_id).await?.state,
        ControlOperationState::Indeterminate
    );
    let _ = release.send(());
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let (operation, _) = fixture
                .coordinator
                .snapshot(operation.operation_id)
                .await?
                .ok_or("missing operation")?;
            if operation.state == ControlOperationState::FailedBeforeDispatch {
                break;
            }
            tokio::task::yield_now().await;
        }
        Ok::<_, Box<dyn Error>>(())
    })
    .await??;
    assert!(!ControlOperationRepository::has_unresolved_channel(&fixture.database(), 1).await?);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

/// Audit shape and encoded event capacity use the actual registered SQLite limits.
#[tokio::test]
async fn oversized_native_completion_is_rejected_before_any_dispatch_grant(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::with_settings(ControlSettings {
        max_event_bytes: 1024,
        ..ControlSettings::default()
    })
    .await?;
    let sends = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&sends);
    let operation = fixture
        .coordinator
        .launch(
            fixture.launch("oversized-audit", true, Duration::from_secs(2)),
            move |context| async move {
                context
                    .validate_completion_evidence(
                        json!({"driverCompletion":{"evidence":"x".repeat(2048)}}),
                    )
                    .await?;
                context.before_send(ControlSendPhase::Action).await?;
                observed.fetch_add(1, Ordering::SeqCst);
                Ok(ControlOutcome::ProtocolSucceeded {
                    evidence: json!({"unreachable":true}),
                    response: None,
                })
            },
        )
        .await?;
    let finished = fixture.finished(operation.operation_id).await?;
    assert_eq!(finished.state, ControlOperationState::FailedBeforeDispatch);
    assert_eq!(finished.phase, None);
    assert_eq!(sends.load(Ordering::SeqCst), 0);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

pub(crate) struct Fixture {
    directory: TempDir,
    pub(crate) coordinator: Arc<ControlCoordinator>,
    authority_id: PhysicalAuthorityId,
}
impl Fixture {
    pub(crate) fn database(&self) -> DatabaseConnection {
        assert!(self.directory.path().is_dir());
        self.coordinator.db.clone()
    }

    async fn new() -> Result<Self, Box<dyn Error>> {
        Self::with_settings(ControlSettings::default()).await
    }
    pub(crate) async fn with_settings(settings: ControlSettings) -> Result<Self, Box<dyn Error>> {
        let directory = TempDir::new()?;
        let mut options = ConnectOptions::new(format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("control.db").display()
        ));
        options.max_connections(1).sqlx_logging(false);
        let db = Database::connect(options).await?;
        Self::with_database(settings, directory, db).await
    }

    /// Authenticated cancellation tests share the real authority and control database.
    async fn with_database(
        settings: ControlSettings,
        directory: TempDir,
        db: DatabaseConnection,
    ) -> Result<Self, Box<dyn Error>> {
        for sql in [
            "PRAGMA foreign_keys=ON",
            "PRAGMA journal_mode=DELETE",
            "PRAGMA synchronous=EXTRA",
        ] {
            db.execute(Statement::from_string(DatabaseBackend::Sqlite, sql))
                .await?;
        }
        ng_gateway_storage::boot::initialize(&db).await?;
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
            vec![
                ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.into(),
                ng_gateway_sdk::sdk::SDK_VERSION.into(),
                "a".repeat(64).into(),
            ],
        ))
        .await?;
        for sql in [
            "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'fixture','{}','{}')",
            "INSERT INTO device(id,channel_id,device_name,device_type,driver_config) VALUES(7,1,'fixture','fixture','{}')",
        ] {
            db.execute(Statement::from_string(DatabaseBackend::Sqlite, sql)).await?;
        }
        let coordinator = ControlCoordinator::new(db.clone(), settings)?;
        let authority_id = PhysicalAuthorityId::try_from(Uuid::new_v4())?;
        ControlAuthorityRepository::create(
            &db,
            authority_id,
            "isolated fixture".into(),
            "engineer:1",
            coordinator.capacity(),
        )
        .await?;
        let verification = || ControlVerification {
            principal: "engineer:1".into(),
            reason: "Verified isolated fixture identity".into(),
            evidence: json!({"fixture":true}),
        };
        ControlAuthorityRepository::verify(
            &db,
            authority_id,
            1,
            verification(),
            coordinator.capacity(),
        )
        .await?;
        ControlAuthorityRepository::propose_route(
            &db,
            ControlRouteProposal {
                authority_id,
                channel_id: 1,
                device_id: 7,
                expected_revision: None,
                route_snapshot: json!({"fixture":true}),
            },
            "engineer:1",
            "Fixture route",
            coordinator.capacity(),
        )
        .await?;
        ControlAuthorityRepository::verify_route(&db, 7, 1, verification(), coordinator.capacity())
            .await?;
        coordinator.recover().await?;
        Ok(Self {
            directory,
            coordinator,
            authority_id,
        })
    }
    pub(crate) fn launch(&self, key: &str, enhanced: bool, duration: Duration) -> ControlLaunch {
        let binding = ControlBinding {
            authority_id: self.authority_id,
            footprints: vec![ControlFootprint::Object {
                space: "fixture".into(),
                key: key.into(),
            }],
            requires_termination: enhanced,
            requires_release: false,
        };
        ControlLaunch {
            user_authority: None,
            admission: self
                .coordinator
                .admit()
                .expect("fixture control admission has configured capacity"),
            registration: ControlRegistration {
                session: None,
                operation_id: Uuid::new_v4(),
                principal: "app:1".into(),
                scope: "test".into(),
                idempotency_key: key.into(),
                client_request: json!({"value":true}),
                target_snapshot: json!({"fixture":key}),
                channel_id: 1,
                device_id: 7,
                authority_binding_revision: 2,
                binding: binding.clone(),
                configuration_revision: 1,
                deadline: Utc::now() + chrono::Duration::seconds(30),
            },
            target: ControlTarget {
                channel_id: 1,
                device_id: 7,
                binding,
                authority_binding_revision: 2,
                configuration_revision: 1,
                generation: IngressGeneration {
                    config_epoch: 9,
                    session_epoch: 42,
                },
            },
            deadline: Instant::now() + duration,
            source_cancel: None,
            check_authority: Arc::new(|| Ok(())),
        }
    }
    async fn finished(&self, id: Uuid) -> Result<ControlOperation, Box<dyn Error>> {
        let operation = self
            .coordinator
            .wait(id, Instant::now() + Duration::from_secs(5))
            .await?;
        assert!(
            operation.state.is_terminal()
                || operation.state == ControlOperationState::Indeterminate,
            "{operation:?}"
        );
        Ok(operation)
    }
}

#[tokio::test]
async fn accepted_service_is_persisted_and_duplicate_never_dispatches() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new().await?;
    let sends = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&sends);
    let operation = fixture
        .coordinator
        .launch(
            fixture.launch("same-intent", false, Duration::from_secs(5)),
            move |context| async move {
                context
                    .before_send(ControlSendPhase::ParameterWrite)
                    .await?;
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(ControlOutcome::ServiceAccepted {
                    response: Some(json!({"writeResponse":"accepted"})),
                })
            },
        )
        .await?;
    assert_eq!(
        fixture.finished(operation.operation_id).await?.state,
        ControlOperationState::ServiceAccepted
    );
    let counter = Arc::clone(&sends);
    let retry = fixture
        .coordinator
        .launch(
            fixture.launch("same-intent", false, Duration::from_secs(5)),
            move |_| async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Err(DriverError::ExecutionError(
                    "Duplicate execution is forbidden".into(),
                ))
            },
        )
        .await?;
    assert_eq!(retry.operation_id, operation.operation_id);
    fixture.coordinator.shutdown().await?;
    assert_eq!(sends.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn admitted_control_outlives_the_http_workers_runtime() -> Result<(), Box<dyn Error>> {
    let host = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let request_runtime = Builder::new_current_thread().enable_all().build()?;
    let fixture = host.block_on(Fixture::new())?;
    let (release, wait) = oneshot::channel();
    let operation = request_runtime.block_on(fixture.coordinator.launch(
        fixture.launch("worker-runtime-replacement", false, Duration::from_secs(5)),
        |context| async move {
            context
                .before_send(ControlSendPhase::ParameterWrite)
                .await?;
            wait.await
                .map_err(|_| DriverError::ExecutionError("test completion owner lost".into()))?;
            Ok(ControlOutcome::ServiceAccepted {
                response: Some(json!({"independentRuntime":true})),
            })
        },
    ))?;
    drop(request_runtime);
    release
        .send(())
        .map_err(|_| "HTTP runtime shutdown aborted the admitted control")?;
    let finished = host.block_on(fixture.finished(operation.operation_id))?;
    assert_eq!(finished.state, ControlOperationState::ServiceAccepted);
    host.block_on(fixture.coordinator.shutdown())?;
    Ok(())
}

#[tokio::test]
async fn selected_cancel_requires_its_own_grant_and_distinct_driver_outcome(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let cancelled = fixture
        .coordinator
        .launch(
            fixture.launch("cancel-confirmed", false, Duration::from_secs(5)),
            |context| async move {
                context.before_send(ControlSendPhase::Select).await?;
                context
                    .selected(json!({"service":"SelectAccepted"}))
                    .await?;
                context.before_send(ControlSendPhase::Cancel).await?;
                Ok(ControlOutcome::SelectionCancelled {
                    evidence: json!({"service":"CancelAccepted","association":42}),
                })
            },
        )
        .await?;
    assert_eq!(
        fixture.finished(cancelled.operation_id).await?.state,
        ControlOperationState::Cancelled
    );

    let forged = fixture
        .coordinator
        .launch(
            fixture.launch("cancel-forged-acceptance", false, Duration::from_secs(5)),
            |context| async move {
                context.before_send(ControlSendPhase::Select).await?;
                context
                    .selected(json!({"service":"SelectAccepted"}))
                    .await?;
                context.before_send(ControlSendPhase::Cancel).await?;
                Ok(ControlOutcome::ServiceAccepted {
                    response: Some(json!({"service":"CancelAccepted"})),
                })
            },
        )
        .await?;
    assert_eq!(
        fixture.finished(forged.operation_id).await?.state,
        ControlOperationState::Indeterminate
    );
    let wrong_phase = fixture
        .coordinator
        .launch(
            fixture.launch("cancel-wrong-phase", false, Duration::from_secs(5)),
            |context| async move {
                context.before_send(ControlSendPhase::Operate).await?;
                Ok(ControlOutcome::SelectionCancelled {
                    evidence: json!({"service":"CancelAccepted"}),
                })
            },
        )
        .await?;
    assert_eq!(
        fixture.finished(wrong_phase.operation_id).await?.state,
        ControlOperationState::Indeterminate
    );
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn operate_many_keeps_occupancy_until_its_recorded_result_and_cancel_are_both_durable(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    for enhanced in [false, true] {
        let key = if enhanced {
            "enhanced-retained"
        } else {
            "normal-retained"
        };
        let mut launch = fixture.launch(key, enhanced, Duration::from_secs(5));
        launch.registration.binding.requires_release = true;
        launch.target.binding.requires_release = true;
        let registered = fixture
            .coordinator
            .launch(launch, move |context| async move {
                context
                    .before_send(if enhanced {
                        ControlSendPhase::SelectWithValue
                    } else {
                        ControlSendPhase::Select
                    })
                    .await?;
                context
                    .selected(json!({"service":"SelectAccepted"}))
                    .await?;
                context.before_send(ControlSendPhase::Operate).await?;
                let outcome = if enhanced {
                    context
                        .awaiting_termination(json!({"service":"OperateAccepted"}))
                        .await?;
                    context
                        .terminated(true.into(), json!({"termination":"verified"}))
                        .await?;
                    ControlOutcome::ProtocolSucceeded {
                        evidence: json!({"termination":"verified"}),
                        response: None,
                    }
                } else {
                    let outcome = ControlOutcome::ServiceAccepted {
                        response: Some(json!({"service":"OperateAccepted"})),
                    };
                    context.release_pending(outcome.clone()).await?;
                    outcome
                };
                context.before_send(ControlSendPhase::Cancel).await?;
                context
                    .selection_released(json!({"service":"CancelAccepted"}))
                    .await?;
                Ok(outcome)
            })
            .await?;
        let finished = fixture.finished(registered.operation_id).await?;
        assert_eq!(
            finished.state,
            if enhanced {
                ControlOperationState::ProtocolSucceeded
            } else {
                ControlOperationState::ServiceAccepted
            }
        );
        let (_, events) = fixture
            .coordinator
            .snapshot(registered.operation_id)
            .await?
            .ok_or("missing retained selection audit")?;
        assert!(events
            .iter()
            .any(|event| event.state == ControlOperationState::ReleasePending));
    }

    let mut launch = fixture.launch("unreleased-result", false, Duration::from_secs(5));
    launch.registration.binding.requires_release = true;
    launch.target.binding.requires_release = true;
    let unreleased = fixture
        .coordinator
        .launch(launch, |context| async move {
            context.before_send(ControlSendPhase::Select).await?;
            context
                .selected(json!({"service":"SelectAccepted"}))
                .await?;
            context.before_send(ControlSendPhase::Operate).await?;
            let outcome = ControlOutcome::ServiceAccepted {
                response: Some(json!({"service":"OperateAccepted"})),
            };
            context.release_pending(outcome.clone()).await?;
            Ok(outcome)
        })
        .await?;
    assert_eq!(
        fixture.finished(unreleased.operation_id).await?.state,
        ControlOperationState::Indeterminate
    );
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn distinct_physical_objects_dispatch_concurrently_while_the_same_object_stays_busy(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let (started_tx, mut started_rx) = mpsc::channel(2);
    let (release_tx, release_rx) = watch::channel(false);
    let mut operations = Vec::new();
    for key in ["concurrent-a", "concurrent-b"] {
        let started = started_tx.clone();
        let mut release = release_rx.clone();
        let operation = fixture
            .coordinator
            .launch(
                fixture.launch(key, false, Duration::from_secs(5)),
                move |context| async move {
                    context.before_send(ControlSendPhase::Action).await?;
                    started
                        .send(context.identity().operation_id)
                        .await
                        .map_err(|_| {
                            DriverError::ExecutionError(
                                "Concurrent control fixture lost its observer".into(),
                            )
                        })?;
                    while !*release.borrow_and_update() {
                        release.changed().await.map_err(|_| {
                            DriverError::ExecutionError(
                                "Concurrent control fixture lost release".into(),
                            )
                        })?;
                    }
                    Ok(ControlOutcome::ServiceAccepted {
                        response: Some(json!({"service":"accepted"})),
                    })
                },
            )
            .await?;
        operations.push(operation.operation_id);
    }
    drop(started_tx);
    let mut contender = fixture.launch("competing-intent", false, Duration::from_secs(5));
    let occupied = ControlFootprint::Object {
        space: "fixture".into(),
        key: "concurrent-a".into(),
    };
    contender.registration.binding.footprints = vec![occupied.clone()];
    contender.target.binding.footprints = vec![occupied];
    contender.registration.target_snapshot = json!({"fixture":"concurrent-a"});
    let invoked = Arc::new(AtomicUsize::new(0));
    let competing_invoked = Arc::clone(&invoked);
    let concurrent = tokio::time::timeout(Duration::from_secs(3), async {
        let first = started_rx
            .recv()
            .await
            .ok_or("first dispatch did not start")?;
        let second = started_rx
            .recv()
            .await
            .ok_or("second dispatch did not start")?;
        let blocked = fixture
            .coordinator
            .launch(contender, move |context| async move {
                competing_invoked.fetch_add(1, Ordering::SeqCst);
                context.before_send(ControlSendPhase::Action).await?;
                Ok(ControlOutcome::ServiceAccepted { response: None })
            })
            .await;
        Ok::<_, Box<dyn Error>>(([first, second], blocked))
    })
    .await;
    let calls_before_release = invoked.load(Ordering::SeqCst);
    release_tx.send_replace(true);
    let (concurrent, blocked) = concurrent??;
    assert_eq!(concurrent.len(), 2);
    assert_ne!(concurrent[0], concurrent[1]);
    assert_eq!(calls_before_release, 0);
    assert!(matches!(blocked, Err(NGError::ConfigurationConflict(_))));
    for id in &operations {
        assert_eq!(
            fixture.finished(*id).await?.state,
            ControlOperationState::ServiceAccepted
        );
    }
    assert!(!ControlOperationRepository::has_unresolved_channel(&fixture.database(), 1).await?);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn late_operate_many_termination_retains_occupancy_without_authorizing_cancel(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let mut launch = fixture.launch("late-retained", true, Duration::from_millis(150));
    launch.registration.binding.requires_release = true;
    launch.target.binding.requires_release = true;
    let operation = fixture
        .coordinator
        .launch(launch, |context| async move {
            context
                .before_send(ControlSendPhase::SelectWithValue)
                .await?;
            context.selected(json!({"service":"SBOwAccepted"})).await?;
            context.before_send(ControlSendPhase::Operate).await?;
            context
                .awaiting_termination(json!({"service":"OperateAccepted"}))
                .await?;
            context.cancellation().cancelled().await;
            context
                .terminated(
                    false.into(),
                    json!({"association":42,"termination":"negative"}),
                )
                .await?;
            Ok(ControlOutcome::ProtocolRejected {
                evidence: json!({"association":42,"termination":"negative"}),
            })
        })
        .await?;
    assert_eq!(
        fixture.finished(operation.operation_id).await?.state,
        ControlOperationState::Indeterminate
    );
    fixture.coordinator.shutdown().await?;
    let (operation, events) = fixture
        .coordinator
        .snapshot(operation.operation_id)
        .await?
        .ok_or("missing late retained operation")?;
    assert_eq!(operation.state, ControlOperationState::ReleasePendingLate);
    assert!(!operation.state.is_terminal());
    assert!(events
        .iter()
        .any(|event| event.state == ControlOperationState::Indeterminate));
    assert!(!events
        .iter()
        .any(|event| event.phase == Some(ControlSendPhase::Cancel)));
    let db = fixture.database();
    assert!(ControlOperationRepository::has_unresolved_channel(&db, operation.channel_id).await?);
    Ok(())
}

#[tokio::test]
async fn late_cancel_response_finishes_the_original_normal_operate_many_result(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let mut launch = fixture.launch("late-normal-release", false, Duration::from_millis(1500));
    launch.registration.binding.requires_release = true;
    launch.target.binding.requires_release = true;
    let (context_tx, context_rx) = oneshot::channel();
    let (finish_tx, finish_rx) = oneshot::channel();
    let registered = fixture
        .coordinator
        .launch(launch, move |context| async move {
            context.before_send(ControlSendPhase::Select).await?;
            context
                .selected(json!({"service":"SelectAccepted"}))
                .await?;
            context.before_send(ControlSendPhase::Operate).await?;
            let outcome = ControlOutcome::ServiceAccepted {
                response: Some(json!({"service":"OperateAccepted"})),
            };
            context.release_pending(outcome.clone()).await?;
            context.before_send(ControlSendPhase::Cancel).await?;
            context_tx.send(context).map_err(|_| {
                DriverError::ExecutionError("Late Cancel fixture lost its context".into())
            })?;
            finish_rx.await.map_err(|_| {
                DriverError::ExecutionError("Late Cancel fixture lost its completion".into())
            })?;
            Ok(outcome)
        })
        .await?;
    let context = context_rx.await?;
    assert_eq!(
        fixture.finished(registered.operation_id).await?.state,
        ControlOperationState::Indeterminate
    );
    context
        .selection_released(json!({"service":"CancelAccepted","association":42}))
        .await?;
    assert_eq!(
        fixture.finished(registered.operation_id).await?.state,
        ControlOperationState::ServiceAccepted
    );
    finish_tx
        .send(())
        .map_err(|_| "Late Cancel fixture owner disappeared")?;
    fixture.coordinator.shutdown().await?;
    let (operation, events) = fixture
        .coordinator
        .snapshot(registered.operation_id)
        .await?
        .ok_or("missing released control")?;
    assert_eq!(operation.state, ControlOperationState::ServiceAccepted);
    assert!(events
        .iter()
        .any(|event| event.state == ControlOperationState::Indeterminate));
    assert!(
        !ControlOperationRepository::has_unresolved_channel(
            &fixture.database(),
            operation.channel_id,
        )
        .await?
    );
    Ok(())
}

#[tokio::test]
async fn late_cancel_of_selection_without_operate_is_durably_confirmed(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    for enhanced in [false, true] {
        let key = if enhanced {
            "late-selected-enhanced"
        } else {
            "late-selected-normal"
        };
        let mut launch = fixture.launch(key, enhanced, Duration::from_millis(1500));
        launch.registration.binding.requires_release = enhanced;
        launch.target.binding.requires_release = enhanced;
        let (context_tx, context_rx) = oneshot::channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let registered = fixture
            .coordinator
            .launch(launch, move |context| async move {
                context
                    .before_send(if enhanced {
                        ControlSendPhase::SelectWithValue
                    } else {
                        ControlSendPhase::Select
                    })
                    .await?;
                context
                    .selected(json!({"service":"SelectAccepted"}))
                    .await?;
                context.before_send(ControlSendPhase::Cancel).await?;
                context_tx.send(context).map_err(|_| {
                    DriverError::ExecutionError("Late selection fixture lost its context".into())
                })?;
                finish_rx.await.map_err(|_| {
                    DriverError::ExecutionError("Late selection fixture lost completion".into())
                })?;
                Ok(ControlOutcome::SelectionCancelled {
                    evidence: json!({"service":"CancelAccepted"}),
                })
            })
            .await?;
        let context = context_rx.await?;
        assert_eq!(
            fixture.finished(registered.operation_id).await?.state,
            ControlOperationState::Indeterminate
        );
        context
            .selection_cancelled(json!({"service":"CancelAccepted","association":42}))
            .await?;
        assert_eq!(
            fixture.finished(registered.operation_id).await?.state,
            ControlOperationState::Cancelled
        );
        finish_tx
            .send(())
            .map_err(|_| "Late selection fixture owner disappeared")?;
    }
    fixture.coordinator.shutdown().await?;
    assert!(!ControlOperationRepository::has_unresolved_channel(&fixture.database(), 1).await?);
    Ok(())
}

#[tokio::test]
async fn timeout_after_dispatch_remains_unknown_and_late_verified_termination_closes_it(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let (context_tx, context_rx) = oneshot::channel();
    let operation = fixture
        .coordinator
        .launch(
            fixture.launch("late", true, Duration::from_millis(1500)),
            move |context| async move {
                context.before_send(ControlSendPhase::Operate).await?;
                context_tx.send(context).map_err(|_| {
                    DriverError::ExecutionError("Fixture context consumer disappeared".into())
                })?;
                Ok(ControlOutcome::ServiceAccepted {
                    response: Some(json!({"service":"accepted"})),
                })
            },
        )
        .await?;
    let context = context_rx.await?;
    assert_eq!(
        fixture.finished(operation.operation_id).await?.state,
        ControlOperationState::Indeterminate
    );
    context
        .terminated(
            true.into(),
            json!({"association":42,"ctlNum":7,"termination":"verified"}),
        )
        .await?;
    let (result, events) = fixture
        .coordinator
        .snapshot(operation.operation_id)
        .await?
        .ok_or("missing operation")?;
    assert_eq!(result.state, ControlOperationState::ProtocolSucceeded);
    assert!(events
        .iter()
        .any(|event| event.state == ControlOperationState::Indeterminate));
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn revoked_authority_and_expired_queue_do_not_grant_a_send() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let mut launch = fixture.launch("revoked", false, Duration::from_secs(5));
    launch.check_authority =
        Arc::new(|| Err(DriverError::InvalidStateError("old association".into())));
    let operation = fixture
        .coordinator
        .launch(launch, |context| async move {
            context
                .before_send(ControlSendPhase::ParameterWrite)
                .await?;
            Ok(ControlOutcome::ServiceAccepted { response: None })
        })
        .await?;
    let operation = fixture.finished(operation.operation_id).await?;
    assert_eq!(operation.state, ControlOperationState::FailedBeforeDispatch);
    assert_eq!(operation.phase, None);
    let operation = fixture
        .coordinator
        .launch(
            fixture.launch("queued", false, Duration::from_millis(150)),
            |context| async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                context
                    .before_send(ControlSendPhase::ParameterWrite)
                    .await?;
                Ok(ControlOutcome::ServiceAccepted { response: None })
            },
        )
        .await?;
    let operation = fixture.finished(operation.operation_id).await?;
    assert_eq!(operation.state, ControlOperationState::Expired);
    assert_eq!(operation.phase, None);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn dispatch_journal_failure_prevents_side_effects() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    fixture.coordinator.db.execute(Statement::from_string(DatabaseBackend::Sqlite,
        "CREATE TRIGGER fail_dispatch BEFORE INSERT ON control_operation_event WHEN NEW.state='dispatching' BEGIN SELECT RAISE(ABORT,'fixture persistence failure'); END;")).await?;
    let sends = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&sends);
    let operation = fixture
        .coordinator
        .launch(
            fixture.launch("storage-failure", false, Duration::from_secs(5)),
            move |context| async move {
                context
                    .before_send(ControlSendPhase::ParameterWrite)
                    .await?;
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(ControlOutcome::ServiceAccepted { response: None })
            },
        )
        .await?;
    assert_eq!(
        fixture.finished(operation.operation_id).await?.state,
        ControlOperationState::FailedBeforeDispatch
    );
    assert_eq!(sends.load(Ordering::SeqCst), 0);
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn caller_disconnect_does_not_lose_owned_execution_or_durable_result(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let launch = fixture.launch("disconnected", false, Duration::from_secs(5));
    let id = launch.registration.operation_id;
    let coordinator = Arc::clone(&fixture.coordinator);
    let (entered_tx, entered_rx) = oneshot::channel();
    let caller = tokio::spawn(async move {
        coordinator
            .launch(launch, move |context| async move {
                context
                    .before_send(ControlSendPhase::ParameterWrite)
                    .await?;
                let _ = entered_tx.send(());
                tokio::time::sleep(Duration::from_millis(25)).await;
                Ok(ControlOutcome::ServiceAccepted {
                    response: Some(json!({"response":"accepted"})),
                })
            })
            .await
    });
    entered_rx.await?;
    caller.abort();
    assert_eq!(
        fixture.finished(id).await?.state,
        ControlOperationState::ServiceAccepted
    );
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn executor_panic_after_send_is_unknown_and_shutdown_joins_owner(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let operation = fixture
        .coordinator
        .launch(
            fixture.launch("panic", false, Duration::from_secs(5)),
            |context| async move {
                context
                    .before_send(ControlSendPhase::ParameterWrite)
                    .await?;
                panic!("isolated driver fault after its durable send grant");
            },
        )
        .await?;
    assert_eq!(
        fixture.finished(operation.operation_id).await?.state,
        ControlOperationState::Indeterminate
    );
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn deadline_exposes_unknown_but_retains_completion_and_resource_ownership(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let (finish_tx, finish_rx) = oneshot::channel();
    let (sent_tx, sent_rx) = oneshot::channel();
    let operation = fixture
        .coordinator
        .launch(
            fixture.launch("late-partial", false, Duration::from_millis(1500)),
            |context| async move {
                context.before_send(ControlSendPhase::Action).await?;
                let _ = sent_tx.send(());
                context.cancellation().cancelled().await;
                finish_rx.await.map_err(|_| {
                    DriverError::ExecutionError("Native completion fixture closed".into())
                })?;
                Ok(ControlOutcome::Indeterminate {
                    reason: "Second response missing".into(),
                    evidence: Some(json!({"acceptedItems":[0],"unknownItems":[1]})),
                })
            },
        )
        .await?;
    sent_rx.await?;
    assert_eq!(
        fixture.finished(operation.operation_id).await?.state,
        ControlOperationState::Indeterminate
    );
    assert_eq!(fixture.coordinator.status().active_operations, 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(10), fixture.coordinator.shutdown())
            .await
            .is_err()
    );
    assert_eq!(fixture.coordinator.status().active_operations, 1);
    finish_tx
        .send(())
        .map_err(|_| "completion owner disappeared")?;
    fixture.coordinator.shutdown().await?;
    let (operation, events) = fixture
        .coordinator
        .snapshot(operation.operation_id)
        .await?
        .ok_or("missing operation")?;
    assert_eq!(operation.state, ControlOperationState::Indeterminate);
    assert!(events.iter().any(
        |event| event
            .evidence
            .as_ref()
            .is_some_and(
                |evidence| evidence["driverCompletion"]["evidence"]["acceptedItems"] == json!([0])
            )
    ));
    assert_eq!(fixture.coordinator.status().active_operations, 0);
    Ok(())
}

#[tokio::test]
async fn late_positive_termination_report_closes_unknown_without_erasing_it(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let (complete_tx, complete_rx) = oneshot::channel();
    let operation = fixture
        .coordinator
        .launch(
            fixture.launch("late-termination-report", true, Duration::from_millis(150)),
            move |context| async move {
                context.before_send(ControlSendPhase::Operate).await?;
                context.cancellation().cancelled().await;
                complete_rx.await.map_err(|_| {
                    DriverError::ExecutionError("Fixture completion released".into())
                })?;
                Ok(ControlOutcome::ProtocolSucceeded {
                    evidence: json!({"association":42,"verifiedTermination":7}),
                    response: None,
                })
            },
        )
        .await?;
    assert_eq!(
        fixture.finished(operation.operation_id).await?.state,
        ControlOperationState::Indeterminate
    );
    complete_tx
        .send(())
        .map_err(|_| "Completion owner disappeared")?;
    fixture.coordinator.shutdown().await?;
    let (operation, events) = fixture
        .coordinator
        .snapshot(operation.operation_id)
        .await?
        .ok_or("missing operation")?;
    assert_eq!(operation.state, ControlOperationState::ProtocolSucceeded);
    assert!(events
        .iter()
        .any(|event| event.state == ControlOperationState::Indeterminate));
    assert!(operation.completion_fingerprint.is_some());
    Ok(())
}

#[tokio::test]
async fn operator_cancellation_is_owned_and_prevents_operate_before_releasing_selection(
) -> Result<(), Box<dyn Error>> {
    use ng_gateway_models::authentication::{
        AuthenticationAuthority, ControlRegistrationSession, Permission,
    };
    use ng_gateway_models::domain::control_request::CancelControlRequest;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let fixture =
        Fixture::with_database(ControlSettings::default(), TempDir::new()?, auth.db.clone())
            .await?;
    let permission = Permission::operation(
        ng_gateway_models::enums::common::EntityType::Point,
        ng_gateway_models::enums::common::Operation::Write,
        "point:write",
    );
    let lease = auth.service.control_lease(&principal, permission).await?;
    let decision = auth.service.dispatch_authorization(&lease).await?;
    let mut launch = fixture.launch("operator-selected", false, Duration::from_secs(10));
    launch.registration.principal = format!("user:{}", principal.user_id);
    launch.registration.scope = "control".into();
    launch.registration.session = Some(ControlRegistrationSession::try_from(&principal)?);
    launch.registration.binding.footprints = vec![ControlFootprint::Object {
        space: "iec61850.mms.control".into(),
        key: "Plant/GGIO1$CO$SPCSO1".into(),
    }];
    launch.target.binding = launch.registration.binding.clone();
    launch.user_authority = Some(ControlUserAuthorization {
        authority: Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        lease,
    });
    let (selected_tx, selected_rx) = oneshot::channel();
    let (continue_tx, continue_rx) = oneshot::channel();
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let (confirm_tx, confirm_rx) = oneshot::channel();
    let operation = fixture
        .coordinator
        .launch(launch, move |context| async move {
            context.before_send(ControlSendPhase::Select).await?;
            context
                .selected(json!({"service":"SelectAccepted","association":42}))
                .await?;
            let _ = selected_tx.send(());
            continue_rx
                .await
                .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
            assert!(context
                .before_send(ControlSendPhase::Operate)
                .await
                .is_err());
            context.before_send(ControlSendPhase::Cancel).await?;
            let _ = cancel_tx.send(());
            confirm_rx
                .await
                .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
            Ok(ControlOutcome::SelectionCancelled {
                evidence: json!({"service":"CancelAccepted","association":42}),
            })
        })
        .await?;
    selected_rx.await?;
    let request = CancelControlRequest {
        idempotency_key: "cancel-live-original".into(),
        expected_fingerprint: operation.fingerprint.clone(),
        reason: "Operator confirmed original selection should be released".into(),
    };
    let accepted = fixture
        .coordinator
        .request_cancellation(
            operation.operation_id,
            request.clone(),
            principal.clone(),
            decision.policy_revision,
        )
        .await?;
    assert_eq!(accepted.state, ControlOperationState::Selected);
    assert!(accepted.cancellation.is_some());
    assert!(fixture.coordinator.has_live_owner(operation.operation_id));
    continue_tx.send(()).map_err(|_| "continue owner stopped")?;
    cancel_rx.await?;
    let after = fixture
        .coordinator
        .get(operation.operation_id)
        .await?
        .ok_or("operation missing")?;
    assert_eq!(after.phase, Some(ControlSendPhase::Cancel));
    assert_eq!(after.phase_mask & ControlSendPhase::Operate.bit(), 0);
    assert_eq!(fixture.coordinator.status().active_operations, 1);
    confirm_tx.send(()).map_err(|_| "confirm owner stopped")?;
    let finished = fixture.finished(operation.operation_id).await?;
    assert_eq!(finished.state, ControlOperationState::Cancelled);
    fixture.coordinator.shutdown().await?;
    // This owner stopped accepting new mutations; durable retry is checked through a fresh owner.
    let replay = ControlCoordinator::new(auth.db.clone(), ControlSettings::default())?;
    replay.recover().await?;
    let retried = replay
        .request_cancellation(
            operation.operation_id,
            request,
            principal,
            decision.policy_revision,
        )
        .await?;
    assert_eq!(retried.state, ControlOperationState::Cancelled);
    assert_eq!(retried.cancellation, finished.cancellation);
    assert!(!replay.has_live_owner(operation.operation_id));
    replay.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}
