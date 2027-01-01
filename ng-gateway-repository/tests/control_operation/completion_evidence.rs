use super::*;
use ng_gateway_domain::{
    domain::control::feedback::{Baseline, Dispatch, Verdict},
    json_copy,
};
use ng_gateway_models::identity::OperationId;
use ng_gateway_test_support::sqlite;
use serde_json::{value::to_raw_value, Value};

async fn unknown(
    store: &SqliteControlOperations,
    key: &str,
    receiving: &Shared<DataLease>,
) -> Result<OperationId, Box<dyn Error>> {
    let id = operation(
        store
            .register(
                sqlite::control_registration(&request(key, key), receiving)?,
                &limits(),
                receiving,
            )
            .await?,
    )
    .operation_id;
    store
        .record_dispatch(
            id,
            State::Registered,
            None,
            Phase::Operate,
            Dispatch::default(),
            receiving,
        )
        .await?;
    store
        .record_transition(
            id,
            State::Dispatching,
            Some(Phase::Operate),
            evidence(State::Indeterminate),
            receiving,
        )
        .await?;
    Ok(id)
}

async fn operator_resolve(
    store: &SqliteControlOperations,
    id: OperationId,
    receiving: &Shared<DataLease>,
) -> Result<ControlOperation, ControlError> {
    store
        .reconcile_unresolved(
            id,
            ControlReconciliation::Operator {
                principal: "engineer:verified".into(),
                reason: "Independent field verification completed".into(),
                evidence: json!({"inspectedOutput":false}),
            },
            receiving,
        )
        .await
}

#[tokio::test]
async fn abandoned_preparation_cannot_be_overtaken_by_a_late_grant() -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let store = fixture.installed.control_operations();
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let input = request("feedback-race", "feedback-bound");
    let id = operation(
        store
            .register(
                sqlite::control_registration(&input, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    )
    .operation_id;
    db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "INSERT INTO operation_feedback(operation_id,point_id,condition,verdict) VALUES(?,9,'{}','waiting')",
        [id.to_string().into()])).await?;
    let baseline = Baseline {
        point_id: 9.try_into()?,
        original: to_raw_value(&json!({"activation":"1","point_key":9}))?,
        deadline_ms: Utc::now().timestamp_millis() + 60_000,
    };
    let mut cancelled = store.reserve_feedback(id, &baseline)?;
    cancelled.persist().await?;
    cancelled.persist().await?;
    for baselines in [vec![baseline], Vec::new()] {
        let result = store
            .record_dispatch(
                id,
                State::Registered,
                None,
                Phase::Action,
                Dispatch {
                    authorization: None,
                    baselines,
                },
                &receiving,
            )
            .await;
        assert!(matches!(result, Err(ControlError::InvalidInput(_))));
    }
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT verdict,baseline FROM operation_feedback WHERE operation_id=? AND point_id=9",
            [id.to_string().into()],
        ))
        .await?
        .ok_or("feedback row absent")?;
    assert_eq!(row.try_get::<String>("", "verdict")?, "not_sent");
    assert!(row.try_get::<Option<String>>("", "baseline")?.is_none());
    assert!(channel_occupied(&db, 1).await?);
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn feedback_claim_survives_a_refused_result_and_only_its_original_baseline_can_finish(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let store = fixture.installed.control_operations();
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let input = request("feedback-transfer", "feedback-bound");
    let id = operation(
        store
            .register(
                sqlite::control_registration(&input, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    )
    .operation_id;
    db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "INSERT INTO operation_feedback(operation_id,point_id,condition,verdict) VALUES(?,9,'{}','waiting')",
        [id.to_string().into()])).await?;
    let until = Utc::now().timestamp_millis() + 60_000;
    let baseline = |activation: &str| -> Result<Baseline, Box<dyn Error>> {
        Ok(Baseline {
            point_id: 9.try_into()?,
            original: to_raw_value(&json!({"activation":activation,"point_key":9}))?,
            deadline_ms: until,
        })
    };
    let mut stale = store.reserve_feedback(id, &baseline("3")?)?;
    let mut completion = store.reserve_feedback(id, &baseline("4")?)?;
    store
        .record_dispatch(
            id,
            State::Registered,
            None,
            Phase::Action,
            Dispatch {
                authorization: None,
                baselines: vec![baseline("4")?],
            },
            &receiving,
        )
        .await?;
    assert!(matches!(
        stale.persist().await,
        Err(ControlError::InvalidInput(_))
    ));
    completion.record(
        Verdict::Satisfied,
        to_raw_value(&json!({"observation":"42"}))?,
    )?;
    assert!(completion
        .record(Verdict::Expired, to_raw_value(&"conflict")?)
        .is_err());
    execute(&fixture.writer_for_faults, "PRAGMA query_only=ON").await?;
    let rejected = completion.persist().await;
    execute(&fixture.writer_for_faults, "PRAGMA query_only=OFF").await?;
    assert!(rejected.is_err());
    completion.persist().await?;
    completion.persist().await?;
    let row = db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "SELECT verdict,observation FROM operation_feedback WHERE operation_id=? AND point_id=9",
        [id.to_string().into()])).await?.ok_or("feedback row absent")?;
    assert_eq!(row.try_get::<String>("", "verdict")?, "satisfied");
    assert_eq!(
        row.try_get::<String>("", "observation")?,
        r#"{"observation":"42"}"#
    );
    assert!(channel_occupied(&db, 1).await?);
    fixture.close().await?;
    Ok(())
}

