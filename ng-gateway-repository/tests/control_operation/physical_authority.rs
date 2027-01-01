use super::*;
use ng_gateway_domain::{
    domain::control::{feedback::Dispatch, ControlVerificationState},
    error::NGError,
};
use ng_gateway_models::identity::OperationId;
use ng_gateway_test_support::sqlite;
use sea_orm::Value;

#[tokio::test]
async fn authority_creation_retry_uses_its_uuid_and_creator_without_name_deduplication(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let authorities = fixture.installed.control_authority();
    let id = PhysicalAuthorityId::try_from(Uuid::new_v4())?;
    let created = authorities
        .create(
            id,
            "same display label".into(),
            "engineer:2",
            &limits(),
            &receiving,
        )
        .await?;
    let replay = authorities
        .create(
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
            authorities.create(id, label.into(), principal, &limits(), &receiving).await,
            Err(NGError::ConfigurationConflict(message))
                if message == "engineering control revision changed: expected 0, actual 1"
        ));
    }
    let another_id = PhysicalAuthorityId::try_from(Uuid::new_v4())?;
    let another = authorities
        .create(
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
    value.channel_id = 2i32.try_into().expect("valid fixture channel_id");
    value.device_id = 8i32.try_into().expect("valid fixture device_id");
    value.target_snapshot = sqlite::resolution(2, 8, "other");
    value
}

#[tokio::test]
async fn authority_and_route_both_require_explicit_verification() -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let authorities = fixture.installed.control_authority();
    let id = PhysicalAuthorityId::try_from(Uuid::new_v4())?;
    let authority = authorities
        .create(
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
    let route = authorities
        .propose_route(
            ControlRouteProposal {
                authority_id: id,
                channel_id: 1.try_into()?,
                device_id: 9.try_into()?,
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
    input.device_id = 9i32.try_into().expect("valid fixture device_id");
    input.target_snapshot = sqlite::resolution(1, 9, "unverified");
    input.binding.authority_id = id;
    input.authority_binding_revision = 1u64
        .try_into()
        .expect("valid fixture authority_binding_revision");
    assert!(
        matches!(store.register(sqlite::control_registration(&input, &receiving)?, &limits(), &receiving).await, Err(ControlError::AuthorityUnverified(value)) if value == id)
    );
    assert!(matches!(
        authorities.verify_route(9.try_into()?, 1_i64.try_into()?, verification(), &limits(), &receiving).await,
        Err(NGError::ConfigurationError(message))
            if message == format!("physical authority {id} has not been explicitly verified")
    ));
    authorities
        .verify(id, 1_i64.try_into()?, verification(), &limits(), &receiving)
        .await?;
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&input, &receiving)?,
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::RouteBindingUnverified(device)) if i32::from(device)==9
    ));
    authorities
        .verify_route(
            9.try_into()?,
            1_i64.try_into()?,
            verification(),
            &limits(),
            &receiving,
        )
        .await?;
    input.authority_binding_revision = 2u64
        .try_into()
        .expect("valid fixture authority_binding_revision");
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&input, &receiving)?,
                &limits(),
                &receiving
            )
            .await?,
        RegistrationOutcome::Created { .. }
    ));
    Ok(())
}

