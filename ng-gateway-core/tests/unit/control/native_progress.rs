//! The C progress table applies grants and evidence to the original SQLite control owner.

use super::{
    ControlOperationState, ControlOutcome, ControlProgress, ControlSendPhase, DriverError,
    DriverResult, Fixture, HostControlContext, ProtocolCompletion,
};
use chrono::{DateTime, Utc};
use ng_gateway_domain::{domain::control::ControlOperationEvent, settings::ControlSettings};
use ng_gateway_native::{budget::HostBudgetProvider, control_progress::ControlProgressProvider};
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::ffi::control_progress::NativeControlProgress;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use serde_json::json;
use std::{
    error::Error,
    num::NonZeroU64,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::oneshot,
    time::{sleep, sleep_until, timeout},
};
use uuid::Uuid;

fn install(
    context: HostControlContext,
    max_evidence_bytes: NonZeroU64,
) -> DriverResult<(ControlProgressProvider, NativeControlProgress)> {
    let budget = context.receiving().budget().clone();
    let generation = NonZeroU64::new(context.target().generation.session_epoch.get())
        .ok_or(DriverError::DataAdmission)?;
    let context = Shared::try_new(&budget, || context).map_err(|_| DriverError::DataAdmission)?;
    let provider =
        ControlProgressProvider::new(Handle::current(), context, generation, max_evidence_bytes)
            .map_err(|_| DriverError::DataAdmission)?;
    // SAFETY: The exact installed provider remains alive while its borrowed table is retained.
    let sdk = HostBudgetProvider::retained_sdk(&budget).map_err(|_| DriverError::DataAdmission)?;
    // SAFETY: The test keeps the control provider alive until the native progress adapter has retained it.
    let native = unsafe { NativeControlProgress::from_abi(provider.callbacks(), &sdk) }
        .map_err(|_| DriverError::DataAdmission)?;
    Ok((provider, native))
}

#[tokio::test]
async fn native_matrix_completion_checks_the_full_event_before_dispatch(
) -> Result<(), Box<dyn Error>> {
    let outcome = ControlOutcome::ProtocolSucceeded {
        evidence: json!({"service":"Call","requestHandle":u32::MAX,"statusCode":0,
            "objectId":"i=1","methodId":"i=3","inputResults":[]}),
        response: Some(json!({"outputs":[{"name":"reading","type_id":"i=6",
            "value":{"dimensions":[20,20],"values":vec![0;400]}}]})),
    };
    let report = json!({"driverCompletion": outcome});
    // A full event, including the longest deployed state and phase names.
    // The matrix has 400 leaf nodes and 20 metadata and container values.
    let reserved = serde_json::to_vec(&ControlOperationEvent {
        operation_id: Uuid::from_u128(42).try_into()?,
        sequence: u64::MAX,
        completion_fingerprint: Some([0x12; 32].into()),
        cancellation: None,
        previous_state: Some(ControlOperationState::PartialProtocolCompleted),
        state: ControlOperationState::PartialProtocolCompleted,
        phase: Some(ControlSendPhase::SelectWithValue),
        actor: None,
        reason: ControlOperationEvent::COMPLETION_REASON.into(),
        evidence: Some(report.clone()),
        recorded_at: DateTime::<Utc>::MAX_UTC,
    })?
    .len() as u64;
    for (bytes, nodes, depth, granted) in [
        (reserved - 1, 420, 8, false),
        (reserved, 419, 8, false),
        (reserved, 420, 7, false),
        (reserved, 420, 8, true),
        (reserved + 1, 421, 9, true),
    ] {
        let fixture = Fixture::with_settings(ControlSettings {
            max_event_bytes: bytes,
            max_json_nodes: nodes,
            max_json_depth: depth,
            ..ControlSettings::default()
        })
        .await?;
        let maximum = NonZeroU64::new(bytes).ok_or("empty fixture capacity")?;
        let declared = report.clone();
        let result = outcome.clone();
        let (sent, observed) = oneshot::channel();
        let operation = fixture
            .coordinator
            .launch(
                fixture.launch("matrix-bound", false, Duration::from_secs(5)),
                move |context| async move {
                    let (provider, native) = install(context, maximum)?;
                    let admitted = native.validate_completion_evidence(declared).await;
                    let _ = sent.send(match &admitted {
                        Ok(()) => Some(true),
                        Err(DriverError::DataAdmission) => Some(false),
                        _ => None,
                    });
                    admitted?;
                    native.record_dispatch(ControlSendPhase::Action).await?;
                    provider.close();
                    Ok(result)
                },
            )
            .await?;
        assert_eq!(
            observed.await?,
            Some(granted),
            "{bytes} B, {nodes} nodes, depth {depth}"
        );
        let id = operation.operation_id;
        let finished = fixture.finished(id).await?;
        assert_eq!(finished.phase, granted.then_some(ControlSendPhase::Action));
        assert_eq!(
            finished.state,
            if granted {
                ControlOperationState::ProtocolSucceeded
            } else {
                ControlOperationState::FailedBeforeDispatch
            }
        );
        fixture.coordinator.shutdown().await?;
        let (_, events) = fixture
            .repository()
            .control_history()
            .read_snapshot(id, &fixture.receiving()?)
            .await?
            .ok_or("missing operation history")?;
        let mut completions = events.iter().filter(|e| e.completion_fingerprint.is_some());
        let completion = completions.next().ok_or("missing completion")?;
        assert!(completions.next().is_none());
        if granted {
            assert_eq!(completion.evidence.as_ref(), Some(&report));
        } else {
            assert!(events.iter().all(|event| event.phase.is_none()));
        }
        let row = fixture.database().query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT encoded_bytes FROM control_operation_event WHERE operation_id=? AND completion_fingerprint IS NOT NULL",
            [id.to_string().into()],
        )).await?.ok_or("missing completion bytes")?;
        let persisted = u64::try_from(row.try_get::<i64>("", "encoded_bytes")?)?;
        assert_eq!(persisted, serde_json::to_vec(completion)?.len() as u64);
        assert!(persisted <= bytes);
        assert_eq!(fixture.coordinator.quota_snapshot().pending.used.0, 0);
    }
    Ok(())
}

