//! Exercise the writer's private artifact rows through actual SQLite transactions.

use crate::{
    control_operation::ControlError,
    driver::{DriverMutationError, DriverRepository},
    persistence::driver::{ActiveModel, Entity},
    registration_database::{
        authority_id, database, execute, limits, operation, request, verification,
    },
};
use ng_gateway_domain::{
    domain::control::{
        feedback::Dispatch, ControlRouteProposal, ControlTransition, ControlVerificationState,
    },
    error::NGError,
};
use ng_gateway_models::control::{
    binding::ControlFootprint, phase::ControlSendPhase as Phase,
    state::ControlOperationState as State,
};
use ng_gateway_test_support::sqlite::control_registration;
use sea_orm::{EntityTrait, Set, TransactionTrait};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::error::Error;

fn changed_artifact(id: i32) -> ActiveModel {
    ActiveModel {
        id: Set(id),
        checksum: Set(hex::encode(Sha256::digest(b"replacement-driver-image"))),
        version: Set("2.0.0".into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn driver_artifact_update_invalidates_all_route_proofs_in_the_same_transaction(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let authorities = fixture.installed.control_authority();
    let before = authorities
        .retained_route(7.try_into()?, &fixture.receiving)
        .await?
        .ok_or("route")?;
    let transaction = db.begin().await?;
    DriverRepository::update(changed_artifact(1), &transaction, &limits(), &receiving).await?;
    transaction.commit().await?;
    for device_id in [7, 8] {
        let route = authorities
            .retained_route(device_id.try_into()?, &fixture.receiving)
            .await?
            .ok_or("route")?;
        assert_eq!(route.state, ControlVerificationState::Unverified);
        assert_eq!(u64::from(route.revision), 3);
        assert_ne!(
            route.configuration_fingerprint,
            before.configuration_fingerprint
        );
    }
    let mut candidate = request("replaced-artifact", "output");
    candidate.authority_binding_revision = 3_u64.try_into()?;
    assert!(matches!(
        store
            .register(
                control_registration(&candidate, &receiving)?,
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::RouteBindingUnverified(device)) if i32::from(device)==7
    ));
    authorities
        .verify_route(
            7.try_into()?,
            3_i64.try_into()?,
            verification(),
            &limits(),
            &receiving,
        )
        .await?;
    candidate.authority_binding_revision = 4_u64.try_into()?;
    store
        .register(
            control_registration(&candidate, &receiving)?,
            &limits(),
            &receiving,
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn artifact_mutation_freezes_through_an_unresolved_alias_on_another_driver(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let authorities = fixture.installed.control_authority();
    execute(&db, "UPDATE channel SET driver_id=2 WHERE id=2").await?;
    authorities
        .propose_route(
            ControlRouteProposal {
                authority_id: authority_id(),
                channel_id: 2.try_into()?,
                device_id: 8.try_into()?,
                expected_revision: Some(2_i64.try_into()?),
                route_snapshot: json!({"protocol":"alternate"}),
            },
            "engineer:1",
            "Declare another route",
            &limits(),
            &receiving,
        )
        .await?;
    authorities
        .verify_route(
            8.try_into()?,
            3_i64.try_into()?,
            verification(),
            &limits(),
            &receiving,
        )
        .await?;
    let mut candidate = request("unknown-before-upgrade", "unused");
    candidate.binding.footprints = vec![ControlFootprint::WholeAuthority];
    let id = operation(
        store
            .register(
                control_registration(&candidate, &receiving)?,
                &limits(),
                &receiving,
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
            &receiving,
        )
        .await?;
    store
        .record_transition(
            id,
            State::Dispatching,
            Some(Phase::Operate),
            ControlTransition {
                state: State::Indeterminate,
                reason: "Correlated test protocol response".into(),
                evidence: Some(json!({"association":1,"ctlNum":17})),
            },
            &receiving,
        )
        .await?;
    let installed = &fixture.installed;
    let catalogue = installed.driver_registrations();
    for driver_id in [1, 2] {
        let transaction = db.begin().await?;
        assert!(
            matches!(DriverRepository::update(changed_artifact(driver_id),&transaction,&limits(), &receiving).await,
            Err(DriverMutationError::Control(ControlError::AuthorityFrozen { operation_id,.. })) if operation_id==id)
        );
        transaction.rollback().await?;
        assert!(matches!(catalogue.remove(driver_id, &receiving).await,
            Err(NGError::ConfigurationConflict(message)) if message.contains(&id.to_string())));
        assert!(execute(
            &db,
            &format!("UPDATE driver SET version='unsafe-update' WHERE id={driver_id}")
        )
        .await
        .is_err());
        assert!(
            execute(&db, &format!("DELETE FROM driver WHERE id={driver_id}"))
                .await
                .is_err()
        );
    }
    drop(catalogue);
    Ok(())
}

#[tokio::test]
async fn invalid_or_missing_artifact_identity_cannot_authorize_a_route(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let authorities = fixture.installed.control_authority();
    let transaction = db.begin().await?;
    assert!(matches!(
        DriverRepository::update(
            ActiveModel {
                id: Set(1),
                checksum: Set(String::new()),
                ..Default::default()
            },
            &transaction,
            &limits(),
            &receiving
        )
        .await,
        Err(DriverMutationError::Artifact(_))
    ));
    transaction.commit().await?;
    assert_eq!(
        Entity::find_by_id(1)
            .one(&db)
            .await?
            .ok_or("driver")?
            .checksum
            .len(),
        64
    );
    // Even external DB tampering cannot be substituted for a verified artifact identity.
    execute(&db, "UPDATE driver SET checksum='' WHERE id=1").await?;
    assert!(matches!(
        store
            .register(
                control_registration(&request("empty-artifact", "output"), &receiving)?,
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::InvalidInput(_))
    ));
    assert!(matches!(
        authorities.verify_route(7.try_into()?, 2_i64.try_into()?, verification(), &limits(), &receiving).await,
        Err(NGError::ConfigurationError(message)) if message.starts_with("invalid control input: ")
    ));
    Ok(())
}

#[tokio::test]
async fn failed_route_audit_rolls_back_artifact_metadata_and_all_verifications(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let authorities = fixture.installed.control_authority();
    let original = Entity::find_by_id(1).one(&db).await?.ok_or("driver")?;
    let before = authorities
        .retained_route(7.try_into()?, &fixture.receiving)
        .await?
        .ok_or("route")?;
    execute(&db,"CREATE TRIGGER reject_artifact_audit BEFORE INSERT ON control_authority_event BEGIN SELECT RAISE(ABORT,'fixture full audit store'); END").await?;
    let transaction = db.begin().await?;
    assert!(
        DriverRepository::update(changed_artifact(1), &transaction, &limits(), &receiving)
            .await
            .is_err()
    );
    transaction.rollback().await?;
    assert_eq!(
        Entity::find_by_id(1)
            .one(&db)
            .await?
            .ok_or("driver")?
            .checksum,
        original.checksum
    );
    let route = authorities
        .retained_route(7.try_into()?, &fixture.receiving)
        .await?
        .ok_or("route")?;
    assert_eq!(route.revision, before.revision);
    assert_eq!(route.state, ControlVerificationState::Verified);
    Ok(())
}

#[tokio::test]
async fn driver_deletion_cannot_orphan_an_existing_or_later_channel() -> Result<(), Box<dyn Error>>
{
    let fixture = database().await?;
    let db = fixture.connection();
    let installed = &fixture.installed;
    let catalogue = installed.driver_registrations();
    // The shared catalogue fixture installs built-in artifacts. This case exercises
    // deletion of custom registrations, including the independent live reference check.
    execute(&db, "UPDATE driver SET source=1 WHERE id IN (1,2)").await?;
    assert!(matches!(
        catalogue.remove(1, &fixture.receiving).await,
        Err(NGError::ConfigurationConflict(message)) if message == "driver 1 still has configured channels"
    ));
    let artifact = catalogue
        .remove(2, &fixture.receiving)
        .await?
        .ok_or("removed driver is missing")?;
    assert_eq!(artifact.as_str(), "/fixture/driver-2");
    assert!(catalogue.remove(2, &fixture.receiving).await?.is_none());
    drop(catalogue);
    assert!(Entity::find_by_id(2).one(&db).await?.is_none());
    assert!(
        execute(&db, "INSERT INTO channel(id,driver_id) VALUES(3,2)")
            .await
            .is_err()
    );
    assert!(execute(&db, "UPDATE channel SET driver_id=2 WHERE id=2")
        .await
        .is_err());
    Ok(())
}
