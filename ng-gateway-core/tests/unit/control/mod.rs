//! Actual SQLite and owned async dispatch: no field device or network is contacted.
use super::*;
use crate::{
    auth::tests::Fixture as TestsFixture,
    control_runtime::{ControlPersistence, ControlRuntime},
    northward::manager::NGNorthwardManager,
    request_input_fixture,
    southward::NGSouthwardManager,
};
use ::chrono::{Duration as ChronoDuration, Utc as ChronoUtc};
use ng_gateway_common::metrics::NGMetricsHub;
use ng_gateway_domain::{
    authentication::{AuthenticationAuthority, ControlRegistrationSession, Permission},
    domain::{
        control::{ControlRouteProposal, ControlVerification},
        control_request::{CancelControlRequest, CreateControlAuthority},
    },
    enums::common::{EntityType, Operation},
    error::storage::StorageError,
    settings::{ExtensionStoreSettings, Southward, Sqlite},
};
use ng_gateway_models::{
    broker::IngressReceipt,
    control::binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    generation::{ConfigEpoch, SessionEpoch},
    identity::OperationId,
    value::NGValue,
};
use ng_gateway_native::{budget::HostBudgetProvider, ingress::NorthwardIngressProvider};
use ng_gateway_repository::{
    control_operation::SqliteControlHistoryReader, installation::SqliteRepository,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use ng_gateway_sdk::{
    engineering,
    ffi::ingress::NativeNorthwardIngress,
    ingress::IngressGeneration,
    northward::{model::WritePoint, NorthwardEvent},
    revocation, sdk,
};
use ng_gateway_test_support::sqlite::{self, InstalledSqlite};
use sea_orm::{
    sqlx::sqlite::SqliteOperation, ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement,
};
use serde_json::json;
use std::{
    error::Error,
    future::{poll_fn, Future},
    io::Result as StdResult,
    num::NonZeroU64,
    pin::pin,
    sync::{atomic::AtomicUsize, mpsc as blocking, Weak},
    task::Poll,
    time::Instant as TimeInstant,
};
use tempfile::TempDir;
use tokio::{
    runtime::{Builder, Handle},
    sync::{mpsc, oneshot, watch},
    task, time,
};
use uuid::Uuid;

#[path = "native_progress.rs"]
mod native_progress;

#[tokio::test]
async fn native_receipt_requires_a_committed_control_operation() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let original = fixture.coordinator.original.clone();
    let max_payload = usize::try_from(fixture.coordinator.capacity().max_request_bytes)?;
    let (sender, mut events) = mpsc::channel(1);
    let provider = NorthwardIngressProvider::new(
        &original,
        Handle::current(),
        NonZeroU64::MIN,
        sender,
        Arc::new(move || max_payload),
    )?;
    // SAFETY: This test keeps the installed original host sink alive through the receipt.
    let receiving_budget = HostBudgetProvider::retained_sdk(&original)?;
    let native =
        // SAFETY: The test keeps both ingress callbacks and their receiving budget live through installation.
        unsafe { NativeNorthwardIngress::from_abi(provider.callbacks(), &receiving_budget) }?;
    let event = NorthwardEvent::WritePoint(WritePoint {
        received_at: TimeInstant::now(),
        request_id: "native-sqlite-write".into(),
        idempotency_key: "native-sqlite-intent".parse().expect("fixture key"),
        point_id: 17,
        value: NGValue::Boolean(true),
        timestamp: ChronoUtc::now(),
        timeout_ms: Some(1000),
    });
    let mut forward = Box::pin(native.forward(event.into()));
    if let Poll::Ready(result) = futures::poll!(forward.as_mut()) {
        return Err(format!("expected native.forward to remain pending, got {result:?}").into());
    }
    let envelope = time::timeout(Duration::from_secs(2), events.recv())
        .await?
        .ok_or("the original host never received a native write")?;
    let (event, receipt, transport) = envelope.into_parts();
    let Ok(NorthwardEvent::WritePoint(request)) = event.event else {
        return Err("the original host received the wrong native event".into());
    };
    assert!(transport.is_some());
    if let Poll::Ready(result) = futures::poll!(forward.as_mut()) {
        return Err(format!("expected native.forward to remain pending, got {result:?}").into());
    }

    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let launch = fixture.launch(
        request.idempotency_key.as_ref(),
        false,
        Duration::from_secs(60),
    );
    let RegistrationOutcome::Created { operation, .. } = fixture
        .repository()
        .control_operations()
        .register(
            sqlite::control_registration(&launch.registration, &receiving)?,
            fixture.coordinator.capacity(),
            &receiving,
        )
        .await?
    else {
        return Err("the native request did not create a new durable SQLite registration".into());
    };
    let readback = fixture
        .coordinator
        .get(operation.operation_id, &receiving)
        .await?
        .ok_or("SQLite did not contain the registered operation")?;
    assert_eq!(readback.state, ControlOperationState::Registered);
    receipt
        .ok_or("the original host receipt was not retained")?
        .send(IngressReceipt::Registered(readback.operation_id))
        .map_err(|_| "the native operation stopped before receipt")?;
    assert_eq!(
        time::timeout(Duration::from_secs(2), forward).await??,
        IngressReceipt::Registered(readback.operation_id)
    );
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn failed_restart_recovery_keeps_control_execution_fenced() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let original = fixture.coordinator.original.clone();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let db = fixture.database();
    let launch = fixture.launch("restart-recovery-failure", false, Duration::from_secs(60));
    let RegistrationOutcome::Created { operation, .. } = fixture
        .repository()
        .control_operations()
        .register(
            sqlite::control_registration(&launch.registration, &receiving)?,
            fixture.coordinator.capacity(),
            &receiving,
        )
        .await?
    else {
        return Err("expected one new registered operation".into());
    };
    let id = operation.operation_id;
    drop(launch);
    fixture.coordinator.shutdown().await?;
    fixture.repository().close().await?;
    let installed = InstalledSqlite::open_at(&fixture.directory.path().join("control.db")).await?;
    db.execute_unprepared(
        "CREATE TRIGGER refuse_restart_recovery BEFORE INSERT ON control_operation_event
         WHEN NEW.state = 'cancelled'
         BEGIN SELECT RAISE(ABORT, 'fixture refuses restart recovery'); END",
    )
    .await?;

    let recovery = installed.control_recovery();
    let history = installed.control_history();
    let coordinator = ControlCoordinator::new(
        installed.control_operations(),
        ControlSettings::default(),
        original,
    )?;
    let failure = coordinator.recover(recovery.as_ref(), &receiving).await;
    assert!(matches!(
        failure,
        Err(NGError::StorageError(StorageError::DBError(cause)))
            if cause.to_string().contains("fixture refuses restart recovery")
    ));
    assert!(!coordinator.execution_available());
    {
        let read = fixture.receiving()?;
        let (state, events) = history
            .read_snapshot(id, &read)
            .await?
            .ok_or("recovery removed the registered operation")?;
        assert_eq!(state.state, ControlOperationState::Registered);
        assert_eq!(events.len(), 1);
    }

    db.execute_unprepared("DROP TRIGGER refuse_restart_recovery")
        .await?;
    coordinator.recover(recovery.as_ref(), &receiving).await?;
    assert!(coordinator.execution_available());
    {
        let read = fixture.receiving()?;
        let (recovered, events) = history
            .read_snapshot(id, &read)
            .await?
            .ok_or("recovery removed the operation")?;
        assert_eq!(recovered.state, ControlOperationState::Cancelled);
        assert!(!coordinator.has_live_owner(id));
        assert_eq!(events.len(), 2);
    }
    coordinator.shutdown().await?;
    installed.close().await?;
    Ok(())
}

