//! Control authority, original route fences, and topology removal in the installed SQLite store.

use crate::{
    control_authority::ControlAuthorityRepository as Authorities,
    control_operation::{ControlError, RegistrationOutcome},
    registration_database::{
        authority_id, channel_occupied, database, evidence, execute, limits, number, operation,
        request, verification,
    },
};
use chrono::{Duration, Utc};
use ng_gateway_domain::{
    domain::control::{feedback::Dispatch, ControlRouteProposal},
    error::NGError,
};
use ng_gateway_models::{
    control::{
        binding::PhysicalAuthorityId, phase::ControlSendPhase as Phase,
        state::ControlOperationState as State,
    },
    identity::{ChannelId, ConfigurationRevision},
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use ng_gateway_test_support::sqlite::{control_registration, resolution};
use sea_orm::{DatabaseConnection, TransactionTrait};
use serde_json::{json, Value};
use std::error::Error;
use uuid::Uuid;

async fn remove_channel_one(
    db: &DatabaseConnection,
    receiving: &Shared<DataLease>,
) -> Result<(), Box<dyn Error>> {
    let transaction = db.begin().await?;
    Authorities::remove_routes(
        &transaction,
        &[7.try_into()?],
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

#[tokio::test]
async fn object_occupancy_blocks_competing_requests_and_channel_deletion(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let first = operation(
        store
            .register(
                control_registration(&request("one", "object:7"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    assert!(
        matches!(store.register(control_registration(&request("two","object:7"), &receiving)?,&limits(), &receiving).await,Err(ControlError::TargetBusy{operation_id,..}) if operation_id==first.operation_id)
    );
    let separate = operation(
        store
            .register(
                control_registration(&request("three", "object:8"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    assert!(channel_occupied(&db, 1).await?);
    assert!(execute(&db, "DELETE FROM channel WHERE id=1")
        .await
        .is_err());
    assert!(execute(&db, "DELETE FROM control_operation_occupancy")
        .await
        .is_err());
    for value in [first, separate] {
        store
            .record_transition(
                value.operation_id,
                State::Registered,
                None,
                evidence(State::Cancelled),
                &receiving,
            )
            .await?;
    }
    assert!(!channel_occupied(&db, 1).await?);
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
async fn idempotent_result_survives_deleted_target_and_expired_server_resolution(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let original = request("deleted-target", "object:7");
    let registered = operation(
        store
            .register(
                control_registration(&original, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    store
        .record_transition(
            registered.operation_id,
            State::Registered,
            None,
            evidence(State::Cancelled),
            &receiving,
        )
        .await?;
    remove_channel_one(&db, &receiving).await?;
    let found = store
        .get_by_idempotency(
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
    assert!(store
        .get_by_idempotency(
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
    retry.operation_id = Uuid::new_v4().try_into()?;
    retry.deadline = Utc::now() - Duration::days(1);
    assert!(ChannelId::try_from(-1).is_err());
    assert!(ConfigurationRevision::try_from(0_u64).is_err());
    // Replay still precedes resolution: even a well-formed but unrelated live
    // channel and revision cannot supersede the already stored original.
    retry.channel_id = 999.try_into()?;
    retry.configuration_revision = 999_u64.try_into()?;
    retry.target_snapshot = resolution(999, 999, "unrelated runtime");
    assert!(
        matches!(store.register(control_registration(&retry, &receiving)?, &limits(), &receiving).await?, RegistrationOutcome::Existing(operation)
        if operation.operation_id == registered.operation_id)
    );
    Ok(())
}

#[tokio::test]
async fn unknown_on_one_route_freezes_engineering_changes_through_every_alias(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let authorities = fixture.installed.control_authority();
    let operation = operation(
        store
            .register(
                control_registration(&request("unknown", "object"), &receiving)?,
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
    store
        .record_transition(
            operation.operation_id,
            State::Dispatching,
            Some(Phase::Operate),
            evidence(State::Indeterminate),
            &receiving,
        )
        .await?;
    assert!(Authorities::has_unresolved(&db, authority_id(), &fixture.receiving).await?);
    let frozen = format!(
        "physical authority {} is frozen by unresolved operation {}",
        authority_id(),
        operation.operation_id
    );
    assert!(matches!(
        authorities.invalidate(authority_id(),
            2_i64.try_into()?,
            verification(),
            &limits(),
            &receiving
        )
        .await,
        Err(NGError::ConfigurationConflict(message)) if message == frozen
    ));
    assert!(matches!(
        authorities.verify_route(8.try_into()?, 2_i64.try_into()?, verification(), &limits(), &receiving).await,
        Err(NGError::ConfigurationConflict(message)) if message == frozen
    ));
    assert!(matches!(
        authorities.propose_route(ControlRouteProposal {
                authority_id: authority_id(),
                channel_id: 2.try_into()?,
                device_id: 8.try_into()?,
                expected_revision: Some(2_i64.try_into()?),
                route_snapshot: json!({"newAlias":"other-name"})
            },
            "engineer:1",
            "Change alias",
            &limits(),
            &receiving
        )
        .await,
        Err(NGError::ConfigurationConflict(message)) if message == frozen
    ));
    let other = PhysicalAuthorityId::try_from(Uuid::new_v4())?;
    authorities
        .create(
            other,
            "other authority".into(),
            "engineer:1",
            &limits(),
            &receiving,
        )
        .await?;
    assert!(matches!(
        authorities.propose_route(ControlRouteProposal {
                authority_id: other,
                channel_id: 2.try_into()?,
                device_id: 8.try_into()?,
                expected_revision: Some(2_i64.try_into()?),
                route_snapshot: json!({"newAuthority":true})
            },
            "engineer:1",
            "Reassign alias",
            &limits(),
            &receiving
        )
        .await,
        Err(NGError::ConfigurationConflict(message)) if message == frozen
    ));
    let transaction = db.begin().await?;
    assert!(matches!(
        Authorities::remove_routes(
            &transaction,
            &[8.try_into()?],
            "engineer:1",
            "Remove alias",
            &limits(),
            &receiving
        )
        .await,
        Err(ControlError::AuthorityFrozen { .. })
    ));
    transaction.rollback().await?;
    assert!(execute(
        &db,
        "DELETE FROM control_authority_route_binding WHERE device_id=8"
    )
    .await
    .is_err());
    assert!(execute(
        &db,
        "UPDATE control_authority SET revision=revision+1,state='unverified'"
    )
    .await
    .is_err());
    Ok(())
}

#[tokio::test]
async fn verification_and_footprint_history_are_immutable_and_capacity_is_not_free(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let authorities = fixture.installed.control_authority();
    let history = Authorities::read_events(&db, authority_id(), &fixture.receiving).await?;
    assert_eq!(history.len(), 6);
    assert!(history
        .iter()
        .any(|event| event.kind == "routeVerified" && event.evidence.is_some()));
    assert!(
        number(
            &db,
            "SELECT used_bytes AS n FROM control_operation_capacity",
            "n"
        )
        .await?
            > 0
    );
    for sql in [
        "UPDATE control_authority_event SET reason='erase'",
        "DELETE FROM control_authority_event",
        "DELETE FROM control_authority",
        "UPDATE control_authority_route_binding SET verified_by=NULL",
    ] {
        assert!(execute(&db, sql).await.is_err());
    }
    let mut invalid_verification = verification();
    invalid_verification.evidence = Value::Null;
    assert!(matches!(
        authorities.verify_route(7.try_into()?, 2_i64.try_into()?, invalid_verification, &limits(), &receiving).await,
        Err(NGError::ConfigurationError(message))
            if message == "invalid control input: engineering verification evidence is required"
    ));
    assert!(matches!(
        authorities.verify_route(7.try_into()?, 1_i64.try_into()?, verification(), &limits(), &receiving).await,
        Err(NGError::ConfigurationConflict(message))
            if message == "engineering control revision changed: expected 1, actual 2"
    ));
    let transaction = db.begin().await?;
    Authorities::remove_routes(
        &transaction,
        &[7.try_into()?],
        "engineer:1",
        "Retire route after all controls finished",
        &limits(),
        &receiving,
    )
    .await?;
    transaction.commit().await?;
    assert!(authorities
        .retained_route(7.try_into()?, &fixture.receiving)
        .await?
        .is_none());
    assert_eq!(
        Authorities::read_events(&db, authority_id(), &fixture.receiving)
            .await?
            .last()
            .ok_or("missing unbinding event")?
            .kind,
        "routeRemoved"
    );
    assert!(
        Authorities::read_authority(&db, authority_id(), &fixture.receiving)
            .await?
            .is_some()
    );
    Ok(())
}

#[tokio::test]
async fn removing_and_recreating_a_route_never_reuses_its_old_verification_revision(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let authorities = fixture.installed.control_authority();
    let transaction = db.begin().await?;
    Authorities::remove_routes(
        &transaction,
        &[7.try_into()?],
        "engineer:1",
        "Detach the old route",
        &limits(),
        &receiving,
    )
    .await?;
    transaction.commit().await?;
    let proposed = authorities
        .propose_route(
            ControlRouteProposal {
                authority_id: authority_id(),
                channel_id: 1.try_into()?,
                device_id: 7.try_into()?,
                expected_revision: None,
                route_snapshot: json!({"newRouteProof":true}),
            },
            "engineer:1",
            "Recreate a route after explicit engineering change",
            &limits(),
            &receiving,
        )
        .await?;
    assert_eq!(u64::from(proposed.revision), 3);
    let verified = authorities
        .verify_route(
            7.try_into()?,
            3_i64.try_into()?,
            verification(),
            &limits(),
            &receiving,
        )
        .await?;
    assert_eq!(u64::from(verified.revision), 4);
    assert!(matches!(
        store
            .register(
                control_registration(&request("stale-route-grant", "object"), &receiving)?,
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::EngineeringConflict {
            expected: 2,
            actual: 4
        })
    ));
    let mut current = request("current-route-grant", "object");
    current.authority_binding_revision = 4_u64.try_into()?;
    store
        .register(
            control_registration(&current, &receiving)?,
            &limits(),
            &receiving,
        )
        .await?;
    Ok(())
}
