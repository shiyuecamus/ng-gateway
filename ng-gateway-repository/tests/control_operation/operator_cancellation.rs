//! Real writer serialization and immutable cancellation intent; no network is simulated here.
use super::*;
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, ControlRegistrationSession, DispatchAuthorization},
    domain::{auth::Claims, control::feedback::Dispatch, control_request::CancelControlRequest},
};
use ng_gateway_test_support::sqlite;

async fn operator(
    db: &DatabaseConnection,
) -> Result<(AuthenticatedPrincipal, DispatchAuthorization), Box<dyn Error>> {
    execute(db,"INSERT INTO user(id,username,password,nickname,status) VALUES(42,'cancel-operator','unused','Operator',0)").await?;
    execute(
        db,
        "UPDATE auth_user_state SET bootstrap_required=0 WHERE user_id=42",
    )
    .await?;
    let now = Utc::now().timestamp();
    let expires = now + 3600;
    let session = Uuid::new_v4();
    db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,"INSERT INTO auth_session(session_id,request_id,user_id,credential_generation,created_at,expires_at) VALUES(?,?,42,1,?,?)",[session.to_string().into(),Uuid::new_v4().to_string().into(),now.into(),expires.into()])).await?;
    let principal = AuthenticatedPrincipal {
        user_id: 42,
        credential_generation: 1,
        bootstrap_required: false,
        claims: Claims {
            jti: session.to_string(),
            sub: "42".into(),
            iss: "fixture".into(),
            aud: None,
            exp: expires,
            nbf: now,
            iat: now,
            user_id: "42".into(),
            username: "cancel-operator".into(),
            access_token_expire: expires,
        },
    };
    Ok((
        principal,
        DispatchAuthorization {
            user_id: 42,
            credential_generation: 1,
            policy_revision: observed_policy_revision(db).await?,
        },
    ))
}
fn human_request(
    principal: &AuthenticatedPrincipal,
    key: &str,
) -> Result<ControlRegistration, Box<dyn Error>> {
    let mut registration = request(key, key);
    registration.principal = "user:42".into();
    registration.scope = "control".into();
    registration.session = Some(ControlRegistrationSession::try_from(principal)?);
    registration.binding.footprints = vec![ControlFootprint::Object {
        space: "iec61850.mms.control".into(),
        key: key.into(),
    }];
    registration.binding.requires_termination = false;
    Ok(registration)
}
fn cancellation(operation: &ControlOperation, key: &str) -> CancelControlRequest {
    CancelControlRequest {
        idempotency_key: key.into(),
        expected_fingerprint: operation.fingerprint.clone(),
        reason: "Operator stopped this reviewed control before Operate".into(),
    }
}

