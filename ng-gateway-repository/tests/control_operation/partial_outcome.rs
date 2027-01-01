use super::*;
use ng_gateway_domain::domain::control::{feedback::Dispatch, OperationStage};
use ng_gateway_test_support::sqlite;
use serde_json::Value;

/// Definite mixed protocol completions release claims both before and after timeout.
#[tokio::test]
async fn protocol_partial_completion_and_late_native_zero_send_are_durable(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    for late in [false, true] {
        let mut input = request(&format!("protocol-partial-{late}"), "ignored");
        input.binding.requires_termination = true;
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
                Phase::Action,
                Dispatch::default(),
                &receiving,
            )
            .await?;
        let evidence = json!({"commands":[{"result":"protocolSucceeded","actCon":7,"actTerm":10},{"result":"protocolRejected","actCon":71},{"result":"notSent"}]});
        let stage = if late {
            store
                .record_transition(
                    operation.operation_id,
                    State::Dispatching,
                    Some(Phase::Action),
                    ControlTransition {
                        state: State::Indeterminate,
                        reason: "caller deadline".into(),
                        evidence: None,
                    },
                    &receiving,
                )
                .await?;
            OperationStage::from(
                &store
                    .reconcile_unresolved(
                        operation.operation_id,
                        ControlReconciliation::VerifiedCompletion {
                            state: State::PartialProtocolCompleted,
                            reason: "late original association evidence".into(),
                            evidence,
                        },
                        &receiving,
                    )
                    .await?,
            )
        } else {
            store
                .record_transition(
                    operation.operation_id,
                    State::Dispatching,
                    Some(Phase::Action),
                    ControlTransition {
                        state: State::PartialProtocolCompleted,
                        reason: "all effects known".into(),
                        evidence: Some(evidence),
                    },
                    &receiving,
                )
                .await?
        };
        let result = store
            .read_operation(operation.operation_id, &receiving)
            .await?
            .ok_or("missing committed outcome")?;
        assert_eq!(stage, OperationStage::from(&*result));
        assert_eq!(result.state, State::PartialProtocolCompleted);
        assert!(result.state.is_terminal());
        assert!(!channel_occupied(&db, 1).await?);
        assert_eq!(
            serde_json::to_value(&*result)?["state"],
            "partialProtocolCompleted"
        );
    }
    let mut input = request("late-native-zero-send", "ignored");
    input.binding.requires_termination = true;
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
            Phase::ParameterWrite,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    store
        .record_transition(
            operation.operation_id,
            State::Dispatching,
            Some(Phase::ParameterWrite),
            ControlTransition {
                state: State::Indeterminate,
                reason: "deadline raced native dequeue".into(),
                evidence: None,
            },
            &receiving,
        )
        .await?;
    let result = store
        .reconcile_unresolved(
            operation.operation_id,
            ControlReconciliation::VerifiedCompletion {
                state: State::FailedBeforeDispatch,
                reason: "native writer never claimed any item".into(),
                evidence: json!({"sent":0,"commands":["notSent"]}),
            },
            &receiving,
        )
        .await?;
    assert_eq!(result.state, State::FailedBeforeDispatch);
    assert!(!channel_occupied(&db, 1).await?);
    Ok(())
}

/// Partial termination evidence is never admissible for a service-only or single-item phase.
#[tokio::test]
async fn protocol_partial_completion_is_denied_by_domain_and_sql_without_its_batch_contract(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    for (index, termination, phase, evidence) in [
        (0, false, Phase::Action, Some(json!({"mixed":true}))),
        (1, true, Phase::ParameterWrite, Some(json!({"mixed":true}))),
        (2, true, Phase::Action, None),
    ] {
        let mut input = request(&format!("illegal-protocol-partial-{index}"), "ignored");
        input.binding.requires_termination = termination;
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
                phase,
                Dispatch::default(),
                &receiving,
            )
            .await?;
        assert!(store
            .record_transition(
                operation.operation_id,
                State::Dispatching,
                Some(phase),
                ControlTransition {
                    state: State::PartialProtocolCompleted,
                    reason: "invalid proof".into(),
                    evidence
                },
                &receiving
            )
            .await
            .is_err());
        let encoded = if index == 2 {
            "NULL"
        } else {
            "'{\"mixed\":true}'"
        };
        assert!(execute(&db,&format!("INSERT INTO control_operation_event(operation_id,sequence,previous_state,state,phase,phase_mask,reason,evidence,recorded_at,encoded_bytes) SELECT operation_id,event_count+1,state,'partialProtocolCompleted',phase,phase_mask,'invalid proof',{encoded},CURRENT_TIMESTAMP,128 FROM control_operation WHERE operation_id='{}'",operation.operation_id)).await.is_err());
        assert_eq!(
            observed_operation(&db, operation.operation_id)
                .await?
                .ok_or("missing operation")?
                .state,
            State::Dispatching
        );
        store
            .record_transition(
                operation.operation_id,
                State::Dispatching,
                Some(phase),
                ControlTransition {
                    state: State::ProtocolRejected,
                    reason: "fixture cleanup".into(),
                    evidence: Some(json!({"rejected":true})),
                },
                &receiving,
            )
            .await?;
    }
    Ok(())
}

fn definite_partial() -> ControlTransition {
    ControlTransition {
        state: State::PartialServiceAccepted,
        reason: "All item responses are correlated; one service accepted and one rejected".into(),
        evidence: Some(json!({"expectedItems":2,"results":[
            {"item":0,"status":"Good"},{"item":1,"status":"BadNotWritable"}
        ]})),
    }
}