#[tokio::test]
async fn concurrent_cross_channel_aliases_share_the_same_physical_exclusion(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let store = fixture.installed.control_operations();
    let other = &fixture.installed;
    let other_store = other.control_operations();
    let first = request("channel-one", "IED/CSWI1.Pos");
    let second = other_route(request("channel-two", "IED/CSWI1.Pos"));
    let capacity = limits();
    let (first, second) = tokio::join!(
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
    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    let (winner, loser) = if let Ok(value) = first {
        (operation(value), second)
    } else {
        (operation(second?), first)
    };
    assert!(
        matches!(loser,Err(ControlError::TargetBusy{authority_id: value,operation_id,..}) if value==authority_id() && operation_id==winner.operation_id)
    );
    store
        .record_dispatch(
            winner.operation_id,
            State::Registered,
            None,
            Phase::Operate,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    store
        .record_transition(
            winner.operation_id,
            State::Dispatching,
            Some(Phase::Operate),
            evidence(State::Indeterminate),
            &receiving,
        )
        .await?;
    let mut changed = request("new-name-generation", "IED/CSWI1.Pos");
    changed.configuration_revision = 88u64
        .try_into()
        .expect("valid fixture configuration_revision");
    changed.target_snapshot = sqlite::resolution(1, 7, "renamed");
    changed = other_route(changed);
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&changed, &receiving)?,
                &limits(),
                &receiving
            )
            .await,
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
    let store = fixture.installed.control_operations();
    let mut first = request("range-one", "ignored");
    first.binding.footprints = vec![interval(100, 102)];
    store
        .register(
            sqlite::control_registration(&first, &receiving)?,
            &limits(),
            &receiving,
        )
        .await?;
    for (key, start, end) in [
        ("partial", 101, 103),
        ("contained", 100, 101),
        ("containing", 90, 110),
    ] {
        let mut input = other_route(request(key, "ignored"));
        input.binding.footprints = vec![interval(start, end)];
        assert!(matches!(
            store
                .register(
                    sqlite::control_registration(&input, &receiving)?,
                    &limits(),
                    &receiving
                )
                .await,
            Err(ControlError::TargetBusy { .. })
        ));
    }
    let mut adjacent = other_route(request("adjacent", "ignored"));
    adjacent.binding.footprints = vec![interval(102, 103)];
    store
        .register(
            sqlite::control_registration(&adjacent, &receiving)?,
            &limits(),
            &receiving,
        )
        .await?;
    let mut independent = request("separate-space", "ignored");
    independent.binding.footprints = vec![ControlFootprint::Range {
        space: "modbus:coil".into(),
        start: 100,
        end_exclusive: 102,
    }];
    store
        .register(
            sqlite::control_registration(&independent, &receiving)?,
            &limits(),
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
    let store = fixture.installed.control_operations();
    let occupied = operation(
        store
            .register(
                sqlite::control_registration(&request("occupied", "z"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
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
        store
            .register(
                sqlite::control_registration(&batch, &receiving)?,
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::TargetBusy { .. })
    ));
    assert!(observed_operation(&db, rejected_id).await?.is_none());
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
    store
        .record_transition(
            occupied.operation_id,
            State::Registered,
            None,
            evidence(State::Cancelled),
            &receiving,
        )
        .await?;
    let batch = operation(
        store
            .register(
                sqlite::control_registration(&batch, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    store
        .record_dispatch(
            batch.operation_id,
            State::Registered,
            None,
            Phase::Action,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    store
        .record_transition(
            batch.operation_id,
            State::Dispatching,
            Some(Phase::Action),
            evidence(State::Indeterminate),
            &receiving,
        )
        .await?;
    for key in ["a", "z"] {
        assert!(matches!(
            store
                .register(
                    sqlite::control_registration(
                        &request(&format!("blocked-{key}"), key),
                        &receiving
                    )?,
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
        store
            .register(
                sqlite::control_registration(&range, &receiving)?,
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::TargetBusy { .. })
    ));
    store
        .reconcile_unresolved(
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
    let store = fixture.installed.control_operations();
    let first = operation(
        store
            .register(
                sqlite::control_registration(&request("object", "object-one"), &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let mut restart = other_route(request("restart", "ignored"));
    restart.binding.footprints = vec![ControlFootprint::WholeAuthority];
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&restart, &receiving)?,
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::TargetBusy { .. })
    ));
    store
        .record_transition(
            first.operation_id,
            State::Registered,
            None,
            evidence(State::Cancelled),
            &receiving,
        )
        .await?;
    store
        .register(
            sqlite::control_registration(&restart, &receiving)?,
            &limits(),
            &receiving,
        )
        .await?;
    let mut range = request("other-range", "ignored");
    range.binding.footprints = vec![interval(999, 1000)];
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&range, &receiving)?,
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::TargetBusy { .. })
    ));
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(
                    &request("other-object", "unrelated-object"),
                    &receiving
                )?,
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
    let store = fixture.installed.control_operations();
    let shared = ControlFootprint::Object {
        space: "engineered-actuator".into(),
        key: "pump-7".into(),
    };
    let mut modbus = request("modbus", "ignored");
    modbus.binding.footprints = vec![shared.clone(), interval(10, 11)];
    store
        .register(
            sqlite::control_registration(&modbus, &receiving)?,
            &limits(),
            &receiving,
        )
        .await?;
    let mut opcua = other_route(request("opcua", "ignored"));
    opcua.binding.footprints = vec![
        shared,
        ControlFootprint::Object {
            space: "opcua-node".into(),
            key: "nsu=urn:plant;s=pump.start".into(),
        },
    ];
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(&opcua, &receiving)?,
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::TargetBusy { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn changed_route_configuration_cannot_reuse_a_verified_binding_or_grant_dispatch(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let authorities = fixture.installed.control_authority();
    let operation = operation(
        store
            .register(
                sqlite::control_registration(
                    &request("before-config-change", "object"),
                    &receiving,
                )?,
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
        store
            .record_dispatch(
                operation.operation_id,
                State::Registered,
                None,
                Phase::Operate,
                Dispatch::default(),
                &receiving
            )
            .await,
        Err(ControlError::RouteBindingUnverified(device)) if i32::from(device)==7
    ));
    assert!(matches!(
        store
            .register(
                sqlite::control_registration(
                    &request("after-config-change", "different-object"),
                    &receiving
                )?,
                &limits(),
                &receiving
            )
            .await,
        Err(ControlError::RouteBindingUnverified(device)) if i32::from(device)==7
    ));
    assert_eq!(
        observed_operation(&db, operation.operation_id)
            .await?
            .ok_or("missing operation")?
            .state,
        State::Registered
    );
    store
        .record_transition(
            operation.operation_id,
            State::Registered,
            None,
            evidence(State::Cancelled),
            &receiving,
        )
        .await?;
    assert!(matches!(
        authorities.verify_route(7.try_into()?, 2_i64.try_into()?, verification(), &limits(), &receiving).await,
        Err(NGError::ConfigurationError(message))
            if message == "device 7 control route is unverified or its verified configuration changed"
    ));
    let proposed = authorities
        .propose_route(
            ControlRouteProposal {
                authority_id: authority_id(),
                channel_id: 1.try_into()?,
                device_id: 7.try_into()?,
                expected_revision: Some(2_i64.try_into()?),
                route_snapshot: json!({"unit":9}),
            },
            "engineer:1",
            "Changed transport route requires re-verification",
            &limits(),
            &receiving,
        )
        .await?;
    assert_eq!(proposed.state, ControlVerificationState::Unverified);
    let verified = authorities
        .verify_route(
            7.try_into()?,
            proposed.revision,
            verification(),
            &limits(),
            &receiving,
        )
        .await?;
    let mut input = request("new-verified-route", "object");
    input.authority_binding_revision = verified.revision;
    store
        .register(
            sqlite::control_registration(&input, &receiving)?,
            &limits(),
            &receiving,
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn sqlite_trigger_also_rejects_overlap_when_application_preflight_is_bypassed(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let mut request = request("occupied-range", "ignored");
    request.binding.footprints = vec![interval(100, 102)];
    let source = operation(
        store
            .register(
                sqlite::control_registration(&request, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let mut binding = source.binding.clone();
    binding.footprints = vec![interval(101, 103)];
    let candidate = OperationId::try_from(Uuid::new_v4())?;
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
    let mut values = Vec::<Value>::new();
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
    assert!(observed_operation(&db, candidate).await?.is_none());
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
async fn mixed_driver_routes_require_whole_authority_even_when_spaces_differ(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let authorities = fixture.installed.control_authority();
    assert!(
        !authorities
            .requires_whole_authority(authority_id(), &fixture.receiving)
            .await?
    );
    execute(&db, "UPDATE channel SET driver_id=2 WHERE id=2").await?;
    authorities
        .propose_route(
            ControlRouteProposal {
                authority_id: authority_id(),
                channel_id: 2.try_into()?,
                device_id: 8.try_into()?,
                expected_revision: Some(2_i64.try_into()?),
                route_snapshot: json!({"independentlyVerifiedProtocol":"other-driver"}),
            },
            "engineer:1",
            "Declare and verify alternate protocol route",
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
    assert!(
        authorities
            .requires_whole_authority(authority_id(), &fixture.receiving)
            .await?
    );
    let mut narrow = request("narrow-after-route-change", "unused");
    narrow.binding.footprints = vec![interval(10, 11)];
    assert!(
        matches!(store.register(sqlite::control_registration(&narrow, &receiving)?,&limits(), &receiving).await,Err(ControlError::MixedProtocolScopeRequired(id)) if id==authority_id())
    );
    let mut whole = request("whole-protocol-one", "unused");
    whole.binding.footprints = vec![ControlFootprint::WholeAuthority];
    let registered = operation(
        store
            .register(
                sqlite::control_registration(&whole, &receiving)?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    let mut competitor = other_route(request("whole-protocol-two", "unused"));
    competitor.authority_binding_revision = 4u64
        .try_into()
        .expect("valid fixture authority_binding_revision");
    competitor.binding.footprints = vec![ControlFootprint::WholeAuthority];
    assert!(
        matches!(store.register(sqlite::control_registration(&competitor, &receiving)?,&limits(), &receiving).await,Err(ControlError::TargetBusy { operation_id,.. }) if operation_id==registered.operation_id)
    );
    store
        .record_dispatch(
            registered.operation_id,
            State::Registered,
            None,
            Phase::Operate,
            Dispatch::default(),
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
    let store = fixture.installed.control_operations();
    let registered = operation(
        store
            .register(
                sqlite::control_registration(
                    &request("scoped-before-mixed", "physical-output"),
                    &receiving,
                )?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    // Deliberately bypass the configuration coordinator to verify the persistence send gate itself.
    execute(&db, "UPDATE channel SET driver_id=2 WHERE id=2").await?;
    assert!(
        matches!(store.record_dispatch(registered.operation_id,State::Registered,None,Phase::Operate, Dispatch::default(), &receiving).await,
        Err(ControlError::MixedProtocolScopeRequired(id)) if id==authority_id())
    );
    assert!(execute(&db,&format!("INSERT INTO control_operation_event(operation_id,sequence,previous_state,state,phase,phase_mask,reason,recorded_at,encoded_bytes) VALUES('{}',2,'registered','dispatching','operate',16,'bypassed application',CURRENT_TIMESTAMP,256)",registered.operation_id)).await.is_err());
    assert_eq!(
        observed_operation(&db, registered.operation_id)
            .await?
            .ok_or("operation")?
            .state,
        State::Registered
    );
    assert!(channel_occupied(&db, 1).await?);
    Ok(())
}

#[tokio::test]
async fn registered_narrow_claim_freezes_new_cross_driver_route_before_it_can_expand_scope(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let store = fixture.installed.control_operations();
    let authorities = fixture.installed.control_authority();
    execute(&db, "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(3,2,'channel-3','{}','{}')").await?;
    execute(
        &db,
        "INSERT INTO device(id,channel_id,device_name,device_type,driver_config) VALUES(9,3,'device-9','fixture','{}')",
    )
    .await?;
    let registered = operation(
        store
            .register(
                sqlite::control_registration(
                    &request("narrow-pending", "physical-output"),
                    &receiving,
                )?,
                &limits(),
                &receiving,
            )
            .await?,
    );
    assert!(matches!(authorities.propose_route(ControlRouteProposal {
        authority_id:authority_id(),channel_id: 3.try_into()?,device_id: 9.try_into()?,expected_revision:None,
        route_snapshot:json!({"alternateProtocol":true}),
    },"engineer:1","Add alternate protocol route",&limits(), &receiving).await,
        Err(NGError::ConfigurationConflict(message))
            if message == format!("physical authority {} is frozen by unresolved operation {}", authority_id(), registered.operation_id)));
    assert!(authorities
        .retained_route(9.try_into()?, &fixture.receiving)
        .await?
        .is_none());
    assert!(
        !authorities
            .requires_whole_authority(authority_id(), &fixture.receiving)
            .await?
    );
    store
        .record_dispatch(
            registered.operation_id,
            State::Registered,
            None,
            Phase::Operate,
            Dispatch::default(),
            &receiving,
        )
        .await?;
    Ok(())
}