#[tokio::test]
async fn late_completion_does_not_resolve_unknown_and_canonical_replay_is_idempotent(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let id = unknown(&store, "late-completion", &receiving).await?;
    let report =
        json!({"acceptedRequests":1,"notAttemptedRequests":2,"outcome":"partialServiceAcceptance"});
    let completed = store
        .prepare_completion(id, json_copy::copy_value(&receiving, &report)?, &receiving)?
        .persist()
        .await?;
    assert_eq!(completed.state, State::Indeterminate);
    assert_eq!(completed.phase, Some(Phase::Operate));
    assert_eq!(completed.event_count, 4);
    assert!(completed.completion_fingerprint.is_some());
    assert!(channel_occupied(&db, 1).await?);
    let replay=store.prepare_completion(id,json_copy::copy_value(&receiving, &(serde_json::from_str(r#"{"outcome":"partialServiceAcceptance","notAttemptedRequests":2,"acceptedRequests":1}"#)?))?, &receiving)?.persist().await?;
    assert_eq!(replay.event_count, 4);
    assert_eq!(replay.updated_at, completed.updated_at);
    assert!(
        matches!(store.prepare_completion(id,json_copy::copy_value(&receiving, &(json!({"acceptedRequests":2})))?, &receiving)?.persist().await,Err(ControlError::CompletionEvidenceConflict(value)) if value==id)
    );
    let events = observed_events(&db, id).await?;
    assert_eq!(events[2].state, State::Indeterminate);
    assert!(events[2].completion_fingerprint.is_none());
    assert_eq!(events[3].previous_state, Some(State::Indeterminate));
    assert_eq!(events[3].evidence, Some(report));
    assert!(events[3].actor.is_none());
    operator_resolve(&store, id, &receiving).await?;
    assert!(!channel_occupied(&db, 1).await?);
    Ok(())
}

#[tokio::test]
async fn manual_resolution_before_late_completion_retains_history_and_reserved_capacity(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let id = unknown(&store, "operator-first", &receiving).await?;
    let resolved = operator_resolve(&store, id, &receiving).await?;
    let reserve_sql =
        format!("SELECT remaining_bytes AS n FROM control_operation WHERE operation_id='{id}'");
    assert_eq!(
        number(&db, &reserve_sql, "n").await?,
        limits().max_event_bytes as i64
    );
    let before = number(
        &db,
        "SELECT used_bytes AS n FROM control_operation_capacity",
        "n",
    )
    .await?;
    let completed = store
        .prepare_completion(
            id,
            json_copy::copy_value(&receiving, &(json!({"outcome":"serviceAccepted"})))?,
            &receiving,
        )?
        .persist()
        .await?;
    assert_eq!(completed.state, State::ResolvedByOperator);
    assert_eq!(completed.phase_mask, resolved.phase_mask);
    assert!(!channel_occupied(&db, 1).await?);
    assert_eq!(number(&db, &reserve_sql, "n").await?, 0);
    let bytes=number(&db,&format!("SELECT encoded_bytes AS n FROM control_operation_event WHERE operation_id='{id}' AND completion_fingerprint IS NOT NULL"),"n").await?;
    assert_eq!(
        number(
            &db,
            "SELECT used_bytes AS n FROM control_operation_capacity",
            "n"
        )
        .await?,
        before - limits().max_event_bytes as i64 + bytes
    );
    let events = observed_events(&db, id).await?;
    assert_eq!(events[2].state, State::Indeterminate);
    assert_eq!(events[3].actor.as_deref(), Some("engineer:verified"));
    assert_eq!(events[4].state, State::ResolvedByOperator);
    assert!(events[4].actor.is_none());
    Ok(())
}

#[tokio::test]
async fn completion_uses_pre_reserved_bytes_when_new_admission_is_full_and_readonly_fails_closed(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let id = unknown(&store, "reserved-completion", &receiving).await?;
    let bytes = number(
        &db,
        "SELECT used_bytes AS n FROM control_operation_capacity",
        "n",
    )
    .await?;
    let mut full = limits();
    full.max_bytes = bytes as u64;
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(
                    &request("no-room", "independent-target"),
                    &receiving
                )?,
                &full,
                &receiving
            )
            .await,
        Err(ControlError::CapacityExhausted)
    ));
    let report = store.prepare_completion(
        id,
        json_copy::copy_value(&receiving, &json!({"done":true}))?,
        &receiving,
    )?;
    execute(&fixture.writer_for_faults, "PRAGMA query_only=ON").await?;
    assert!(matches!(
        report.persist().await,
        Err(ControlError::Database(_))
    ));
    let unchanged = observed_operation(&db, id).await?.ok_or("operation")?;
    assert_eq!(unchanged.event_count, 3);
    assert!(unchanged.completion_fingerprint.is_none());
    execute(&fixture.writer_for_faults, "PRAGMA query_only=OFF").await?;
    report.persist().await?;
    let event_bytes=number(&db,&format!("SELECT encoded_bytes AS n FROM control_operation_event WHERE operation_id='{id}' AND completion_fingerprint IS NOT NULL"),"n").await?;
    assert_eq!(
        number(
            &db,
            "SELECT used_bytes AS n FROM control_operation_capacity",
            "n"
        )
        .await?,
        bytes - limits().max_event_bytes as i64 + event_bytes
    );
    assert!(channel_occupied(&db, 1).await?);
    Ok(())
}

#[tokio::test]
async fn completion_cannot_change_state_or_be_forged_by_a_general_transition(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let id = unknown(&store, "strict-completion", &receiving).await?;
    assert!(store
        .record_transition(
            id,
            State::Indeterminate,
            Some(Phase::Operate),
            evidence(State::Indeterminate),
            &receiving
        )
        .await
        .is_err());
    assert!(store
        .prepare_completion(
            id,
            json_copy::copy_value(&receiving, &(Value::Null))?,
            &receiving
        )?
        .persist()
        .await
        .is_err());
    let digest = "a".repeat(64);
    assert!(execute(&db,&format!("INSERT INTO control_operation_event(operation_id,sequence,completion_fingerprint,previous_state,state,phase,phase_mask,reason,evidence,recorded_at,encoded_bytes) VALUES('{id}',4,'{digest}','indeterminate','protocolSucceeded','operate',16,'forged completion','{{\"complete\":true}}',CURRENT_TIMESTAMP,256)")).await.is_err());
    assert!(execute(&db,&format!("UPDATE control_operation SET completion_fingerprint='{digest}' WHERE operation_id='{id}'")).await.is_err());
    store
        .prepare_completion(
            id,
            json_copy::copy_value(&receiving, &(json!({"real":"report"})))?,
            &receiving,
        )?
        .persist()
        .await?;
    assert!(execute(&db,&format!("INSERT INTO control_operation_event(operation_id,sequence,completion_fingerprint,previous_state,state,phase,phase_mask,reason,evidence,recorded_at,encoded_bytes) VALUES('{id}',5,'{digest}','indeterminate','indeterminate','operate',16,'duplicate completion','{{\"complete\":true}}',CURRENT_TIMESTAMP,256)")).await.is_err());
    assert!(channel_occupied(&db, 1).await?);
    Ok(())
}

#[tokio::test]
async fn restart_keeps_one_finite_completion_reservation_without_manufacturing_evidence(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let id = operation(
        store
            .register(
                sqlite::control_registration(&request("never-completed", "idle"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    )
    .operation_id;
    fixture.installed.close().await?;
    let installed =
        InstalledSqlite::open_at(&fixture.directory().path().join("control.db")).await?;
    let recovery = installed.control_recovery();
    recovery
        .recover_after_restart(Utc::now(), &receiving)
        .await?;
    let operation = observed_operation(&db, id).await?.ok_or("operation")?;
    assert_eq!(operation.state, State::Cancelled);
    assert!(operation.completion_fingerprint.is_none());
    let reserve =
        format!("SELECT remaining_bytes AS n FROM control_operation WHERE operation_id='{id}'");
    assert_eq!(
        number(&db, &reserve, "n").await?,
        limits().max_event_bytes as i64
    );
    let before = number(
        &db,
        "SELECT used_bytes AS n FROM control_operation_capacity",
        "n",
    )
    .await?;
    recovery
        .recover_after_restart(Utc::now(), &receiving)
        .await?;
    assert_eq!(
        number(
            &db,
            "SELECT used_bytes AS n FROM control_operation_capacity",
            "n"
        )
        .await?,
        before
    );
    assert_eq!(observed_events(&db, id).await?.len(), 2);
    installed.close().await?;
    Ok(())
}

#[tokio::test]
async fn concurrent_different_completions_have_one_owner_and_preserve_unknown(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let other = &fixture.installed;
    let other_store = other.control_operations();
    let id = unknown(&store, "concurrent-completion", &receiving).await?;
    let first_report = store.prepare_completion(
        id,
        json_copy::copy_value(&receiving, &json!({"owner":"first"}))?,
        &receiving,
    )?;
    let second_report = other_store.prepare_completion(
        id,
        json_copy::copy_value(&receiving, &json!({"owner":"second"}))?,
        &receiving,
    )?;
    let (first, second) = tokio::join!(first_report.persist(), second_report.persist());
    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    let rejected = if first.is_err() { first } else { second };
    assert!(
        matches!(rejected, Err(ControlError::CompletionEvidenceConflict(value)) if value == id)
    );
    let current = observed_operation(&db, id).await?.ok_or("operation")?;
    assert_eq!(current.state, State::Indeterminate);
    assert_eq!(current.event_count, 4);
    assert!(channel_occupied(&db, 1).await?);
    Ok(())
}
