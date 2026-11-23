use super::*;
use ng_gateway_repository::control_operation::ControlOperationSearch;

fn search<'a>(principal: Option<&'a str>, limit: u32) -> ControlOperationSearch<'a> {
    ControlOperationSearch {
        principal,
        unresolved_only: false,
        state: None,
        channel_id: None,
        device_id: None,
        authority_id: None,
        from: None,
        until: None,
        before: None,
        limit,
    }
}

#[tokio::test]
async fn retained_operations_have_bounded_owner_scoped_history_and_unresolved_discovery(
) -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let first = operation(
        Repository::register(
            &db,
            &request("history-one", "object:one"),
            &limits(),
            &receiving,
        )
        .await?,
    );
    let second = operation(
        Repository::register(
            &db,
            &request("history-two", "object:two"),
            &limits(),
            &receiving,
        )
        .await?,
    );
    let mut other_request = request("other-owner", "object:other");
    other_request.principal = "app:43".into();
    let other = operation(Repository::register(&db, &other_request, &limits(), &receiving).await?);
    Repository::record_transition(
        &db,
        first.operation_id,
        State::Registered,
        None,
        evidence(State::Expired),
        &receiving,
    )
    .await?;
    Repository::record_transition(
        &db,
        second.operation_id,
        State::Registered,
        None,
        evidence(State::Indeterminate),
        &receiving,
    )
    .await?;

    let owner = Repository::list(&db, search(Some("app:42"), 1), &receiving).await?;
    assert_eq!(owner.items.len(), 1);
    let cursor = owner.next_cursor.ok_or("first page lacks a cursor")?;
    assert_eq!(cursor.sequence, owner.items[0].record_sequence);
    assert_eq!(owner.items[0].operation_id, second.operation_id);
    execute(&db, "VACUUM").await?;
    let next = Repository::list(
        &db,
        ControlOperationSearch {
            before: Some(cursor.sequence.parse()?),
            ..search(Some("app:42"), 1)
        },
        &receiving,
    )
    .await?;
    assert_eq!(next.items.len(), 1);
    assert_eq!(next.items[0].operation_id, first.operation_id);
    assert!(
        owner.items[0].record_sequence.parse::<i64>()?
            > next.items[0].record_sequence.parse::<i64>()?
    );
    assert!(next.next_cursor.is_none());

    let unresolved = Repository::list(
        &db,
        ControlOperationSearch {
            unresolved_only: true,
            ..search(Some("app:42"), 25)
        },
        &receiving,
    )
    .await?;
    assert_eq!(unresolved.items.len(), 1);
    assert_eq!(unresolved.items[0].operation_id, second.operation_id);
    assert_eq!(unresolved.items[0].state, State::Indeterminate);
    let all_unresolved = Repository::list(
        &db,
        ControlOperationSearch {
            unresolved_only: true,
            ..search(None, 25)
        },
        &receiving,
    )
    .await?;
    assert_eq!(all_unresolved.items.len(), 2);
    assert!(all_unresolved
        .items
        .iter()
        .any(|item| item.operation_id == other.operation_id));
    let expired = Repository::list(
        &db,
        ControlOperationSearch {
            state: Some(State::Expired),
            ..search(None, 25)
        },
        &receiving,
    )
    .await?;
    assert_eq!(expired.items.len(), 1);
    assert_eq!(expired.items[0].operation_id, first.operation_id);

    let by_target = Repository::list(
        &db,
        ControlOperationSearch {
            channel_id: Some(1),
            device_id: Some(7),
            authority_id: Some(authority_id()),
            from: Some(first.created_at),
            until: Some(other.created_at + Duration::seconds(1)),
            ..search(None, 25)
        },
        &receiving,
    )
    .await?;
    assert_eq!(by_target.items.len(), 3);
    assert!(matches!(
        Repository::list(
            &db,
            ControlOperationSearch {
                limit: 101,
                ..search(None, 25)
            },
            &receiving
        )
        .await,
        Err(ControlError::InvalidInput(_))
    ));
    assert!(matches!(
        Repository::list(
            &db,
            ControlOperationSearch {
                unresolved_only: true,
                state: Some(State::Expired),
                ..search(None, 25)
            },
            &receiving
        )
        .await,
        Err(ControlError::InvalidInput(_))
    ));

    ng_gateway_storage::boot::initialize(&db).await?;
    let key = db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT created_at_key FROM control_operation WHERE operation_id=?",
            [second.operation_id.to_string().into()],
        ))
        .await?
        .ok_or("missing creation key")?
        .try_get::<String>("", "created_at_key")?;
    assert_eq!(
        key,
        format!(
            "{}{:09}",
            second.created_at.format("%Y-%m-%dT%H:%M:%S"),
            second.created_at.timestamp_subsec_nanos()
        )
    );

    let plan = db.query_all_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "EXPLAIN QUERY PLAN SELECT operation_id FROM control_operation_discovery WHERE principal=? AND state NOT IN ('serviceAccepted','partialServiceAccepted','partialProtocolCompleted','protocolSucceeded','protocolRejected','failedBeforeDispatch','cancelled','expired','resolvedByOperator') ORDER BY record_sequence DESC LIMIT 25",
        ["app:42".into()],
    )).await?;
    assert!(plan.iter().any(|row| row
        .try_get::<String>("", "detail")
        .is_ok_and(|detail| detail.contains("control_discovery_owner_unresolved"))));
    assert!(execute(
        &db,
        "DELETE FROM control_operation_discovery WHERE record_sequence=1"
    )
    .await
    .is_err());
    Ok(())
}

#[tokio::test]
async fn sequence_cursor_rejects_zero() -> Result<(), Box<dyn Error>> {
    let fixture = database().await?;
    let receiving = fixture.receiving.clone();
    let db = fixture.connection();
    let error = Repository::list(
        &db,
        ControlOperationSearch {
            before: Some(0),
            ..search(None, 25)
        },
        &receiving,
    )
    .await;
    assert!(matches!(error, Err(ControlError::InvalidInput(_))));
    Ok(())
}