#[tokio::test]
async fn normal_action_and_parameter_write_partial_results_release_all_definite_claims(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    for phase in [Phase::Action, Phase::ParameterWrite] {
        let mut input = request(&format!("partial-{phase:?}"), "ignored");
        input.binding.requires_termination = false;
        input.binding.footprints = vec![
            ControlFootprint::Object {
                space: "test-objects".into(),
                key: "accepted-item".into(),
            },
            ControlFootprint::Object {
                space: "test-objects".into(),
                key: "rejected-item".into(),
            },
        ];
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
                phase,
                Dispatch::default(),
                &receiving,
            )
            .await?;
        let finished = store
            .record_transition(
                operation.operation_id,
                State::Dispatching,
                Some(phase),
                definite_partial(),
                &receiving,
            )
            .await?;
        assert_eq!(finished.state, State::PartialServiceAccepted);
        assert!(finished.state.is_terminal());
        assert_eq!(
            serde_json::to_value(
                &*store
                    .read_operation(finished.operation_id, &receiving)
                    .await?
                    .ok_or("missing committed partial service response")?
            )?["state"],
            "partialServiceAccepted"
        );
        assert!(!channel_occupied(&db, 1).await?);
        let events = observed_events(&db, operation.operation_id).await?;
        assert_eq!(events.len(), 3);
        assert_eq!(events[2].state, State::PartialServiceAccepted);
        assert_eq!(
            events[2]
                .evidence
                .as_ref()
                .ok_or("missing per-item evidence")?["results"][1]["status"],
            "BadNotWritable"
        );
        assert!(store
            .record_dispatch(
                operation.operation_id,
                State::PartialServiceAccepted,
                Some(phase),
                phase,
                Dispatch::default(),
                &receiving
            )
            .await
            .is_err());
    }
    assert_eq!(
        number(
            &db,
            "SELECT COUNT(*) AS n FROM control_operation_claim",
            "n"
        )
        .await?,
        4
    );
    assert_eq!(
        number(
            &db,
            "SELECT COUNT(*) AS n FROM control_operation_occupancy",
            "n"
        )
        .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn enhanced_or_wrong_phase_partial_results_cannot_release_occupancy(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    for (index, requires_termination, phase) in [
        (0, true, Phase::Action),
        (1, true, Phase::ParameterWrite),
        (2, false, Phase::Operate),
        (3, false, Phase::Select),
    ] {
        let mut input = request(
            &format!("invalid-partial-{index}"),
            &format!("target-{index}"),
        );
        input.binding.requires_termination = requires_termination;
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
                phase,
                Dispatch::default(),
                &receiving,
            )
            .await?;
        assert!(matches!(
            store
                .record_transition(
                    operation.operation_id,
                    State::Dispatching,
                    Some(phase),
                    definite_partial(),
                    &receiving
                )
                .await,
            Err(ControlError::InvalidTransition { .. })
        ));
        assert_eq!(
            observed_operation(&db, operation.operation_id)
                .await?
                .ok_or("missing unresolved operation")?
                .state,
            State::Dispatching
        );
        assert!(execute(&db, &format!("INSERT INTO control_operation_event(operation_id,sequence,previous_state,state,phase,phase_mask,reason,evidence,recorded_at,encoded_bytes) SELECT operation_id,event_count+1,state,'partialServiceAccepted',phase,phase_mask,'mixed definitive results','{{\"results\":[\"Good\",\"BadNotWritable\"]}}',CURRENT_TIMESTAMP,128 FROM control_operation WHERE operation_id='{}'", operation.operation_id)).await.is_err());
    }
    assert_eq!(
        number(
            &db,
            "SELECT COUNT(*) AS n FROM control_operation_occupancy",
            "n"
        )
        .await?,
        4
    );
    Ok(())
}

#[tokio::test]
async fn missing_partial_evidence_is_rejected_and_uncertain_evidence_stays_unknown(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let mut input = request("uncertain-batch", "object");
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
            Phase::Action,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    for missing in [None, Some(Value::Null)] {
        let mut invalid = definite_partial();
        invalid.evidence = missing;
        assert!(matches!(
            store
                .record_transition(
                    operation.operation_id,
                    State::Dispatching,
                    Some(Phase::Action),
                    invalid,
                    &receiving
                )
                .await,
            Err(ControlError::InvalidInput(_))
        ));
    }
    assert!(execute(&db, &format!("INSERT INTO control_operation_event(operation_id,sequence,previous_state,state,phase,phase_mask,reason,recorded_at,encoded_bytes) SELECT operation_id,event_count+1,state,'partialServiceAccepted',phase,phase_mask,'missing evidence',CURRENT_TIMESTAMP,128 FROM control_operation WHERE operation_id='{}'", operation.operation_id)).await.is_err());
    store
        .record_transition(
            operation.operation_id,
            State::Dispatching,
            Some(Phase::Action),
            ControlTransition {
                state: State::Indeterminate,
                reason: "At least one result is missing or uncertain".into(),
                evidence: Some(
                    json!({"expectedItems":3,"results":["Good","Uncertain"],"missingResults":1}),
                ),
            },
            &receiving,
        )
        .await?;
    assert!(channel_occupied(&db, 1).await?);
    assert_eq!(
        observed_operation(&db, operation.operation_id)
            .await?
            .ok_or("missing uncertain operation")?
            .state,
        State::Indeterminate
    );
    Ok(())
}
