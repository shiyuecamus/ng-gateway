use super::*;
use ng_gateway_test_support::sqlite;

#[tokio::test]
async fn distinct_authenticated_principals_own_independent_business_request_keys(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let other = &fixture.installed;
    let other_store = other.control_operations();
    let mut first = request("1", "actuator:first");
    first.principal = "app:1".into();
    first.scope = "deviceAction".into();
    let mut second = request("1", "actuator:second");
    second.principal = "app:2".into();
    second.scope = first.scope.clone();
    second.client_request = sqlite::intent(&json!({"actionId":8,"value":false}));
    let capacity = limits();
    let (one, two) = tokio::join!(
        store.register(
            sqlite::control_registration(&first, &receiving)?,
            &capacity,
            &receiving
        ),
        other_store.register(
            sqlite::control_registration(&second, &receiving)?,
            &capacity,
            &receiving
        )
    );
    let one = operation(one?);
    let two = operation(two?);
    assert_ne!(one.operation_id, two.operation_id);
    assert_ne!(one.fingerprint, two.fingerprint);
    for (registration, expected) in [(first, one.operation_id), (second, two.operation_id)] {
        let found = store
            .get_by_idempotency(
                &registration.principal,
                &registration.scope,
                &registration.idempotency_key,
                &registration.client_request,
                &capacity,
                &receiving,
            )
            .await?
            .ok_or("own identity missing")?;
        assert_eq!(found.operation_id, expected);
        assert_eq!(found.principal, registration.principal);
    }
    assert!(store
        .get_by_idempotency(
            "app:3",
            "deviceAction",
            &"1".parse()?,
            &sqlite::intent(&json!({})),
            &capacity,
            &receiving,
        )
        .await?
        .is_none());
    assert_eq!(
        number(&db, "SELECT COUNT(*) AS n FROM control_operation", "n").await?,
        2
    );
    Ok(())
}

#[tokio::test]
async fn identical_key_across_principals_never_bypasses_global_physical_exclusion(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let store = fixture.installed.control_operations();
    let mut first = request("command-1", "same-physical-output");
    first.principal = "app:1".into();
    let original = operation(
        store
            .register(
                sqlite::control_registration(&first, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let mut other = first.clone();
    other.operation_id = Uuid::new_v4().try_into()?;
    other.principal = "app:2".into();
    assert!(
        matches!(store.register(sqlite::control_registration(&other, &receiving)?,&limits(), &receiving).await,
        Err(ControlError::TargetBusy { operation_id,.. }) if operation_id==original.operation_id)
    );
    store
        .record_transition(
            original.operation_id,
            State::Registered,
            None,
            evidence(State::Cancelled),
            &receiving,
        )
        .await?;
    let admitted = operation(
        store
            .register(
                sqlite::control_registration(&other, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    assert_eq!(admitted.operation_id, other.operation_id);
    assert_ne!(admitted.operation_id, original.operation_id);
    Ok(())
}

#[tokio::test]
async fn same_principal_namespace_and_key_conflict_on_changed_intent_but_namespaces_remain_distinct(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let store = fixture.installed.control_operations();
    let first = request("stable-key", "object-one");
    let original = operation(
        store
            .register(
                sqlite::control_registration(&first, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let mut changed = first.clone();
    changed.operation_id = Uuid::new_v4().try_into()?;
    changed.client_request = sqlite::intent(&json!({"pointId":999,"value":false}));
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&changed, &receiving)?,
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::IdempotencyConflict)
    ));
    let mut different_namespace = request("stable-key", "object-two");
    different_namespace.scope = "different-business-namespace".into();
    let other = operation(
        store
            .register(
                sqlite::control_registration(&different_namespace, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    assert_ne!(original.operation_id, other.operation_id);
    let mut uuid_collision = request("not-the-original-key", "object-three");
    uuid_collision.principal = "another-user".into();
    uuid_collision.operation_id = original.operation_id;
    assert!(
        matches!(store.register(sqlite::control_registration(&uuid_collision, &receiving)?,&limits(), &receiving).await,Err(ControlError::OperationIdConflict(id)) if id==original.operation_id)
    );
    Ok(())
}