#[tokio::test]
async fn native_control_grant_is_committed_and_revocation_refuses_dispatch(
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let maximum = NonZeroU64::new(fixture.coordinator.capacity().max_event_bytes)
        .ok_or("invalid original evidence amount")?;
    let coordinator = Arc::clone(&fixture.coordinator);
    let read = fixture.receiving()?;
    let original = fixture.launch("c-control-grant", false, Duration::from_secs(5));
    let first_id = original.registration.operation_id;
    let observed =
        fixture
            .coordinator
            .launch(original, move |context| async move {
                let (provider, native) = install(context, maximum)?;
                native.validate_completion_evidence(json!({
            "driverCompletion": {"kind": "serviceAccepted", "response": {"fixture": true}}
        })).await?;
                native
                    .record_dispatch(ControlSendPhase::ParameterWrite)
                    .await?;
                let actual = coordinator
                    .get(first_id, &read)
                    .await
                    .map_err(|error| DriverError::ExecutionError(error.to_string()))?
                    .ok_or(DriverError::ServiceUnavailable)?;
                assert_eq!(actual.state, ControlOperationState::Dispatching);
                assert_eq!(actual.phase, Some(ControlSendPhase::ParameterWrite));
                assert!(native
                    .record_dispatch(ControlSendPhase::ParameterWrite)
                    .await
                    .is_err());
                provider.close();
                Ok(ControlOutcome::ServiceAccepted {
                    response: Some(json!({"scope":"sqlite-fixture"})),
                })
            })
            .await?;
    let actual = fixture.finished(observed.operation_id).await?;
    assert_eq!(actual.state, ControlOperationState::ServiceAccepted);
    let read = fixture.receiving()?;
    let (_, events) = fixture
        .history
        .read_snapshot(observed.operation_id, &read)
        .await?
        .ok_or("missing committed native grant history")?;
    assert_eq!(
        events
            .iter()
            .filter(|event| {
                event.previous_state == Some(ControlOperationState::Registered)
                    && event.state == ControlOperationState::Dispatching
                    && event.phase == Some(ControlSendPhase::ParameterWrite)
            })
            .count(),
        1
    );

    let mut launch = fixture.launch("c-control-revoked", false, Duration::from_secs(5));
    let revoked = Arc::new(AtomicBool::new(false));
    let authority = Arc::clone(&revoked);
    launch.check_authority = Arc::new(move || {
        if authority.load(Ordering::Acquire) {
            return Err(DriverError::ControlAuthorityRevoked);
        }
        Ok(())
    });
    let refused = fixture
        .coordinator
        .launch(launch, move |context| async move {
            let (provider, native) = install(context, maximum)?;
            revoked.store(true, Ordering::Release);
            let error = native.record_dispatch(ControlSendPhase::Action).await;
            assert!(matches!(&error, Err(DriverError::ControlAuthorityRevoked)));
            provider.close();
            error?;
            Ok(ControlOutcome::ServiceAccepted { response: None })
        })
        .await?;
    let actual = fixture.finished(refused.operation_id).await?;
    assert_eq!(actual.state, ControlOperationState::FailedBeforeDispatch);
    assert!(actual.phase.is_none());
    fixture.coordinator.shutdown().await?;
    println!("OBSERVED_NATIVE_CONTROL_GRANT\t{}\t{}\tdurable-before-receipt\tduplicate-refused\trevoked-before-dispatch", first_id, refused.operation_id);
    Ok(())
}