/// Keep the new cancellation registration while the original task still owns its durable row.
#[tokio::test]
async fn live_registry_stale_drop_keeps_current_registration() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let (retire, retained) = oneshot::channel();
    let operation = fixture
        .coordinator
        .launch(
            fixture.launch("live-registry-generation", false, Duration::from_secs(5)),
            move |_| async move {
                retained
                    .await
                    .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
                Ok(ControlOutcome::NotSent {
                    reason: "fixture never acquired a send grant".into(),
                    evidence: json!({"sent":0}),
                })
            },
        )
        .await?;
    let id = operation.operation_id;
    let registry = Arc::clone(&fixture.coordinator.active);
    let original = registry
        .lookup(id)?
        .ok_or("original invocation did not register")?;
    let stale = registry.register(id, original.owner())?;
    let current = registry.register(id, original.owner())?;
    drop(stale);
    let current_is_live = fixture.coordinator.has_live_owner(id);
    assert!(!original.is_current()?);
    let status_receiving = DataLease::from(ByteLease::new(fixture.coordinator.original.clone()));
    assert_eq!(
        fixture
            .coordinator
            .status(&status_receiving)?
            .active_operations,
        1
    );
    drop(current);
    retire
        .send(())
        .map_err(|_| "original invocation retired early")?;
    let completed = fixture.finished(id).await?;
    drop(original);
    fixture.coordinator.shutdown().await?;
    assert!(
        current_is_live,
        "stale guard removed the current cancellation registration"
    );
    assert_eq!(completed.phase, None);
    Ok(())
}

/// Readiness and new execution admission must observe a failed live registry.
#[tokio::test]
async fn live_registry_fault_closes_admission_and_status() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    fixture.coordinator.active.close();
    let status_receiving = DataLease::from(ByteLease::new(fixture.coordinator.original.clone()));
    let status = fixture.coordinator.status(&status_receiving)?;
    let refused = matches!(
        fixture.coordinator.admit(),
        Err(NGError::ServiceUnavailable)
    );
    fixture.coordinator.shutdown().await?;
    assert!(
        !status.available,
        "failed live registry left control readiness open"
    );
    assert_eq!(
        status.fault.as_deref(),
        Some("Live control cancellation registry is unavailable")
    );
    assert!(refused);
    Ok(())
}

/// An acknowledged owner keeps its occupancy while the failed registry fences sending.
#[tokio::test]
async fn live_registry_failure_keeps_occupied_owner_and_fences_send() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new().await?;
    let (resume, retained) = oneshot::channel();
    let (observed, result) = oneshot::channel();
    let operation = fixture
        .coordinator
        .launch(
            fixture.launch("registry-fault-before-send", false, Duration::from_secs(5)),
            move |context| async move {
                retained
                    .await
                    .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
                let permission = context.before_send(ControlSendPhase::Action).await;
                let _ = observed.send(matches!(
                    &permission,
                    Err(DriverError::InvalidStateError(_))
                ));
                permission?;
                Ok(ControlOutcome::ProtocolSucceeded {
                    evidence: json!({"unexpectedGrant":true}),
                    response: None,
                })
            },
        )
        .await?;
    fixture.coordinator.active.close();
    let holding = fixture.coordinator.quota_snapshot();
    assert_eq!(holding.pending.used.0, 1);
    assert!(!holding.accepting);
    resume
        .send(())
        .map_err(|_| "original execution retired before release")?;
    assert!(result.await?, "failed registry still granted a native send");
    let completed = fixture.finished(operation.operation_id).await?;
    assert_eq!(completed.state, ControlOperationState::FailedBeforeDispatch);
    assert_eq!(completed.phase, None);
    fixture.coordinator.shutdown().await?;
    assert_eq!(fixture.coordinator.quota_snapshot().pending.used.0, 0);
    Ok(())
}

