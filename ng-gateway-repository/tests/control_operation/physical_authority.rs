use super::*;
use ng_gateway_models::domain::control::ControlVerificationState;

#[tokio::test]
async fn authority_creation_retry_uses_its_uuid_and_creator_without_name_deduplication(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let id = PhysicalAuthorityId::try_from(Uuid::new_v4())?;
    let created = Authorities::create(
        &db,
        id,
        "same display label".into(),
        "engineer:2",
        &limits(),
        &receiving,
    )
    .await?;
    let replay = Authorities::create(
        &db,
        id,
        "same display label".into(),
        "engineer:2",
        &limits(),
        &receiving,
    )
    .await?;
    assert_eq!(replay.authority_id, created.authority_id);
    assert_eq!(replay.created_at, created.created_at);
    let count = db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "SELECT COUNT(*) AS count FROM control_authority_event WHERE authority_id=? AND kind='authorityCreated'", [id.to_string().into()],
    )).await?.ok_or("missing creation event count")?;
    assert_eq!(count.try_get::<i64>("", "count")?, 1);
    for (label, principal) in [
        ("changed label", "engineer:2"),
        ("same display label", "engineer:3"),
    ] {
        assert!(matches!(
            Authorities::create(&db, id, label.into(), principal, &limits(), &receiving).await,
            Err(ControlError::EngineeringConflict { .. })
        ));
    }
    let another_id = PhysicalAuthorityId::try_from(Uuid::new_v4())?;
    let another = Authorities::create(
        &db,
        another_id,
        "same display label".into(),
        "engineer:2",
        &limits(),
        &receiving,
    )
    .await?;
    assert_ne!(another.authority_id, created.authority_id);
    assert_eq!(another.state, ControlVerificationState::Unverified);
    Ok(())
}

fn interval(start: u64, end_exclusive: u64) -> ControlFootprint {
    ControlFootprint::Range {
        space: "modbus:holding-register".into(),
        start,
        end_exclusive,
    }
}

fn other_route(mut value: ControlRegistration) -> ControlRegistration {
    value.channel_id = 2;
    value.device_id = 8;
    value
}

#[tokio::test]
async fn authority_and_route_both_require_explicit_verification() -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let id = PhysicalAuthorityId::try_from(Uuid::new_v4())?;
    let authority = Authorities::create(
        &db,
        id,
        "new physical device".into(),
        "engineer:2",
        &limits(),
        &receiving,
    )
    .await?;
    assert_eq!(authority.state, ControlVerificationState::Unverified);
    execute(
        &db,
        "INSERT INTO device(id,channel_id,device_name,device_type,driver_config) VALUES(9,1,'device-9','fixture','{}')",
    )
    .await?;
    let route = Authorities::propose_route(
        &db,
        ControlRouteProposal {
            authority_id: id,
            channel_id: 1,
            device_id: 9,
            expected_revision: None,
            route_snapshot: json!({"route":"ap-9"}),
        },
        "engineer:2",
        "Declare a physical route",
        &limits(),
        &receiving,
    )
    .await?;
    assert_eq!(route.state, ControlVerificationState::Unverified);
    let mut input = request("unverified", "control-object");
    input.device_id = 9;
    input.binding.authority_id = id;
    input.authority_binding_revision = 1;
    assert!(
        matches!(Repository::register(&db, &input, &limits(), &receiving).await, Err(ControlError::AuthorityUnverified(value)) if value == id)
    );
    assert!(matches!(
        Authorities::verify_route(&db, 9, 1, verification(), &limits(), &receiving).await,
        Err(ControlError::AuthorityUnverified(_))
    ));
    Authorities::verify(&db, id, 1, verification(), &limits(), &receiving).await?;
    assert!(matches!(
        Repository::register(&db, &input, &limits(), &receiving).await,
        Err(ControlError::RouteBindingUnverified(9))
    ));
    Authorities::verify_route(&db, 9, 1, verification(), &limits(), &receiving).await?;
    input.authority_binding_revision = 2;
    assert!(matches!(
        Repository::register(&db, &input, &limits(), &receiving).await?,
        RegistrationOutcome::Created(_)
    ));
    Ok(())
}

