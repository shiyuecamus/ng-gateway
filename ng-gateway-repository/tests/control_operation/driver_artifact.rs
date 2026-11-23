use super::*;
use ng_gateway_models::{domain::control::ControlVerificationState, entities::driver};
use ng_gateway_repository::driver::DriverMutationError;
use ng_gateway_repository::driver::DriverRepository;
use sea_orm::{EntityTrait, Set};

fn changed_artifact(id: i32) -> driver::ActiveModel {
    driver::ActiveModel {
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
    let before = Authorities::read_route(&db, 7, &fixture.receiving)
        .await?
        .ok_or("route")?;
    let transaction = db.begin().await?;
    DriverRepository::update(changed_artifact(1), &transaction, &limits(), &receiving).await?;
    transaction.commit().await?;
    for device_id in [7, 8] {
        let route = Authorities::read_route(&db, device_id, &fixture.receiving)
            .await?
            .ok_or("route")?;
        assert_eq!(route.state, ControlVerificationState::Unverified);
        assert_eq!(route.revision, 3);
        assert_ne!(
            route.configuration_fingerprint,
            before.configuration_fingerprint
        );
    }
    let mut candidate = request("replaced-artifact", "output");
    candidate.authority_binding_revision = 3;
    assert!(matches!(
        Repository::register(&db, &candidate, &limits(), &receiving).await,
        Err(ControlError::RouteBindingUnverified(7))
    ));
    Authorities::verify_route(&db, 7, 3, verification(), &limits(), &receiving).await?;
    candidate.authority_binding_revision = 4;
    Repository::register(&db, &candidate, &limits(), &receiving).await?;
    Ok(())
}

#[tokio::test]
async fn artifact_mutation_freezes_through_an_unresolved_alias_on_another_driver(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    execute(&db, "UPDATE channel SET driver_id=2 WHERE id=2").await?;
    Authorities::propose_route(
        &db,
        ControlRouteProposal {
            authority_id: authority_id(),
            channel_id: 2,
            device_id: 8,
            expected_revision: Some(2),
            route_snapshot: json!({"protocol":"alternate"}),
        },
        "engineer:1",
        "Declare another route",
        &limits(),
        &receiving,
    )
    .await?;
    Authorities::verify_route(&db, 8, 3, verification(), &limits(), &receiving).await?;
    let mut candidate = request("unknown-before-upgrade", "unused");
    candidate.binding.footprints = vec![ControlFootprint::WholeAuthority];
    let id =
        operation(Repository::register(&db, &candidate, &limits(), &receiving).await?).operation_id;
    Repository::record_dispatch(
        &db,
        id,
        State::Registered,
        None,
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
        evidence(State::Indeterminate),
        &receiving,
    )
    .await?;
    for driver_id in [1, 2] {
        let transaction = db.begin().await?;
        assert!(
            matches!(DriverRepository::update(changed_artifact(driver_id),&transaction,&limits(), &receiving).await,
            Err(DriverMutationError::Control(ControlError::AuthorityFrozen { operation_id,.. })) if operation_id==id)
        );
        transaction.rollback().await?;
        let transaction = db.begin().await?;
        assert!(
            matches!(DriverRepository::delete(driver_id,&transaction,&receiving).await,
            Err(DriverMutationError::Control(ControlError::AuthorityFrozen { operation_id,.. })) if operation_id==id)
        );
        transaction.rollback().await?;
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
    Ok(())
}

#[tokio::test]
async fn invalid_or_missing_artifact_identity_cannot_authorize_a_route(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let transaction = db.begin().await?;
    assert!(matches!(
        DriverRepository::update(
            driver::ActiveModel {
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
        driver::Entity::find_by_id(1)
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
        Repository::register(
            &db,
            &request("empty-artifact", "output"),
            &limits(),
            &receiving
        )
        .await,
        Err(ControlError::InvalidInput(_))
    ));
    assert!(matches!(
        Authorities::verify_route(&db, 7, 2, verification(), &limits(), &receiving).await,
        Err(ControlError::InvalidInput(_))
    ));
    Ok(())
}

#[tokio::test]
async fn failed_route_audit_rolls_back_artifact_metadata_and_all_verifications(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let original = driver::Entity::find_by_id(1)
        .one(&db)
        .await?
        .ok_or("driver")?;
    let before = Authorities::read_route(&db, 7, &fixture.receiving)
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
        driver::Entity::find_by_id(1)
            .one(&db)
            .await?
            .ok_or("driver")?
            .checksum,
        original.checksum
    );
    let route = Authorities::read_route(&db, 7, &fixture.receiving)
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
    let transaction = db.begin().await?;
    assert!(matches!(
        DriverRepository::delete(1, &transaction, &fixture.receiving).await,
        Err(DriverMutationError::InUse(1))
    ));
    transaction.rollback().await?;
    let transaction = db.begin().await?;
    DriverRepository::delete(2, &transaction, &fixture.receiving).await?;
    transaction.commit().await?;
    assert!(driver::Entity::find_by_id(2).one(&db).await?.is_none());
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