/// The generic durable owner admits immediate and late definitive batch completion.
#[tokio::test]
async fn action_protocol_partial_completion_preserves_audit_and_late_acceptance_cannot_clear_unknown(
) -> Result<(), Box<dyn Error>> {
    for late in [false, true] {
        for phase in [ControlSendPhase::Action, ControlSendPhase::Operate] {
            let fixture = Fixture::new().await?;
            let (retained, original) = oneshot::channel();
            let evidence = json!({"commands":[{"result":"protocolSucceeded","actCon":7,"actTerm":10},{"result":"notSent"}]});
            let native_evidence = evidence.clone();
            let operation=fixture.coordinator.launch(fixture.launch("definite-partial",true,Duration::from_secs(3)),move |context| async move {
            context.validate_completion_evidence(json!({"driverCompletion":{"kind":"partialProtocolCompletion","evidence":native_evidence}})).await?;
            if phase == ControlSendPhase::Operate {
                context.before_send(ControlSendPhase::Select).await?;
                context.selected(json!({"select":"confirmed","association":42})).await?;
            }
            context.before_send(phase).await?;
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
                let history_receiving = Shared::try_new(&fixture.coordinator.original, || {
                    DataLease::from(ByteLease::new(fixture.coordinator.original.clone()))
                })?;
                assert_eq!(
                    fixture
                        .history
                        .read_snapshot(operation.operation_id, &history_receiving)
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
            let completed = fixture.finished(operation.operation_id).await?;
            let snapshot = fixture
                .history
                .read_snapshot(operation.operation_id, context.receiving())
                .await?;
            assert_eq!(
                completed.state,
                ControlOperationState::PartialProtocolCompleted,
                "late={late} phase={phase:?} actual durable history: {snapshot:?}"
            );
            assert!(!fixture.channel_occupied(1).await?);
            fixture.coordinator.shutdown().await?;
        }
    }
    Ok(())
}

/// Native zero-send proof after the caller deadline closes unknown without replay.
#[tokio::test]
async fn late_proven_zero_send_reconciles_the_original_dispatch_grant() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new().await?;
    let (release, held) = oneshot::channel();
    let (grant_ready, granted) = oneshot::channel();
    let operation = fixture
        .coordinator
        .launch(
            fixture.launch("native-zero-send", true, Duration::from_secs(3)),
            move |context| async move {
                context
                    .before_send(ControlSendPhase::ParameterWrite)
                    .await?;
                grant_ready.send(()).map_err(|_| {
                    DriverError::ExecutionError(
                        "The test stopped observing the dispatch grant".into(),
                    )
                })?;
                held.await
                    .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
                Ok(ControlOutcome::NotSent {
                    reason: "native queue expired before writer claim".into(),
                    evidence: json!({"sent":0}),
                })
            },
        )
        .await?;
    time::timeout(Duration::from_secs(5), granted)
        .await
        .map_err(|_| "The driver did not observe its dispatch grant")??;
    let pending = fixture.finished(operation.operation_id).await?;
    assert_eq!(pending.state, ControlOperationState::Indeterminate);
    assert_eq!(pending.phase, Some(ControlSendPhase::ParameterWrite));
    drop(pending);
    assert!(fixture.channel_occupied(1).await?);
    release
        .send(())
        .map_err(|_| "The late driver outcome lost its owner")?;
    let history_receiving = fixture.receiving()?;
    time::timeout(Duration::from_secs(5), async {
        loop {
            let changed = fixture.coordinator.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let (operation, _) = fixture
                .history
                .read_snapshot(operation.operation_id, &history_receiving)
                .await?
                .ok_or("missing operation")?;
            if operation.state == ControlOperationState::FailedBeforeDispatch {
                break;
            }
            assert_eq!(operation.state, ControlOperationState::Indeterminate);
            changed.await;
        }
        Ok::<_, Box<dyn Error>>(())
    })
    .await
    .map_err(|_| "The original late zero-send proof was not persisted")??;
    assert!(!fixture.channel_occupied(1).await?);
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

/// An execution violating its declared envelope retains only its own physical lock.
#[tokio::test]
async fn oversized_actual_completion_is_uncertain_without_poisoning_other_targets(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::with_settings(ControlSettings {
        max_event_bytes: 1024,
        ..ControlSettings::default()
    })
    .await?;
    let first = fixture
        .coordinator
        .launch(
            fixture.launch("broken-report", false, Duration::from_secs(2)),
            |context| async move {
                context
                    .validate_completion_evidence(
                        json!({"driverCompletion":{"kind":"serviceAccepted","response":true}}),
                    )
                    .await?;
                context.before_send(ControlSendPhase::Action).await?;
                Ok(ControlOutcome::ServiceAccepted {
                    response: Some(json!("over".repeat(2048))),
                })
            },
        )
        .await?;
    let uncertain = fixture.finished(first.operation_id).await?;
    assert_eq!(uncertain.state, ControlOperationState::Indeterminate);
    assert!(fixture.channel_occupied(1).await?);
    assert!(fixture.coordinator.new_execution_available());
    let second = fixture
        .coordinator
        .launch(
            fixture.launch("healthy", false, Duration::from_secs(2)),
            |context| async move {
                context.before_send(ControlSendPhase::Action).await?;
                Ok(ControlOutcome::ServiceAccepted {
                    response: Some(json!(true)),
                })
            },
        )
        .await?;
    assert_eq!(
        fixture.finished(second.operation_id).await?.state,
        ControlOperationState::ServiceAccepted
    );
    assert!(fixture.channel_occupied(1).await?);
    fixture.coordinator.shutdown().await?;
    // Indeterminate is deliberately observable before the independently retained
    // completion is appended. A successful drain must include the latter write.
    let receipt = fixture.receiving()?;
    let retained = fixture
        .coordinator
        .get(first.operation_id, &receipt)
        .await?
        .ok_or("missing retained operation")?;
    assert!(retained.completion_fingerprint.is_some());
    assert_eq!(retained.state, ControlOperationState::Indeterminate);
    Ok(())
}

/// These preflight and status cases use an unavailable installed store.
pub(super) async fn closed_control_store() -> Result<Arc<SqliteControlOperations>, Box<dyn Error>> {
    let database = InstalledSqlite::new().await?;
    let installation = database.open_repository().await?;
    let store = installation.control_operations();
    installation.close().await?;
    Ok(store)
}

pub(crate) struct Fixture {
    db: DatabaseConnection,
    pub(crate) coordinator: Arc<ControlCoordinator>,
    history: Arc<SqliteControlHistoryReader>,
    authority_id: PhysicalAuthorityId,
    repository: Arc<SqliteRepository>,
    directory: TempDir,
}
impl Fixture {
    pub(crate) fn database(&self) -> DatabaseConnection {
        assert!(self.directory.path().is_dir());
        self.db.clone()
    }

    /// Borrow the installation that supplied this fixture's coordinator pool.
    pub(crate) fn repository(&self) -> &SqliteRepository {
        &self.repository
    }

    /// Allocate the read witness from the coordinator's actual original domain.
    pub(crate) fn receiving(&self) -> StdResult<Shared<DataLease>> {
        let original = &self.coordinator.original;
        Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
    }

    /// Observe committed physical occupancy in this fixture's actual pool.
    async fn channel_occupied(&self, channel_id: i32) -> Result<bool, ControlError> {
        Ok(self
            .db
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT operation_id FROM control_operation_occupancy WHERE channel_id=? LIMIT 1",
                vec![channel_id.into()],
            ))
            .await?
            .is_some())
    }

    async fn new() -> Result<Self, Box<dyn Error>> {
        Self::with_settings(ControlSettings::default()).await
    }
    pub(crate) async fn with_settings(settings: ControlSettings) -> Result<Self, Box<dyn Error>> {
        let directory = TempDir::new()?;
        let path = directory.path().join("control.db");
        let (repository, db) = InstalledSqlite::open_at_with_pool(&path).await?;
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        Self::with_database(settings, directory, Arc::new(repository), db, original).await
    }

    /// Use the installation that owns both authentication and control storage.
    pub(crate) async fn with_database(
        settings: ControlSettings,
        directory: TempDir,
        repository: Arc<SqliteRepository>,
        db: DatabaseConnection,
        original: ByteBudget,
    ) -> Result<Self, Box<dyn Error>> {
        for sql in [
            "PRAGMA foreign_keys=ON",
            "PRAGMA journal_mode=DELETE",
            "PRAGMA synchronous=EXTRA",
        ] {
            db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
                .await?;
        }
        db.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
            vec![
                sdk::SDK_BOOT_CONTRACT.into(),
                sdk::SDK_VERSION.into(),
                "a".repeat(64).into(),
            ],
        ))
        .await?;
        for sql in [
            "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'fixture','{}','{}')",
            "INSERT INTO device(id,channel_id,device_name,device_type,driver_config) VALUES(7,1,'fixture','fixture','{}')",
        ] {
            db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql)).await?;
        }
        let coordinator =
            ControlCoordinator::new(repository.control_operations(), settings, original)?;
        let receiving = Shared::try_new(&coordinator.original, || {
            DataLease::from(ByteLease::new(coordinator.original.clone()))
        })?;
        let authority_id = PhysicalAuthorityId::try_from(Uuid::new_v4())?;
        let authorities = repository.control_authority();
        authorities
            .create(
                authority_id,
                "isolated fixture".into(),
                "engineer:1",
                coordinator.capacity(),
                &receiving,
            )
            .await?;
        let verification = || ControlVerification {
            principal: "engineer:1".into(),
            reason: "Verified isolated fixture identity".into(),
            evidence: json!({"fixture":true}),
        };
        authorities
            .verify(
                authority_id,
                1_i64.try_into()?,
                verification(),
                coordinator.capacity(),
                &receiving,
            )
            .await?;
        authorities
            .propose_route(
                ControlRouteProposal {
                    authority_id,
                    channel_id: 1.try_into()?,
                    device_id: 7.try_into()?,
                    expected_revision: None,
                    route_snapshot: json!({"fixture":true}),
                },
                "engineer:1",
                "Fixture route",
                coordinator.capacity(),
                &receiving,
            )
            .await?;
        authorities
            .verify_route(
                7.try_into()?,
                1_i64.try_into()?,
                verification(),
                coordinator.capacity(),
                &receiving,
            )
            .await?;
        coordinator
            .recover(repository.control_recovery().as_ref(), &receiving)
            .await?;
        Ok(Self {
            db,
            coordinator,
            history: repository.control_history(),
            authority_id,
            repository,
            directory,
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
        let input_credit = Shared::try_new(&self.coordinator.original, || {
            DataLease::from(ByteLease::new(self.coordinator.original.clone()))
        })
        .expect("fixture control input receipt admission");
        let generation = IngressGeneration {
            config_epoch: ConfigEpoch::from_raw(9).expect("nonzero test epoch"),
            session_epoch: SessionEpoch::from_raw(42).expect("nonzero test epoch"),
        };
        let mut target_snapshot = sqlite::resolution(1, 7, key);
        Arc::make_mut(&mut target_snapshot).association = generation;
        ControlLaunch {
            feedback_store: Weak::new(),
            input_credit,
            execution: ControlExecution::App {
                _admission: self
                    .coordinator
                    .admit()
                    .expect("fixture control admission has configured capacity"),
            },
            registration: ControlRegistration {
                broker: None,
                session: None,
                operation_id: Uuid::new_v4().try_into().expect("fixture operation"),
                principal: "app:1".into(),
                scope: "test".into(),
                idempotency_key: key.parse().expect("fixture key"),
                client_request: sqlite::intent(&json!({"value":true})),
                target_snapshot,
                channel_id: 1i32.try_into().expect("valid fixture channel_id"),
                device_id: 7i32.try_into().expect("valid fixture device_id"),
                authority_binding_revision: 2u64
                    .try_into()
                    .expect("valid fixture authority_binding_revision"),
                binding: binding.clone(),
                configuration_revision: 1u64
                    .try_into()
                    .expect("valid fixture configuration_revision"),
                deadline: Utc::now() + ChronoDuration::seconds(30),
            },
            target: ControlTarget {
                channel_id: 1i32.try_into().expect("valid fixture channel_id"),
                device_id: 7i32.try_into().expect("valid fixture device_id"),
                binding,
                authority_binding_revision: 2u64
                    .try_into()
                    .expect("valid fixture authority_binding_revision"),
                configuration_revision: 1u64
                    .try_into()
                    .expect("valid fixture configuration_revision"),
                generation,
            },
            deadline: Instant::now() + duration,
            source_cancel: None,
            check_authority: Arc::new(|| Ok(())),
        }
    }
    pub(crate) async fn finished(
        &self,
        id: OperationId,
    ) -> Result<BackingOwner<ControlOperation, ByteLease>, Box<dyn Error>> {
        let receiving = self.receiving()?;
        let operation = self
            .coordinator
            .wait(id, Instant::now() + Duration::from_secs(5), &receiving)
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

#[tokio::test]
async fn stop_admission_rejects_prepared_control_but_accepts_owned_completion(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    // Request parsing and execution admission happened before stop; this is
    // not a physical control owner until launch registers its task.
    let late = fixture.launch("stop-unregistered", false, Duration::from_secs(5));
    let late_id = late.registration.operation_id;
    let sends = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&sends);
    let (release, wait) = oneshot::channel();
    let owned = fixture
        .coordinator
        .launch(
            fixture.launch("stop-owned", false, Duration::from_secs(5)),
            move |context| async move {
                wait.await.map_err(|_| DriverError::ServiceUnavailable)?;
                context
                    .before_send(ControlSendPhase::ParameterWrite)
                    .await?;
                observed.fetch_add(1, Ordering::SeqCst);
                Ok(ControlOutcome::ServiceAccepted { response: None })
            },
        )
        .await?;
    let lock = fixture.coordinator.tasks.lock().await;
    let observed = Arc::clone(&sends);
    let mut late = pin!(fixture.coordinator.launch(late, move |_| async move {
        observed.fetch_add(1, Ordering::SeqCst);
        Err(DriverError::ServiceUnavailable)
    }));
    poll_fn(|cx| {
        assert!(late.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    fixture.coordinator.close_admission();
    assert!(!fixture.coordinator.new_execution_available());
    drop(lock);
    assert!(matches!(late.await, Err(NGError::ServiceUnavailable)));
    assert!(fixture
        .coordinator
        .store
        .read_operation(late_id, &fixture.receiving()?)
        .await?
        .is_none());
    release
        .send(())
        .map_err(|_| "owned control lost its waiter")?;
    assert_eq!(
        fixture.finished(owned.operation_id).await?.state,
        ControlOperationState::ServiceAccepted
    );
    assert_eq!(sends.load(Ordering::SeqCst), 1);
    fixture.coordinator.shutdown().await?;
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
        let history_receiving = Shared::try_new(&fixture.coordinator.original, || {
            DataLease::from(ByteLease::new(fixture.coordinator.original.clone()))
        })?;
        let (_, events) = fixture
            .history
            .read_snapshot(registered.operation_id, &history_receiving)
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
    contender.registration.target_snapshot = sqlite::resolution(1, 7, "concurrent-a");
    Arc::make_mut(&mut contender.registration.target_snapshot).association =
        contender.target.generation;
    let invoked = Arc::new(AtomicUsize::new(0));
    let competing_invoked = Arc::clone(&invoked);
    let concurrent = time::timeout(Duration::from_secs(3), async {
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
    assert!(!fixture.channel_occupied(1).await?);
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
    let history_receiving = Shared::try_new(&fixture.coordinator.original, || {
        DataLease::from(ByteLease::new(fixture.coordinator.original.clone()))
    })?;
    let (operation, events) = fixture
        .history
        .read_snapshot(operation.operation_id, &history_receiving)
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
    assert!(
        fixture
            .channel_occupied(operation.channel_id.into())
            .await?
    );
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
    let history_receiving = Shared::try_new(&fixture.coordinator.original, || {
        DataLease::from(ByteLease::new(fixture.coordinator.original.clone()))
    })?;
    let (operation, events) = fixture
        .history
        .read_snapshot(registered.operation_id, &history_receiving)
        .await?
        .ok_or("missing released control")?;
    assert_eq!(operation.state, ControlOperationState::ServiceAccepted);
    assert!(events
        .iter()
        .any(|event| event.state == ControlOperationState::Indeterminate));
    assert!(
        !fixture
            .channel_occupied(operation.channel_id.into())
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
    assert!(!fixture.channel_occupied(1).await?);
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
    let history_receiving = Shared::try_new(&fixture.coordinator.original, || {
        DataLease::from(ByteLease::new(fixture.coordinator.original.clone()))
    })?;
    let (result, events) = fixture
        .history
        .read_snapshot(operation.operation_id, &history_receiving)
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
                time::sleep(Duration::from_secs(5)).await;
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
    fixture.db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite,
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
                time::sleep(Duration::from_millis(25)).await;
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
    let status_receiving = DataLease::from(ByteLease::new(fixture.coordinator.original.clone()));
    assert_eq!(
        fixture
            .coordinator
            .status(&status_receiving)?
            .active_operations,
        1
    );
    assert!(
        time::timeout(Duration::from_millis(10), fixture.coordinator.shutdown())
            .await
            .is_err()
    );
    assert_eq!(
        fixture
            .coordinator
            .status(&status_receiving)?
            .active_operations,
        1
    );
    finish_tx
        .send(())
        .map_err(|_| "completion owner disappeared")?;
    fixture.coordinator.shutdown().await?;
    let history_receiving = Shared::try_new(&fixture.coordinator.original, || {
        DataLease::from(ByteLease::new(fixture.coordinator.original.clone()))
    })?;
    let (operation, events) = fixture
        .history
        .read_snapshot(operation.operation_id, &history_receiving)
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
    assert_eq!(
        fixture
            .coordinator
            .status(&status_receiving)?
            .active_operations,
        0
    );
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
    let history_receiving = Shared::try_new(&fixture.coordinator.original, || {
        DataLease::from(ByteLease::new(fixture.coordinator.original.clone()))
    })?;
    let (operation, events) = fixture
        .history
        .read_snapshot(operation.operation_id, &history_receiving)
        .await?
        .ok_or("missing operation")?;
    assert_eq!(operation.state, ControlOperationState::ProtocolSucceeded);
    assert!(events
        .iter()
        .any(|event| event.state == ControlOperationState::Indeterminate));
    assert!(operation.completion_fingerprint.is_some());
    Ok(())
}

/// On the fixture's only reader, SQLite evaluates the final column only on
/// whole-row reads. The independent writer retains the complete original.
async fn require_scalar_cancel_read(
    auth: &TestsFixture,
    fixture: &Fixture,
    id: OperationId,
) -> Result<(), Box<dyn Error>> {
    let receiving = fixture.receiving()?;
    assert!(fixture.coordinator.get(id, &receiving).await?.is_some());
    auth.reader.execute_unprepared(
        "CREATE TEMP VIEW control_operation AS SELECT *, abs(-9223372036854775808) AS reject_full_row FROM main.control_operation"
    ).await?;
    assert!(matches!(
        fixture.coordinator.get(id, &receiving).await,
        Err(NGError::Error(message)) if message.contains("integer overflow")
    ));
    Ok(())
}

#[tokio::test]
async fn operator_cancellation_is_owned_and_prevents_operate_before_releasing_selection(
) -> Result<(), Box<dyn Error>> {
    for iec104_batch in [false, true] {
        let auth = TestsFixture::new().await?;
        let principal = auth.ready().await?;
        let repository = auth.repository();
        let recovery = repository.control_recovery();
        let fixture = Fixture::with_database(
            ControlSettings::default(),
            TempDir::new()?,
            repository,
            auth.db.clone(),
            auth.original_runtime.clone(),
        )
        .await?;
        let metrics = Arc::new(NGMetricsHub::new()?);
        let southward = Arc::new(NGSouthwardManager::new(
            Default::default(),
            Arc::clone(&metrics),
            Arc::new(Southward::default()),
            Arc::new(revocation::Unavailable),
            Arc::new(engineering::Unavailable),
            auth.original_runtime.clone().into(),
            Handle::current(),
        )?);
        let northward = NGNorthwardManager::new(
            Default::default(),
            metrics,
            Arc::clone(&southward),
            auth.repository().app_extensions(),
            Handle::current(),
            ExtensionStoreSettings::default(),
        )?;
        let runtime = ControlRuntime::new(
            Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
            Arc::clone(&fixture.coordinator),
            ControlPersistence {
                authorities: fixture.repository().control_authority(),
                driver_artifacts: fixture.repository().driver_artifacts(),
                actions: fixture.repository().control_actions(),
                activation: fixture.repository().channel_activation(),
            },
            southward,
            northward,
        );
        let permission =
            Permission::operation(EntityType::Point, Operation::WritePoint, "point:execute");
        let mut launch = fixture.launch("operator-selected", false, Duration::from_secs(10));
        let ControlExecution::App {
            _admission: admission,
        } = launch.execution
        else {
            return Err("fixture launch needs its original execution admission".into());
        };
        let lease = auth
            .service
            .control_lease(&principal, permission.clone(), Box::new(admission))
            .await?;
        let decision = auth.service.dispatch_authorization(&lease).await?;
        let mut held_authorizations = Vec::new();
        for _ in 1..ControlSettings::default().max_pending {
            let admission = fixture.coordinator.admit()?;
            held_authorizations.push(
                auth.service
                    .control_lease(&principal, permission.clone(), Box::new(admission))
                    .await?,
            );
        }
        assert!(matches!(
            fixture.coordinator.admit(),
            Err(NGError::ResourceExhausted(_))
        ));
        let occupied = fixture.coordinator.quota_snapshot();
        assert_eq!(occupied.pending.used, occupied.pending.limit);
        // The rest of this fixture observes only the selected operation's custody.
        drop(held_authorizations);
        assert_eq!(fixture.coordinator.quota_snapshot().pending.used.0, 1);

        launch.registration.principal = format!("user:{}", principal.user_id);
        launch.registration.scope = "control".into();
        launch.registration.session = Some(ControlRegistrationSession::try_from(&principal)?);
        launch.registration.binding.footprints = if iec104_batch {
            launch.registration.binding.requires_termination = true;
            vec![
                ControlFootprint::Object {
                    space: "iec104.ca-ioa".into(),
                    key: "[4660,65543]".into(),
                },
                ControlFootprint::Object {
                    space: "iec104.ca-ioa".into(),
                    key: "[4660,65544]".into(),
                },
            ]
        } else {
            vec![ControlFootprint::Object {
                space: "iec61850.mms.control".into(),
                key: "Plant/GGIO1$CO$SPCSO1".into(),
            }]
        };
        launch.target.binding = launch.registration.binding.clone();
        launch.execution = ControlExecution::User(ControlUserAuthorization {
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
            idempotency_key: "cancel-live-original".parse().expect("fixture key"),
            expected_fingerprint: operation.fingerprint,
            reason: "Operator confirmed original selection should be released".into(),
        };
        require_scalar_cancel_read(&auth, &fixture, operation.operation_id).await?;
        let accepted = runtime
            .cancel_operation_fixture(operation.operation_id, request.clone(), principal.clone())
            .await?;
        auth.reader
            .execute_unprepared("DROP VIEW temp.control_operation")
            .await?;
        assert_eq!(accepted.state, ControlOperationState::Selected);
        assert!(accepted.cancellation.is_some());
        assert!(fixture.coordinator.has_live_owner(operation.operation_id));
        continue_tx.send(()).map_err(|_| "continue owner stopped")?;
        cancel_rx.await?;
        let read_receiving = Shared::try_new(&fixture.coordinator.original, || {
            DataLease::from(ByteLease::new(fixture.coordinator.original.clone()))
        })?;
        let after = fixture
            .coordinator
            .get(operation.operation_id, &read_receiving)
            .await?
            .ok_or("operation missing")?;
        assert_eq!(after.phase, Some(ControlSendPhase::Cancel));
        assert_eq!(after.phase_mask & ControlSendPhase::Operate.bit(), 0);
        let status_receiving =
            DataLease::from(ByteLease::new(fixture.coordinator.original.clone()));
        assert_eq!(
            fixture
                .coordinator
                .status(&status_receiving)?
                .active_operations,
            1
        );
        confirm_tx.send(()).map_err(|_| "confirm owner stopped")?;
        let finished = fixture.finished(operation.operation_id).await?;
        assert_eq!(finished.state, ControlOperationState::Cancelled);
        time::timeout(Duration::from_secs(2), async {
            while fixture.coordinator.has_live_owner(operation.operation_id) {
                task::yield_now().await;
            }
        })
        .await?;
        let read_counts = || async {
            let row=fixture.database().query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                "SELECT COUNT(*) AS total,COUNT(cancellation_json) AS requests,COUNT(completion_fingerprint) AS completions,MAX(sequence) AS last FROM control_operation_event WHERE operation_id=?",
                [operation.operation_id.to_string().into()])).await?.ok_or("missing audit")?;
            Ok::<_, Box<dyn Error>>((
                row.try_get::<i64>("", "total")?,
                row.try_get::<i64>("", "requests")?,
                row.try_get::<i64>("", "completions")?,
                row.try_get::<i64>("", "last")?,
            ))
        };
        let settled = read_counts().await?;
        assert_eq!(settled.0, settled.3);
        assert_eq!((settled.1, settled.2), (1, 1));
        assert_eq!(
            u64::try_from(settled.0)?,
            finished.event_count + u64::from(finished.completion_fingerprint.is_none())
        );
        require_scalar_cancel_read(&auth, &fixture, operation.operation_id).await?;
        let duplicate = runtime
            .cancel_operation_fixture(operation.operation_id, request.clone(), principal.clone())
            .await?;
        auth.reader
            .execute_unprepared("DROP VIEW temp.control_operation")
            .await?;
        assert_eq!(duplicate.cancellation, finished.cancellation);
        assert_eq!(read_counts().await?, settled);
        assert_eq!(duplicate.event_count, u64::try_from(settled.0)?);
        assert!(duplicate.completion_fingerprint.is_some());
        fixture.coordinator.shutdown().await?;
        // This owner stopped accepting new mutations; durable retry is checked through a fresh owner.
        let replay = ControlCoordinator::new(
            auth.repository().control_operations(),
            ControlSettings::default(),
            auth.original_runtime.clone(),
        )?;
        let recovery_receiving = Shared::try_new(&replay.original, || {
            DataLease::from(ByteLease::new(replay.original.clone()))
        })?;
        replay
            .recover(recovery.as_ref(), &recovery_receiving)
            .await?;
        let retried = replay
            .request_cancellation_fixture(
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
        auth.close_database().await?;
    }
    Ok(())
}

impl ControlCoordinator {
    /// Bind the durable retry fixture to the same original-domain cancellation task.
    pub(crate) async fn request_cancellation_fixture(
        self: &Arc<Self>,
        id: OperationId,
        request: CancelControlRequest,
        principal: AuthenticatedPrincipal,
        revision: i64,
    ) -> NGResult<ControlOperation> {
        let input = request_input_fixture::input(&self.original, || request)
            .map_err(|_| NGError::ServiceUnavailable)?;
        let prior = self
            .cancellation_requested(id, principal.user_id, input.storage_credit())
            .await?;
        self.request_cancellation(prior, input, principal, revision)
            .await
            .into_parts()
            .value
    }
}

/// Physical data backing checks its original receipt before native cleanup destroys it.
struct RetainedControlPayload {
    /// Actual payload storage is retired before observer handles.
    bytes: Vec<u8>,
    /// The exact original process counter is observed at retirement.
    original: ByteBudget,
    /// Native retirement is independent of registration acknowledgement or HTTP waiters.
    drops: Arc<AtomicUsize>,
}
impl Drop for RetainedControlPayload {
    fn drop(&mut self) {
        assert!(self.original.used_bytes() >= self.bytes.capacity());
        self.drops.fetch_add(1, Ordering::AcqRel);
    }
}

#[tokio::test]
async fn unpolled_control_invocation_retires_captured_payload_before_transferred_credit(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let original = fixture.coordinator.original.clone();
    let baseline = original.used_bytes();
    let input = request_input_fixture::input(&original, || ())?;
    input.reserve(32 * 1024)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(32 * 1024)?;
    assert_eq!(bytes.capacity(), 32 * 1024);
    bytes.resize(32 * 1024, 5);
    let drops = Arc::new(AtomicUsize::new(0));
    let input = input.map(|()| RetainedControlPayload {
        bytes,
        original: original.clone(),
        drops: Arc::clone(&drops),
    });
    let mut launch = fixture.launch("unpolled-storage", false, Duration::from_secs(1));
    launch.input_credit = input.storage_credit().clone();
    let parts = input.into_parts();
    let payload = parts.value;
    drop(parts.retention);
    let future = fixture.coordinator.launch(launch, move |_| async move {
        drop(payload);
        Ok(ControlOutcome::ServiceAccepted { response: None })
    });
    drop(future);
    assert_eq!(drops.load(Ordering::Acquire), 1);
    assert!(original.used_bytes() <= baseline);
    let status_receiving = DataLease::from(ByteLease::new(fixture.coordinator.original.clone()));
    assert_eq!(
        fixture
            .coordinator
            .status(&status_receiving)?
            .active_operations,
        0
    );
    fixture.coordinator.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn transferred_http_storage_survives_ack_deadline_and_cancelled_shutdown_until_real_control_retires(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let original = fixture.coordinator.original.clone();
    let baseline = original.used_bytes();
    let input = request_input_fixture::input(&original, || ())?;
    input.reserve(32 * 1024)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(32 * 1024)?;
    assert_eq!(bytes.capacity(), 32 * 1024);
    bytes.resize(32 * 1024, 7);
    let drops = Arc::new(AtomicUsize::new(0));
    let payload = RetainedControlPayload {
        bytes,
        original: original.clone(),
        drops: Arc::clone(&drops),
    };
    let input = input.map(|()| payload);
    let mut launch = fixture.launch("typed-storage", false, Duration::from_millis(200));
    launch.input_credit = input.storage_credit().clone();
    let parts = input.into_parts();
    let payload = parts.value;
    drop(parts.retention);
    let (entered, waiting) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let operation = fixture
        .coordinator
        .launch(launch, move |context| async move {
            context
                .before_send(ControlSendPhase::ParameterWrite)
                .await?;
            assert_eq!(payload.bytes.len(), 32 * 1024);
            let _ = entered.send(());
            gate.await
                .map_err(|_| DriverError::ExecutionError("native control gate lost".into()))?;
            drop(payload);
            Ok(ControlOutcome::ServiceAccepted { response: None })
        })
        .await?;
    time::timeout(Duration::from_secs(2), waiting).await??;
    time::sleep(Duration::from_millis(250)).await;
    let status_receiving = DataLease::from(ByteLease::new(fixture.coordinator.original.clone()));
    assert_eq!(
        fixture
            .coordinator
            .status(&status_receiving)?
            .active_operations,
        1
    );
    assert_eq!(drops.load(Ordering::Acquire), 0);
    assert!(original.used_bytes() >= baseline + 32 * 1024);
    let closing = Arc::clone(&fixture.coordinator);
    let stop = tokio::spawn(async move { closing.shutdown().await });
    task::yield_now().await;
    assert!(!stop.is_finished());
    stop.abort();
    assert!(stop.await.is_err());
    assert_eq!(drops.load(Ordering::Acquire), 0);
    release
        .send(())
        .map_err(|_| "real invocation ended before release")?;
    time::timeout(Duration::from_secs(3), fixture.coordinator.shutdown()).await??;
    assert_eq!(drops.load(Ordering::Acquire), 1);
    assert_eq!(
        fixture
            .coordinator
            .status(&status_receiving)?
            .active_operations,
        0
    );
    assert!(original.used_bytes() <= baseline);
    let read_receiving = Shared::try_new(&fixture.coordinator.original, || {
        DataLease::from(ByteLease::new(fixture.coordinator.original.clone()))
    })?;
    assert!(fixture
        .coordinator
        .get(operation.operation_id, &read_receiving)
        .await?
        .is_some());
    Ok(())
}

#[tokio::test]
async fn operator_repair_stays_available_with_sends_fenced_and_queued_mutation_rechecks_session(
) -> Result<(), Box<dyn Error>> {
    let auth = TestsFixture::new().await?;
    let principal = auth.ready().await?;
    let original = auth.original_runtime.clone();
    let repository = auth.repository();
    let coordinator = ControlCoordinator::new(
        repository.control_operations(),
        ControlSettings::default(),
        original.clone(),
    )?;
    let recovery_receiving = Shared::try_new(&coordinator.original, || {
        DataLease::from(ByteLease::new(coordinator.original.clone()))
    })?;
    coordinator
        .recover(repository.control_recovery().as_ref(), &recovery_receiving)
        .await?;
    let metrics = Arc::new(NGMetricsHub::new()?);
    let southward = Arc::new(NGSouthwardManager::new(
        Default::default(),
        Arc::clone(&metrics),
        Arc::new(Southward::default()),
        Arc::new(revocation::Unavailable),
        Arc::new(engineering::Unavailable),
        original.clone().into(),
        Handle::current(),
    )?);
    let northward = NGNorthwardManager::new(
        Default::default(),
        metrics,
        Arc::clone(&southward),
        repository.app_extensions(),
        Handle::current(),
        Default::default(),
    )?;
    let runtime = ControlRuntime::new(
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        Arc::clone(&coordinator),
        ControlPersistence {
            authorities: repository.control_authority(),
            driver_artifacts: repository.driver_artifacts(),
            actions: repository.control_actions(),
            activation: repository.channel_activation(),
        },
        southward,
        northward,
    );
    coordinator.ready.store(false, Ordering::Release);
    let repair_id = PhysicalAuthorityId::try_from(Uuid::new_v4())?;
    let repair = request_input_fixture::input(&original, || CreateControlAuthority {
        authority_id: repair_id,
        label: "operator repair with physical sends fenced".into(),
    })?;
    let repaired = runtime
        .create_authority(repair, principal.clone())
        .await
        .into_parts()
        .value?;
    assert_eq!(repaired.authority_id, repair_id);
    assert!(!coordinator.status(&recovery_receiving)?.available);
    let id = PhysicalAuthorityId::try_from(Uuid::new_v4())?;
    let input = request_input_fixture::input(&original, || CreateControlAuthority {
        authority_id: id,
        label: "must not commit after logout".into(),
    })?;
    let registry = coordinator.tasks.lock().await;
    let caller = principal.clone();
    let request = tokio::spawn(async move { runtime.create_authority(input, caller).await });
    time::timeout(Duration::from_secs(2), async {
        while coordinator.quota_snapshot().preflight.used.0 == 0 {
            task::yield_now().await;
        }
    })
    .await?;
    auth.service.logout(&principal).await?;
    drop(registry);
    let result = time::timeout(Duration::from_secs(2), request).await??;
    assert!(result.into_parts().value.is_err());
    let observation = request_input_fixture::input(&original, || ())?
        .into_parts()
        .retention;
    assert!(auth
        .repository()
        .control_binding_reader()
        .read_authority(id, &observation)
        .await?
        .is_none());
    coordinator.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

/// Native facts can outlive the calling invocation without restoring its sending authority.
#[tokio::test]
async fn late_selection_facts_keep_unknown_and_definite_rejection_closes_only_original_selection(
) -> Result<(), Box<dyn Error>> {
    for accepted in [true, false] {
        let fixture = Fixture::new().await?;
        let (retained, original) = oneshot::channel();
        let operation = fixture
            .coordinator
            .launch(
                fixture.launch("late-selection-fact", true, Duration::from_secs(3)),
                move |context| async move {
                    context.before_send(ControlSendPhase::Select).await?;
                    let _ = retained.send(context.clone());
                    Ok(ControlOutcome::Indeterminate {
                        reason: "native selection wait ended without application confirmation"
                            .into(),
                        evidence: None,
                    })
                },
            )
            .await?;
        let context = original.await?;
        assert_eq!(
            fixture.finished(operation.operation_id).await?.state,
            ControlOperationState::Indeterminate
        );
        time::timeout(Duration::from_secs(2), async {
            while fixture.coordinator.has_live_owner(operation.operation_id) {
                time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await?;
        let before = fixture
            .history
            .read_snapshot(operation.operation_id, context.receiving())
            .await?
            .ok_or("missing original operation")?;
        assert!(before.0.completion_fingerprint.is_some());
        if accepted {
            context.selected(json!({"service":"SelectAccepted","association":42,"operationId":operation.operation_id})).await?;
        } else {
            context.terminated(ProtocolCompletion::Rejected,
                json!({"service":"SelectRejected","association":42,"operationId":operation.operation_id})).await?;
        }
        let after = fixture
            .history
            .read_snapshot(operation.operation_id, context.receiving())
            .await?
            .ok_or("missing original selection")?;
        assert_eq!(
            after.0.state,
            if accepted {
                ControlOperationState::Indeterminate
            } else {
                ControlOperationState::ProtocolRejected
            }
        );
        if accepted {
            assert!(context
                .selected(json!({"duplicatePositiveSelection":true}))
                .await
                .is_err());
            let duplicate = fixture
                .history
                .read_snapshot(operation.operation_id, context.receiving())
                .await?
                .ok_or("original selection missing after duplicate")?;
            assert_eq!(duplicate.0.event_count, after.0.event_count);
            assert_eq!(duplicate.0.state, ControlOperationState::Indeterminate);
        }
        assert_eq!(after.0.deadline, before.0.deadline);
        assert_eq!(after.0.fingerprint, before.0.fingerprint);
        assert_eq!(
            after.0.completion_fingerprint,
            before.0.completion_fingerprint
        );
        assert_eq!(after.0.event_count, before.0.event_count + 1);
        assert!(after
            .1
            .iter()
            .any(|event| event.state == ControlOperationState::Indeterminate));
        assert_eq!(fixture.channel_occupied(1).await?, accepted);
        assert!(context
            .before_send(ControlSendPhase::Operate)
            .await
            .is_err());
        assert!(context.before_send(ControlSendPhase::Cancel).await.is_err());
        fixture.coordinator.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_busy_retries_the_completion_without_rebuilding_or_resending(
) -> Result<(), Box<dyn Error>> {
    let directory = TempDir::new()?;
    let settings = Sqlite {
        timeout: 500,
        ..InstalledSqlite::config(&directory.path().join("control.db"))?
    };
    let budget = ByteBudget::try_new(64 * 1024 * 1024)?;
    let (repo, pools) = InstalledSqlite::observe_fresh_pools(&settings, budget.clone()).await?;
    let db = InstalledSqlite::fixture_connection(&settings).await?;
    let fixture = Fixture::with_database(
        ControlSettings {
            persistence_max_attempts: 2,
            ..ControlSettings::default()
        },
        directory,
        Arc::new(repo),
        db.clone(),
        budget,
    )
    .await?;
    let owner = &fixture.coordinator;
    let sends = Arc::new(AtomicUsize::new(0));
    let armed = Arc::clone(&sends);
    let (transition, inserted) = oneshot::channel();
    let (next, queued) = blocking::sync_channel(1);
    let (retired, rolled_back) = oneshot::channel();
    let pool = pools.writer.get_sqlite_connection_pool();
    {
        let mut writer = pool.acquire().await?;
        let mut handle = writer.lock_handle().await?;
        let mut sender = Some(transition);
        // Queue a borrower of the sole writer behind the service transition,
        // before the coordinator can submit its separate completion.
        handle.set_update_hook(move |event| {
            if event.table == "control_operation_event"
                && event.operation == SqliteOperation::Insert
                && armed.load(Ordering::Acquire) > 0
            {
                if let Some(sender) = sender.take() {
                    if sender.send(()).is_ok() {
                        let _ = queued.recv_timeout(Duration::from_secs(10));
                    }
                }
            }
        });
    }
    let counted = Arc::clone(&sends);
    let operation = owner
        .launch(
            fixture.launch("completion-locked", false, Duration::from_secs(30)),
            move |context| async move {
                context
                    .before_send(ControlSendPhase::ParameterWrite)
                    .await?;
                counted.fetch_add(1, Ordering::SeqCst);
                Ok(ControlOutcome::ServiceAccepted {
                    response: Some(json!({"quote":"line\n\"reply\""})),
                })
            },
        )
        .await?;
    time::timeout(Duration::from_secs(10), inserted).await??;
    let mut claim = pin!(pool.acquire());
    assert!(futures::poll!(&mut claim).is_pending());
    next.send(())?;
    let mut writer = time::timeout(Duration::from_secs(10), claim).await??;
    let accepted = fixture.finished(operation.operation_id).await?;
    assert_eq!(accepted.state, ControlOperationState::ServiceAccepted);
    assert!(accepted.completion_fingerprint.is_none());
    db.execute_unprepared("BEGIN IMMEDIATE").await?;
    {
        let mut handle = writer.lock_handle().await?;
        handle.remove_update_hook();
        let mut sender = Some(retired);
        handle.set_rollback_hook(move || {
            if let Some(sender) = sender.take() {
                let _ = sender.send(());
            }
        });
    }
    drop(writer);
    let retry = time::timeout(Duration::from_secs(12), rolled_back).await;
    db.execute_unprepared("ROLLBACK").await?;
    retry??;
    pool.acquire()
        .await?
        .lock_handle()
        .await?
        .remove_rollback_hook();
    time::timeout(Duration::from_secs(10),async {
        loop {
            let row = db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                "SELECT 1 AS done FROM control_operation WHERE operation_id=? AND completion_fingerprint IS NOT NULL", [operation.operation_id.to_string().into()])).await?;
            if row.is_some() {return Ok::<_,Box<dyn Error>>(());}
            time::sleep(Duration::from_millis(10)).await;
        }
    }).await??;
    owner.shutdown().await?;
    assert_eq!(sends.load(Ordering::SeqCst), 1);
    let read = fixture.receiving()?;
    let (record, events) = fixture
        .repository()
        .control_history()
        .read_snapshot(operation.operation_id, &read)
        .await?
        .ok_or("missing operation")?;
    assert_eq!(record.state, ControlOperationState::ServiceAccepted);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.completion_fingerprint.is_some())
            .count(),
        1
    );
    let complete = events
        .iter()
        .find(|event| event.completion_fingerprint.is_some())
        .ok_or("missing completion")?;
    let actual=db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "SELECT encoded_bytes FROM control_operation_event WHERE operation_id=? AND completion_fingerprint IS NOT NULL",
        [operation.operation_id.to_string().into()])).await?.ok_or("missing accounting")?;
    assert_eq!(
        actual.try_get::<i64>("", "encoded_bytes")?,
        i64::try_from(serde_json::to_vec(complete)?.len())?
    );
    // Replaying the original report through the same persistence state
    // machine must keep its prepared backing across a real busy result.
    let mut delivery = CompletionWrite::default();
    let mut encodes = 0;
    let mut prepare = || {
        encodes += 1;
        let evidence = complete
            .evidence
            .as_ref()
            .ok_or(ControlError::AuditReservationExhausted)?;
        owner.store.prepare_completion(
            operation.operation_id,
            json_copy::copy_value(&read, evidence)?,
            &read,
        )
    };
    db.execute_unprepared("BEGIN IMMEDIATE").await?;
    let busy = delivery.persist(&mut prepare).await;
    db.execute_unprepared("ROLLBACK").await?;
    assert!(matches!(busy, Err(error) if error.is_write_retryable()));
    assert!(delivery.persist(&mut prepare).await?);
    assert!(!delivery.persist(&mut prepare).await?);
    assert_eq!(encodes, 1);
    let after = fixture
        .coordinator
        .get(operation.operation_id, &read)
        .await?
        .ok_or("lost report")?;
    assert_eq!(after.event_count, record.event_count);
    assert_eq!(after.completion_fingerprint, record.completion_fingerprint);
    Ok(())
}

#[tokio::test]
async fn mismatched_registration_cannot_reach_a_driver_or_occupy_a_target(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let sends = Arc::new(AtomicUsize::new(0));
    for mismatch in 0..6 {
        let mut launch = fixture.launch("wrong-control-owner", false, Duration::from_secs(5));
        let id = launch.registration.operation_id;
        let target = &mut launch.target;
        match mismatch {
            0 => target.channel_id = 2.try_into()?,
            1 => target.device_id = 8.try_into()?,
            2 => {
                target.configuration_revision = target
                    .configuration_revision
                    .checked_next()
                    .ok_or("configuration")?
            }
            3 => {
                target.authority_binding_revision = target
                    .authority_binding_revision
                    .checked_next()
                    .ok_or("binding")?
            }
            4 => {
                target.generation.session_epoch = target
                    .generation
                    .session_epoch
                    .checked_next()
                    .ok_or("session")?
            }
            _ => {
                target.generation.config_epoch = target
                    .generation
                    .config_epoch
                    .checked_next()
                    .ok_or("configuration epoch")?
            }
        }
        let count = Arc::clone(&sends);
        let result = fixture
            .coordinator
            .launch(launch, move |_| async move {
                count.fetch_add(1, Ordering::SeqCst);
                Err(DriverError::ServiceUnavailable)
            })
            .await;
        assert!(matches!(result, Err(NGError::ConfigurationError(_))));
        assert!(fixture
            .coordinator
            .get(id, &fixture.receiving()?)
            .await?
            .is_none());
    }
    assert_eq!(sends.load(Ordering::SeqCst), 0);
    assert!(!fixture.channel_occupied(1).await?);
    fixture.coordinator.shutdown().await?;
    Ok(())
}