#[tokio::test]
async fn concurrent_cross_channel_aliases_share_the_same_physical_exclusion(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let directory = fixture.directory();
    let db = fixture.connection();
    let other = connection(&directory.path().join("control.db")).await?;
    let first = request("channel-one", "IED/CSWI1.Pos");
    let second = other_route(request("channel-two", "IED/CSWI1.Pos"));
    let capacity = limits();
    let (first, second) = tokio::join!(
        Repository::register(&db, &first, &capacity, &receiving),
        Repository::register(&other, &second, &capacity, &receiving)
    );
    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    let (winner, loser) = if let Ok(value) = first {
        (operation(value), second)
    } else {
        (operation(second?), first)
    };
    assert!(
        matches!(loser,Err(ControlError::TargetBusy{authority_id: value,operation_id,..}) if value==authority_id() && operation_id==winner.operation_id)
    );
    Repository::record_dispatch(
        &db,
        winner.operation_id,
        State::Registered,
        None,
        Phase::Operate,
        None,
        &receiving,
    )
    .await?;
    Repository::record_transition(
        &db,
        winner.operation_id,
        State::Dispatching,
        Some(Phase::Operate),
        evidence(State::Indeterminate),
        &receiving,
    )
    .await?;
    let mut changed = request("new-name-generation", "IED/CSWI1.Pos");
    changed.configuration_revision = 88;
    changed.target_snapshot = json!({"pointKey":"renamed","generation":99});
    changed = other_route(changed);
    assert!(matches!(
        Repository::register(&db, &changed, &limits(), &receiving).await,
        Err(ControlError::TargetBusy { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn interval_overlap_uses_half_open_ranges_not_string_equality() -> Result<(), Box<dyn Error>>
{
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let mut first = request("range-one", "ignored");
    first.binding.footprints = vec![interval(100, 102)];
    Repository::register(&db, &first, &limits(), &receiving).await?;
    for (key, start, end) in [
        ("partial", 101, 103),
        ("contained", 100, 101),
        ("containing", 90, 110),
    ] {
        let mut input = other_route(request(key, "ignored"));
        input.binding.footprints = vec![interval(start, end)];
        assert!(matches!(
            Repository::register(&db, &input, &limits(), &receiving).await,
            Err(ControlError::TargetBusy { .. })
        ));
    }
    let mut adjacent = other_route(request("adjacent", "ignored"));
    adjacent.binding.footprints = vec![interval(102, 103)];
    Repository::register(&db, &adjacent, &limits(), &receiving).await?;
    let mut independent = request("separate-space", "ignored");
    independent.binding.footprints = vec![ControlFootprint::Range {
        space: "modbus:coil".into(),
        start: 100,
        end_exclusive: 102,
    }];
    Repository::register(&db, &independent, &limits(), &receiving).await?;
    assert_eq!(
        number(
            &db,
            "SELECT COUNT(*) AS n FROM control_operation_occupancy",
            "n"
        )
        .await?,
        3
    );
    Ok(())
}

#[tokio::test]
async fn complete_multi_target_claims_roll_back_together_and_unknown_holds_the_union(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let occupied = operation(
        Repository::register(&db, &request("occupied", "z"), &limits(), &receiving).await?,
    );
    let before = number(
        &db,
        "SELECT used_bytes AS n FROM control_operation_capacity",
        "n",
    )
    .await?;
    let mut batch = other_route(request("batch", "ignored"));
    batch.binding.footprints = vec![
        ControlFootprint::Object {
            space: "test-objects".into(),
            key: "a".into(),
        },
        ControlFootprint::Object {
            space: "test-objects".into(),
            key: "z".into(),
        },
        interval(10, 15),
    ];
    let rejected_id = batch.operation_id;
    assert!(matches!(
        Repository::register(&db, &batch, &limits(), &receiving).await,
        Err(ControlError::TargetBusy { .. })
    ));
    assert!(Repository::get(&db, rejected_id).await?.is_none());
    assert_eq!(
        number(
            &db,
            "SELECT used_bytes AS n FROM control_operation_capacity",
            "n"
        )
        .await?,
        before
    );
    assert_eq!(
        number(
            &db,
            "SELECT COUNT(*) AS n FROM control_operation_claim",
            "n"
        )
        .await?,
        1
    );
    Repository::record_transition(
        &db,
        occupied.operation_id,
        State::Registered,
        None,
        evidence(State::Cancelled),
        &receiving,
    )
    .await?;
    let batch = operation(Repository::register(&db, &batch, &limits(), &receiving).await?);
    Repository::record_dispatch(
        &db,
        batch.operation_id,
        State::Registered,
        None,
        Phase::Action,
        None,
        &receiving,
    )
    .await?;
    Repository::record_transition(
        &db,
        batch.operation_id,
        State::Dispatching,
        Some(Phase::Action),
        evidence(State::Indeterminate),
        &receiving,
    )
    .await?;
    for key in ["a", "z"] {
        assert!(matches!(
            Repository::register(
                &db,
                &request(&format!("blocked-{key}"), key),
                &limits(),
                &receiving
            )
            .await,
            Err(ControlError::TargetBusy { .. })
        ));
    }
    let mut range = request("blocked-range", "ignored");
    range.binding.footprints = vec![interval(14, 16)];
    assert!(matches!(
        Repository::register(&db, &range, &limits(), &receiving).await,
        Err(ControlError::TargetBusy { .. })
    ));
    Repository::reconcile_unresolved(
        &db,
        batch.operation_id,
        ControlReconciliation::Operator {
            principal: "engineer:1".into(),
            reason: "All three physical targets were inspected".into(),
            evidence: json!({"inspectedTargets":["a","z","registers:10..15"]}),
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
        0
    );
    assert_eq!(
        number(
            &db,
            "SELECT COUNT(*) AS n FROM control_operation_claim",
            "n"
        )
        .await?,
        4
    );
    assert!(execute(&db, "DELETE FROM control_operation_claim")
        .await
        .is_err());
    Ok(())
}

#[tokio::test]
async fn whole_authority_conflicts_with_every_object_and_coordinate_space(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let first = operation(
        Repository::register(&db, &request("object", "object-one"), &limits(), &receiving).await?,
    );
    let mut restart = other_route(request("restart", "ignored"));
    restart.binding.footprints = vec![ControlFootprint::WholeAuthority];
    assert!(matches!(
        Repository::register(&db, &restart, &limits(), &receiving).await,
        Err(ControlError::TargetBusy { .. })
    ));
    Repository::record_transition(
        &db,
        first.operation_id,
        State::Registered,
        None,
        evidence(State::Cancelled),
        &receiving,
    )
    .await?;
    Repository::register(&db, &restart, &limits(), &receiving).await?;
    let mut range = request("other-range", "ignored");
    range.binding.footprints = vec![interval(999, 1000)];
    assert!(matches!(
        Repository::register(&db, &range, &limits(), &receiving).await,
        Err(ControlError::TargetBusy { .. })
    ));
    assert!(matches!(
        Repository::register(
            &db,
            &request("other-object", "unrelated-object"),
            &limits(),
            &receiving
        )
        .await,
        Err(ControlError::TargetBusy { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn explicit_shared_object_claim_fences_multiple_coordinate_spaces(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let shared = ControlFootprint::Object {
        space: "engineered-actuator".into(),
        key: "pump-7".into(),
    };
    let mut modbus = request("modbus", "ignored");
    modbus.binding.footprints = vec![shared.clone(), interval(10, 11)];
    Repository::register(&db, &modbus, &limits(), &receiving).await?;
    let mut opcua = other_route(request("opcua", "ignored"));
    opcua.binding.footprints = vec![
        shared,
        ControlFootprint::Object {
            space: "opcua-node".into(),
            key: "nsu=urn:plant;s=pump.start".into(),
        },
    ];
    assert!(matches!(
        Repository::register(&db, &opcua, &limits(), &receiving).await,
        Err(ControlError::TargetBusy { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn unknown_on_one_route_freezes_engineering_changes_through_every_alias(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let operation = operation(
        Repository::register(&db, &request("unknown", "object"), &limits(), &receiving).await?,
    );
    Repository::record_dispatch(
        &db,
        operation.operation_id,
        State::Registered,
        None,
        Phase::Operate,
        None,
        &receiving,
    )
    .await?;
    Repository::record_transition(
        &db,
        operation.operation_id,
        State::Dispatching,
        Some(Phase::Operate),
        evidence(State::Indeterminate),
        &receiving,
    )
    .await?;
    assert!(Authorities::has_unresolved(&db, authority_id(), &fixture.receiving).await?);
    assert!(matches!(
        Authorities::invalidate(
            &db,
            authority_id(),
            2,
            verification(),
            &limits(),
            &receiving
        )
        .await,
        Err(ControlError::AuthorityFrozen { .. })
    ));
    assert!(matches!(
        Authorities::verify_route(&db, 8, 2, verification(), &limits(), &receiving).await,
        Err(ControlError::AuthorityFrozen { .. })
    ));
    assert!(matches!(
        Authorities::propose_route(
            &db,
            ControlRouteProposal {
                authority_id: authority_id(),
                channel_id: 2,
                device_id: 8,
                expected_revision: Some(2),
                route_snapshot: json!({"newAlias":"other-name"})
            },
            "engineer:1",
            "Change alias",
            &limits(),
            &receiving
        )
        .await,
        Err(ControlError::AuthorityFrozen { .. })
    ));
    let other = PhysicalAuthorityId::try_from(Uuid::new_v4())?;
    Authorities::create(
        &db,
        other,
        "other authority".into(),
        "engineer:1",
        &limits(),
        &receiving,
    )
    .await?;
    assert!(matches!(
        Authorities::propose_route(
            &db,
            ControlRouteProposal {
                authority_id: other,
                channel_id: 2,
                device_id: 8,
                expected_revision: Some(2),
                route_snapshot: json!({"newAuthority":true})
            },
            "engineer:1",
            "Reassign alias",
            &limits(),
            &receiving
        )
        .await,
        Err(ControlError::AuthorityFrozen { .. })
    ));
    let transaction = db.begin().await?;
    assert!(matches!(
        Authorities::remove_routes(
            &transaction,
            &[8],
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
async fn changed_route_configuration_cannot_reuse_a_verified_binding_or_grant_dispatch(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let operation = operation(
        Repository::register(
            &db,
            &request("before-config-change", "object"),
            &limits(),
            &receiving,
        )
        .await?,
    );
    execute(
        &db,
        "UPDATE device SET driver_config='{\"unit\":9}' WHERE id=7",
    )
    .await?;
    assert!(matches!(
        Repository::record_dispatch(
            &db,
            operation.operation_id,
            State::Registered,
            None,
            Phase::Operate,
            None,
            &receiving
        )
        .await,
        Err(ControlError::RouteBindingUnverified(7))
    ));
    assert!(matches!(
        Repository::register(
            &db,
            &request("after-config-change", "different-object"),
            &limits(),
            &receiving
        )
        .await,
        Err(ControlError::RouteBindingUnverified(7))
    ));
    assert_eq!(
        Repository::get(&db, operation.operation_id)
            .await?
            .ok_or("missing operation")?
            .state,
        State::Registered
    );
    Repository::record_transition(
        &db,
        operation.operation_id,
        State::Registered,
        None,
        evidence(State::Cancelled),
        &receiving,
    )
    .await?;
    assert!(matches!(
        Authorities::verify_route(&db, 7, 2, verification(), &limits(), &receiving).await,
        Err(ControlError::RouteBindingUnverified(7))
    ));
    let proposed = Authorities::propose_route(
        &db,
        ControlRouteProposal {
            authority_id: authority_id(),
            channel_id: 1,
            device_id: 7,
            expected_revision: Some(2),
            route_snapshot: json!({"unit":9}),
        },
        "engineer:1",
        "Changed transport route requires re-verification",
        &limits(),
        &receiving,
    )
    .await?;
    assert_eq!(proposed.state, ControlVerificationState::Unverified);
    let verified = Authorities::verify_route(
        &db,
        7,
        proposed.revision,
        verification(),
        &limits(),
        &receiving,
    )
    .await?;
    let mut input = request("new-verified-route", "object");
    input.authority_binding_revision = verified.revision;
    Repository::register(&db, &input, &limits(), &receiving).await?;
    Ok(())
}

#[tokio::test]
async fn verification_and_footprint_history_are_immutable_and_capacity_is_not_free(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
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
    invalid_verification.evidence = serde_json::Value::Null;
    assert!(matches!(
        Authorities::verify_route(&db, 7, 2, invalid_verification, &limits(), &receiving).await,
        Err(ControlError::InvalidInput(_))
    ));
    assert!(matches!(
        Authorities::verify_route(&db, 7, 1, verification(), &limits(), &receiving).await,
        Err(ControlError::EngineeringConflict { .. })
    ));
    let transaction = db.begin().await?;
    Authorities::remove_routes(
        &transaction,
        &[7],
        "engineer:1",
        "Retire route after all controls finished",
        &limits(),
        &receiving,
    )
    .await?;
    transaction.commit().await?;
    assert!(Authorities::read_route(&db, 7, &fixture.receiving)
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
async fn sqlite_trigger_also_rejects_overlap_when_application_preflight_is_bypassed(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let mut request = request("occupied-range", "ignored");
    request.binding.footprints = vec![interval(100, 102)];
    let source = operation(Repository::register(&db, &request, &limits(), &receiving).await?);
    let mut binding = source.binding.clone();
    binding.footprints = vec![interval(101, 103)];
    let candidate = Uuid::new_v4();
    let transaction = db.begin().await?;
    let columns = transaction
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "PRAGMA table_info(control_operation)".to_owned(),
        ))
        .await?
        .into_iter()
        .map(|row| row.try_get::<String>("", "name"))
        .collect::<Result<Vec<_>, _>>()?;
    let mut values = Vec::<sea_orm::Value>::new();
    let projection = columns
        .iter()
        .map(|column| match column.as_str() {
            "operation_id" => {
                values.push(candidate.to_string().into());
                "?".to_string()
            }
            "idempotency_key" => {
                values.push("raw-candidate".into());
                "?".to_string()
            }
            "binding_json" => {
                values.push(
                    serde_json::to_string(&binding)
                        .expect("fixture binding serializes")
                        .into(),
                );
                "?".to_string()
            }
            "event_count" => "0".to_string(),
            name => format!("\"{}\"", name.replace('"', "\"\"")),
        })
        .collect::<Vec<_>>()
        .join(",");
    values.push(source.operation_id.to_string().into());
    transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        format!("INSERT INTO control_operation SELECT {projection} FROM control_operation WHERE operation_id=?"),values)).await?;
    transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "INSERT INTO control_operation_claim(operation_id,ordinal,authority_id,kind,space,range_start,range_end) VALUES(?,0,?,'range','modbus:holding-register',101,103)",
        [candidate.to_string().into(),authority_id().to_string().into()])).await?;
    assert!(transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "INSERT INTO control_operation_occupancy(operation_id,ordinal,authority_id,channel_id,device_id,kind,space,range_start,range_end) VALUES(?,0,?,1,7,'range','modbus:holding-register',101,103)",
        [candidate.to_string().into(),authority_id().to_string().into()])).await.is_err());
    transaction.rollback().await?;
    assert!(Repository::get(&db, candidate).await?.is_none());
    assert_eq!(
        number(
            &db,
            "SELECT COUNT(*) AS n FROM control_operation_occupancy",
            "n"
        )
        .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn removing_and_recreating_a_route_never_reuses_its_old_verification_revision(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let transaction = db.begin().await?;
    Authorities::remove_routes(
        &transaction,
        &[7],
        "engineer:1",
        "Detach the old route",
        &limits(),
        &receiving,
    )
    .await?;
    transaction.commit().await?;
    let proposed = Authorities::propose_route(
        &db,
        ControlRouteProposal {
            authority_id: authority_id(),
            channel_id: 1,
            device_id: 7,
            expected_revision: None,
            route_snapshot: json!({"newRouteProof":true}),
        },
        "engineer:1",
        "Recreate a route after explicit engineering change",
        &limits(),
        &receiving,
    )
    .await?;
    assert_eq!(proposed.revision, 3);
    let verified =
        Authorities::verify_route(&db, 7, 3, verification(), &limits(), &receiving).await?;
    assert_eq!(verified.revision, 4);
    assert!(matches!(
        Repository::register(
            &db,
            &request("stale-route-grant", "object"),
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
    current.authority_binding_revision = 4;
    Repository::register(&db, &current, &limits(), &receiving).await?;
    Ok(())
}

#[tokio::test]
async fn mixed_driver_routes_require_whole_authority_even_when_spaces_differ(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    assert!(!Authorities::requires_whole_authority(&db, authority_id(), &fixture.receiving).await?);
    execute(&db, "UPDATE channel SET driver_id=2 WHERE id=2").await?;
    Authorities::propose_route(
        &db,
        ControlRouteProposal {
            authority_id: authority_id(),
            channel_id: 2,
            device_id: 8,
            expected_revision: Some(2),
            route_snapshot: json!({"independentlyVerifiedProtocol":"other-driver"}),
        },
        "engineer:1",
        "Declare and verify alternate protocol route",
        &limits(),
        &receiving,
    )
    .await?;
    Authorities::verify_route(&db, 8, 3, verification(), &limits(), &receiving).await?;
    assert!(Authorities::requires_whole_authority(&db, authority_id(), &fixture.receiving).await?);
    let mut narrow = request("narrow-after-route-change", "unused");
    narrow.binding.footprints = vec![interval(10, 11)];
    assert!(
        matches!(Repository::register(&db,&narrow,&limits(), &receiving).await,Err(ControlError::MixedProtocolScopeRequired(id)) if id==authority_id())
    );
    let mut whole = request("whole-protocol-one", "unused");
    whole.binding.footprints = vec![ControlFootprint::WholeAuthority];
    let registered = operation(Repository::register(&db, &whole, &limits(), &receiving).await?);
    let mut competitor = other_route(request("whole-protocol-two", "unused"));
    competitor.authority_binding_revision = 4;
    competitor.binding.footprints = vec![ControlFootprint::WholeAuthority];
    assert!(
        matches!(Repository::register(&db,&competitor,&limits(), &receiving).await,Err(ControlError::TargetBusy { operation_id,.. }) if operation_id==registered.operation_id)
    );
    Repository::record_dispatch(
        &db,
        registered.operation_id,
        State::Registered,
        None,
        Phase::Operate,
        None,
        &receiving,
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn dispatch_rechecks_mixed_route_scope_even_after_a_direct_storage_bypass(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let registered = operation(
        Repository::register(
            &db,
            &request("scoped-before-mixed", "physical-output"),
            &limits(),
            &receiving,
        )
        .await?,
    );
    // Deliberately bypass the configuration coordinator to verify the persistence send gate itself.
    execute(&db, "UPDATE channel SET driver_id=2 WHERE id=2").await?;
    assert!(
        matches!(Repository::record_dispatch(&db,registered.operation_id,State::Registered,None,Phase::Operate, None, &receiving).await,
        Err(ControlError::MixedProtocolScopeRequired(id)) if id==authority_id())
    );
    assert!(execute(&db,&format!("INSERT INTO control_operation_event(operation_id,sequence,previous_state,state,phase,phase_mask,reason,recorded_at,encoded_bytes) VALUES('{}',2,'registered','dispatching','operate',16,'bypassed application',CURRENT_TIMESTAMP,256)",registered.operation_id)).await.is_err());
    assert_eq!(
        Repository::get(&db, registered.operation_id)
            .await?
            .ok_or("operation")?
            .state,
        State::Registered
    );
    assert!(Repository::has_unresolved_channel(&db, 1).await?);
    Ok(())
}

#[tokio::test]
async fn registered_narrow_claim_freezes_new_cross_driver_route_before_it_can_expand_scope(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    execute(&db, "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(3,2,'channel-3','{}','{}')").await?;
    execute(
        &db,
        "INSERT INTO device(id,channel_id,device_name,device_type,driver_config) VALUES(9,3,'device-9','fixture','{}')",
    )
    .await?;
    let registered = operation(
        Repository::register(
            &db,
            &request("narrow-pending", "physical-output"),
            &limits(),
            &receiving,
        )
        .await?,
    );
    assert!(
        matches!(Authorities::propose_route(&db,ControlRouteProposal {
        authority_id:authority_id(),channel_id:3,device_id:9,expected_revision:None,
        route_snapshot:json!({"alternateProtocol":true}),
    },"engineer:1","Add alternate protocol route",&limits(), &receiving).await,
        Err(ControlError::AuthorityFrozen { operation_id,.. }) if operation_id==registered.operation_id)
    );
    assert!(Authorities::read_route(&db, 9, &fixture.receiving)
        .await?
        .is_none());
    assert!(!Authorities::requires_whole_authority(&db, authority_id(), &fixture.receiving).await?);
    Repository::record_dispatch(
        &db,
        registered.operation_id,
        State::Registered,
        None,
        Phase::Operate,
        None,
        &receiving,
    )
    .await?;
    Ok(())
}
