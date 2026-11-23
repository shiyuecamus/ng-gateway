use super::*;

#[tokio::test]
async fn distinct_authenticated_principals_own_independent_business_request_keys(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let directory = fixture.directory();
    let db = fixture.connection();
    let other = connection(&directory.path().join("control.db")).await?;
    let mut first = request("1", "actuator:first");
    first.principal = "app:1".into();
    first.scope = "deviceAction".into();
    let mut second = request("1", "actuator:second");
    second.principal = "app:2".into();
    second.scope = first.scope.clone();
    second.client_request = json!({"actionId":8,"value":false});
    let capacity = limits();
    let (one, two) = tokio::join!(
        Repository::register(&db, &first, &capacity, &receiving),
        Repository::register(&other, &second, &capacity, &receiving)
    );
    let one = operation(one?);
    let two = operation(two?);
    assert_ne!(one.operation_id, two.operation_id);
    assert_ne!(one.fingerprint, two.fingerprint);
    for (registration, expected) in [(first, one.operation_id), (second, two.operation_id)] {
        let found = Repository::get_by_idempotency(
            &db,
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
    assert!(Repository::get_by_idempotency(
        &db,
        "app:3",
        "deviceAction",
        "1",
        &json!({}),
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
    let db = fixture.connection();
    let mut first = request("command-1", "same-physical-output");
    first.principal = "app:1".into();
    let original = operation(Repository::register(&db, &first, &limits(), &receiving).await?);
    let mut other = first.clone();
    other.operation_id = Uuid::new_v4();
    other.principal = "app:2".into();
    assert!(
        matches!(Repository::register(&db,&other,&limits(), &receiving).await,
        Err(ControlError::TargetBusy { operation_id,.. }) if operation_id==original.operation_id)
    );
    Repository::record_transition(
        &db,
        original.operation_id,
        State::Registered,
        None,
        evidence(State::Cancelled),
        &receiving,
    )
    .await?;
    let admitted = operation(Repository::register(&db, &other, &limits(), &receiving).await?);
    assert_eq!(admitted.operation_id, other.operation_id);
    assert_ne!(admitted.operation_id, original.operation_id);
    Ok(())
}

#[tokio::test]
async fn same_principal_namespace_and_key_conflict_on_changed_intent_but_namespaces_remain_distinct(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let first = request("stable-key", "object-one");
    let original = operation(Repository::register(&db, &first, &limits(), &receiving).await?);
    let mut changed = first.clone();
    changed.operation_id = Uuid::new_v4();
    changed.client_request = json!({"pointId":999,"value":false});
    assert!(matches!(
        Repository::register(&db, &changed, &limits(), &receiving).await,
        Err(ControlError::IdempotencyConflict)
    ));
    let mut different_namespace = request("stable-key", "object-two");
    different_namespace.scope = "different-business-namespace".into();
    let other =
        operation(Repository::register(&db, &different_namespace, &limits(), &receiving).await?);
    assert_ne!(original.operation_id, other.operation_id);
    let mut uuid_collision = request("not-the-original-key", "object-three");
    uuid_collision.principal = "another-user".into();
    uuid_collision.operation_id = original.operation_id;
    assert!(
        matches!(Repository::register(&db,&uuid_collision,&limits(), &receiving).await,Err(ControlError::OperationIdConflict(id)) if id==original.operation_id)
    );
    Ok(())
}

#[tokio::test]
async fn body_free_recovery_returns_only_the_authenticated_principals_original_intent(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let mut original = request("lost-response", "physical-original");
    original.scope = "control".into();
    let registered = operation(Repository::register(&db, &original, &limits(), &receiving).await?);
    let recovered = Repository::find_by_identity(
        &db,
        &original.principal,
        &original.scope,
        &original.idempotency_key,
        &limits(),
        &receiving,
    )
    .await?
    .ok_or("lost original intent")?;
    assert_eq!(recovered.operation_id, registered.operation_id);
    assert_eq!(recovered.client_request, original.client_request);
    assert!(Repository::find_by_identity(
        &db,
        "user:another",
        &original.scope,
        &original.idempotency_key,
        &limits(),
        &receiving,
    )
    .await?
    .is_none());
    assert!(Repository::find_by_identity(
        &db,
        &original.principal,
        "different-scope",
        &original.idempotency_key,
        &limits(),
        &receiving,
    )
    .await?
    .is_none());
    for (principal, scope, key) in [
        ("", "control", "key"),
        ("user:42", " ", "key"),
        ("user:42", "control", "\n"),
    ] {
        assert!(matches!(
            Repository::find_by_identity(&db, principal, scope, key, &limits(), &receiving).await,
            Err(ControlError::InvalidInput(_))
        ));
    }
    Ok(())
}