#[tokio::test]
async fn queued_cancellation_is_immutable_idempotent_and_prevents_every_send(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let (principal, witness) = operator(&db).await?;
    let original = operation(
        store
            .register(
                sqlite::control_registration(&human_request(&principal, "queued")?, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let request = cancellation(&original, "cancel-queued");
    let cancelled = store
        .request_cancellation(
            original.operation_id,
            &request,
            &principal,
            witness.policy_revision,
            &receiving,
        )
        .await?;
    assert_eq!(cancelled.state, State::Cancelled);
    assert_eq!(cancelled.phase_mask, 0);
    let intent = cancelled
        .cancellation
        .as_ref()
        .ok_or("cancel request missing")?;
    assert_eq!(intent.principal, "user:42");
    assert_eq!(
        store
            .request_cancellation(
                original.operation_id,
                &request,
                &principal,
                witness.policy_revision,
                &receiving
            )
            .await?
            .event_count,
        cancelled.event_count
    );
    let events = observed_events(&db, original.operation_id).await?;
    assert_eq!(
        events
            .iter()
            .filter(|event| event.cancellation.is_some())
            .count(),
        1
    );
    assert_eq!(
        events.last().ok_or("missing event")?.actor.as_deref(),
        Some("user:42")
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
    assert!(store
        .record_dispatch(
            original.operation_id,
            State::Cancelled,
            None,
            Phase::Operate,
            Dispatch {
                authorization: Some(witness),
                baselines: Vec::new()
            },
            &receiving
        )
        .await
        .is_err());
    let mut changed = request.clone();
    changed.reason = "different reason".into();
    assert!(matches!(
        store
            .request_cancellation(
                original.operation_id,
                &changed,
                &principal,
                witness.policy_revision,
                &receiving
            )
            .await,
        Err(ControlError::IdempotencyConflict)
    ));
    assert!(
        execute(&db, "UPDATE control_operation SET cancellation_json=NULL")
            .await
            .is_err()
    );
    let other = operation(
        store
            .register(
                sqlite::control_registration(
                    &human_request(&principal, "another-target")?,
                    &receiving,
                )?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let other_cancel = cancellation(&other, "cancel-queued");
    assert!(matches!(
        store
            .request_cancellation(
                other.operation_id,
                &other_cancel,
                &principal,
                witness.policy_revision,
                &receiving
            )
            .await,
        Err(ControlError::IdempotencyConflict)
    ));
    Ok(())
}

#[tokio::test]
async fn selected_cancellation_retains_occupancy_until_correlated_cancel_response(
) -> Result<(), Box<dyn Error>> {
    for select in [Phase::Select, Phase::SelectWithValue] {
        let fixture = database().await?;
        let receiving = fixture.receiving.clone();
        let db = fixture.connection();
        let store = fixture.installed.control_operations();
        let (principal, witness) = operator(&db).await?;
        let original = operation(
            store
                .register(
                    sqlite::control_registration(
                        &human_request(&principal, "selected")?,
                        &receiving,
                    )?,
                    &limits(),
                    &receiving,
                )
                .await?,
        );
        store
            .record_dispatch(
                original.operation_id,
                State::Registered,
                None,
                select,
                Dispatch {
                    authorization: Some(witness),
                    baselines: Vec::new(),
                },
                &receiving,
            )
            .await?;
        let requested = store
            .request_cancellation(
                original.operation_id,
                &cancellation(&original, "cancel-selected"),
                &principal,
                witness.policy_revision,
                &receiving,
            )
            .await?;
        assert_eq!(requested.state, State::Dispatching);
        assert_eq!(requested.phase, Some(select));
        store
            .record_transition(
                original.operation_id,
                State::Dispatching,
                Some(select),
                ControlTransition {
                    state: State::Selected,
                    reason: "correlated selection".into(),
                    evidence: Some(json!({"selection":true})),
                },
                &receiving,
            )
            .await?;
        assert!(matches!(
            store
                .record_dispatch(
                    original.operation_id,
                    State::Selected,
                    Some(select),
                    Phase::Operate,
                    Dispatch {
                        authorization: Some(witness),
                        baselines: Vec::new()
                    },
                    &receiving
                )
                .await,
            Err(ControlError::CancellationUnavailable(_))
        ));
        assert_eq!(
            number(
                &db,
                "SELECT COUNT(*) AS n FROM control_operation_occupancy",
                "n"
            )
            .await?,
            1
        );
        store
            .record_dispatch(
                original.operation_id,
                State::Selected,
                Some(select),
                Phase::Cancel,
                Dispatch {
                    authorization: Some(witness),
                    baselines: Vec::new(),
                },
                &receiving,
            )
            .await?;
        assert_eq!(
            number(
                &db,
                "SELECT COUNT(*) AS n FROM control_operation_occupancy",
                "n"
            )
            .await?,
            1
        );
        let confirmed = store
            .record_transition(
                original.operation_id,
                State::Dispatching,
                Some(Phase::Cancel),
                ControlTransition {
                    state: State::Cancelled,
                    reason: "correlated cancel".into(),
                    evidence: Some(json!({"service":"CancelAccepted"})),
                },
                &receiving,
            )
            .await?;
        assert!(confirmed.cancellation.is_some());
        assert_eq!(confirmed.phase_mask & Phase::Operate.bit(), 0);
        assert_eq!(
            number(
                &db,
                "SELECT COUNT(*) AS n FROM control_operation_occupancy",
                "n"
            )
            .await?,
            0
        );
    }
    Ok(())
}

#[tokio::test]
async fn writer_race_between_cancel_and_operate_never_authorizes_both() -> Result<(), Box<dyn Error>>
{
    for iteration in 0..8 {
        let fixture = database().await?;
        let receiving = fixture.receiving.clone();
        let db = fixture.connection();
        let store = fixture.installed.control_operations();
        let other = &fixture.installed;
        let other_store = other.control_operations();
        let (principal, witness) = operator(&db).await?;
        let original = operation(
            store
                .register(
                    sqlite::control_registration(&human_request(&principal, "race")?, &receiving)?,
                    &limits(),
                    &receiving,
                )
                .await?,
        );
        store
            .record_dispatch(
                original.operation_id,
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
        store
            .record_transition(
                original.operation_id,
                State::Dispatching,
                Some(Phase::Select),
                ControlTransition {
                    state: State::Selected,
                    reason: "correlated selection".into(),
                    evidence: Some(json!({"selection":true})),
                },
                &receiving,
            )
            .await?;
        let cancel = cancellation(&original, "race-cancel");
        let (request, operate) = tokio::join!(
            store.request_cancellation(
                original.operation_id,
                &cancel,
                &principal,
                witness.policy_revision,
                &receiving
            ),
            other_store.record_dispatch(
                original.operation_id,
                State::Selected,
                Some(Phase::Select),
                Phase::Operate,
                Dispatch {
                    authorization: Some(witness),
                    baselines: Vec::new()
                },
                &receiving
            )
        );
        assert_ne!(
            request.is_ok(),
            operate.is_ok(),
            "iteration {iteration}: request={request:?}, operate={operate:?}"
        );
        let current = observed_operation(&db, original.operation_id)
            .await?
            .ok_or("current missing")?;
        assert_ne!(
            current.cancellation.is_some(),
            current.phase_mask & Phase::Operate.bit() != 0
        );
    }
    Ok(())
}

#[tokio::test]
async fn revoked_session_stale_policy_and_late_request_append_no_cancel_intent(
) -> Result<(), Box<dyn Error>> {
    for reason in ["logout", "policy", "late"] {
        let fixture = database().await?;
        let receiving = fixture.receiving.clone();
        let db = fixture.connection();
        let store = fixture.installed.control_operations();
        let (principal, witness) = operator(&db).await?;
        let original = operation(
            store
                .register(
                    sqlite::control_registration(
                        &human_request(&principal, "reject")?,
                        &receiving,
                    )?,
                    &limits(),
                    &receiving,
                )
                .await?,
        );
        match reason {
            "logout" => execute(&db, "UPDATE auth_session SET revoked_at=unixepoch()").await?,
            "policy" => {
                execute(
                    &db,
                    "UPDATE auth_policy_state SET revision=revision+1 WHERE id=1",
                )
                .await?
            }
            _ => {
                store
                    .record_dispatch(
                        original.operation_id,
                        State::Registered,
                        None,
                        Phase::Operate,
                        Dispatch {
                            authorization: Some(witness),
                            baselines: Vec::new(),
                        },
                        &receiving,
                    )
                    .await?;
            }
        }
        let result = store
            .request_cancellation(
                original.operation_id,
                &cancellation(&original, "reject-cancel"),
                &principal,
                witness.policy_revision,
                &receiving,
            )
            .await;
        assert!(result.is_err(), "{reason}");
        let current = observed_operation(&db, original.operation_id)
            .await?
            .ok_or("current missing")?;
        assert!(current.cancellation.is_none());
    }
    Ok(())
}