#[tokio::test]
async fn native_late_termination_is_durable_after_the_waiter_retires() -> Result<(), Box<dyn Error>>
{
    let fixture = Fixture::new().await?;
    let maximum = NonZeroU64::new(fixture.coordinator.capacity().max_event_bytes)
        .ok_or("invalid original evidence amount")?;
    let (ready, receiver) = oneshot::channel();
    let observed = fixture
        .coordinator
        .launch(
            fixture.launch("c-control-late-termination", true, Duration::from_secs(2)),
            move |context| async move {
                let deadline = context.deadline();
                let (provider, native) = install(context, maximum)?;
                native.record_dispatch(ControlSendPhase::Action).await?;
                ready
                    .send((provider, native, deadline))
                    .map_err(|_| DriverError::ServiceUnavailable)?;
                Ok(ControlOutcome::Indeterminate {
                    reason: "fixture waits for protocol reconciliation".into(),
                    evidence: None,
                })
            },
        )
        .await?;
    let (provider, native, deadline) = receiver.await?;
    let id = observed.operation_id;
    assert_eq!(
        fixture.finished(id).await?.state,
        ControlOperationState::Indeterminate
    );
    sleep_until(deadline.into()).await;
    assert!(Instant::now() >= deadline);
    assert!(native
        .record_dispatch(ControlSendPhase::Operate)
        .await
        .is_err());
    let mut late = Box::pin(native.record_termination(
        ProtocolCompletion::Partial,
        json!({"commands":[{"result":"protocolSucceeded","actCon":7,"actTerm":10},{"result":"notSent"}]}),
    ));
    assert!(futures::poll!(late.as_mut()).is_pending());
    drop(late);
    provider.close();
    drop(native);
    drop(provider);
    let read = fixture.receiving()?;
    timeout(Duration::from_secs(4), async {
        loop {
            let state = fixture
                .coordinator
                .get(id, &read)
                .await?
                .ok_or("operation disappeared during reconciliation")?;
            if state.state == ControlOperationState::PartialProtocolCompleted {
                return Ok::<_, Box<dyn Error>>(());
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert!(!fixture.channel_occupied(1).await?);
    let read = fixture.receiving()?;
    let (_, events) = fixture
        .history
        .read_snapshot(id, &read)
        .await?
        .ok_or("missing durable native termination history")?;
    assert_eq!(
        events.last().map(|event| event.state),
        Some(ControlOperationState::PartialProtocolCompleted)
    );
    fixture.coordinator.shutdown().await?;
    println!("OBSERVED_NATIVE_CONTROL_LATE_TERMINATION\t{id}\texpired-new-grant-refused\twaiter-retired\tlate-partial-reconciled");
    Ok(())
}
